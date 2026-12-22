use crate::abi::{
    decode_erc20_symbol, AaveTokenData, IAaveOracle, IAaveProtocolDataProvider, IAaveV3Pool,
    IERC20Meta, IMorphoBlue, IOracle, MarketParams, AAVE_DATA_PROVIDER, AAVE_ORACLE, AAVE_V3_POOL,
    MORPHO_BLUE, TOPIC_AAVE_BORROW, TOPIC_AAVE_LIQ, TOPIC_MORPHO_BORROW, TOPIC_MORPHO_LIQ,
};
use crate::config::Config;
use crate::math::{
    morpho_lif, morpho_to_assets_down, morpho_to_assets_up, u256_to_f64, ORACLE_PRICE_SCALE, WAD,
};
use crate::rpc::RpcClient;
use alloy_primitives::{Address, FixedBytes, U256};
use alloy_sol_types::SolCall;
use anyhow::Result;
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Watchlist {
    #[serde(default)]
    pub aave_users: Vec<String>,
    #[serde(default)]
    pub morpho_positions: Vec<String>,
    #[serde(default)]
    pub last_scanned_block: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenMeta {
    pub symbol: String,
    pub decimals: u8,
}

pub type TokenCache = BTreeMap<String, TokenMeta>;

pub fn load_watchlist(path: &Path) -> Watchlist {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_watchlist(path: &Path, data: &Watchlist) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(data)?)?;
    Ok(())
}

pub fn load_token_cache(path: &Path) -> TokenCache {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_token_cache(path: &Path, data: &TokenCache) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(data)?)?;
    Ok(())
}

pub fn classify_hf(hf: f64, threshold: f64) -> &'static str {
    if hf < 1.0 {
        "LIQUIDATABLE"
    } else if hf < 1.03 {
        "CRITICAL"
    } else if hf < threshold {
        "WATCH"
    } else {
        "SAFE"
    }
}

pub async fn resolve_token_meta(
    rpc: &RpcClient,
    addrs: &[Address],
    cache: &mut TokenCache,
) -> Result<()> {
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    for &a in addrs {
        let key = format!("{a:#x}").to_ascii_lowercase();
        if !cache.contains_key(&key) && seen.insert(key.clone()) {
            missing.push((key, a));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let sym_data = IERC20Meta::symbolCall {}.abi_encode();
    let dec_data = IERC20Meta::decimalsCall {}.abi_encode();
    let mut calls = Vec::with_capacity(missing.len() * 2);
    for (_, addr) in &missing {
        calls.push((*addr, sym_data.clone()));
        calls.push((*addr, dec_data.clone()));
    }
    let res = rpc.multicall3(&calls).await?;
    for (i, (key, _)) in missing.iter().enumerate() {
        let symbol = res
            .get(i * 2)
            .and_then(|v| v.as_ref())
            .and_then(|b| decode_erc20_symbol(b))
            .unwrap_or_else(|| key.chars().take(8).collect());
        let decimals = res
            .get(i * 2 + 1)
            .and_then(|v| v.as_ref())
            .and_then(|b| IERC20Meta::decimalsCall::abi_decode_returns(b).ok())
            .unwrap_or(18);
        cache.insert(key.clone(), TokenMeta { symbol, decimals });
    }
    Ok(())
}

/// Keep a deduplicated, recency-ordered list capped at `cap` entries.
/// (Previously BTreeSet was used and "last cap" took lexicographically largest
/// addresses, silently evicting recently active positions at random.)
fn push_recent(vec: &mut Vec<String>, item: String, cap: usize) {
    if let Some(pos) = vec.iter().position(|x| *x == item) {
        vec.remove(pos);
    }
    vec.push(item);
    if vec.len() > cap {
        let excess = vec.len() - cap;
        vec.drain(0..excess);
    }
}

async fn discover_from_logs_once(
    rpc_log: &RpcClient,
    from_block: u64,
    to_block: u64,
    watchlist: &mut Watchlist,
) -> Result<(usize, usize)> {
    let mut aave_users: Vec<String> = watchlist.aave_users.clone();
    let mut morpho_pos: Vec<String> = watchlist.morpho_positions.clone();

    let (aave_logs, morpho_logs, aave_liqs, morpho_liqs) = tokio::try_join!(
        rpc_log.get_logs(AAVE_V3_POOL, TOPIC_AAVE_BORROW, from_block, to_block),
        rpc_log.get_logs(MORPHO_BLUE, TOPIC_MORPHO_BORROW, from_block, to_block),
        rpc_log.get_logs(AAVE_V3_POOL, TOPIC_AAVE_LIQ, from_block, to_block),
        rpc_log.get_logs(MORPHO_BLUE, TOPIC_MORPHO_LIQ, from_block, to_block),
    )?;

    let cap = 1000usize;
    for lg in aave_logs {
        if let Some(t2) = lg.topics.get(2) {
            if t2.len() >= 40 {
                push_recent(
                    &mut aave_users,
                    format!("0x{}", &t2[t2.len() - 40..].to_ascii_lowercase()),
                    cap,
                );
            }
        }
    }
    for lg in morpho_logs {
        if let (Some(t1), Some(t2)) = (lg.topics.get(1), lg.topics.get(2)) {
            if t2.len() >= 40 {
                let borrower = format!("0x{}", &t2[t2.len() - 40..].to_ascii_lowercase());
                push_recent(
                    &mut morpho_pos,
                    format!("{}:{}", t1.to_ascii_lowercase(), borrower),
                    cap,
                );
            }
        }
    }
    watchlist.aave_users = aave_users;
    watchlist.morpho_positions = morpho_pos;
    Ok((aave_liqs.len(), morpho_liqs.len()))
}

/// Chunked log discovery (QuickNode public plan limits eth_getLogs to 5 blocks,
/// publicnode accepts ~1000-block chunks; configurable via LOG_RPC_URL / LOG_CHUNK_BLOCKS).
pub async fn discover_resilient(
    rpc_log: &RpcClient,
    from_block: u64,
    to_block: u64,
    chunk_blocks: u64,
    watchlist: &mut Watchlist,
) -> (usize, usize) {
    if from_block > to_block {
        return (0, 0);
    }
    let chunk = chunk_blocks.max(1);
    let mut cur = from_block;
    let mut aave_liqs = 0usize;
    let mut morpho_liqs = 0usize;
    let mut last_ok: Option<u64> = None;
    while cur <= to_block {
        let end = cur.saturating_add(chunk - 1).min(to_block);
        match discover_from_logs_once(rpc_log, cur, end, watchlist).await {
            Ok((a, m)) => {
                aave_liqs += a;
                morpho_liqs += m;
                last_ok = Some(end);
                cur = end + 1;
            }
            Err(err) => {
                eprintln!("[warn] eth_getLogs ({cur}->{end}) failed: {err}");
                // one fallback attempt with a small range (5 blocks)
                let small_end = cur.saturating_add(4).min(to_block);
                match discover_from_logs_once(rpc_log, cur, small_end, watchlist).await {
                    Ok((a, m)) => {
                        aave_liqs += a;
                        morpho_liqs += m;
                        last_ok = Some(small_end);
                        cur = small_end + 1;
                    }
                    Err(err2) => {
                        eprintln!("[warn] fallback eth_getLogs ({cur}->{small_end}) failed: {err2}; using cached watchlist");
                        break;
                    }
                }
            }
        }
    }
    if let Some(end) = last_ok {
        watchlist.last_scanned_block = end;
        if end < to_block {
            eprintln!("[warn] log discovery stopped at block {end} (target {to_block}); will resume next cycle");
        }
    }
    (aave_liqs, morpho_liqs)
}

#[derive(Debug, Clone)]
pub struct AavePosition {
    pub user: String,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub hf: f64,
    pub est_bonus_usd_low: f64,
    pub est_bonus_usd_high: f64,
    pub status: &'static str,
}

#[derive(Debug, Clone)]
pub struct MorphoCandidate {
    pub market_params: MarketParams,
    pub borrower: Address,
    pub borrower_str: String,
    pub borrow_shares: U256,
    pub use_repaid_shares: bool,
    pub est_repaid_loan: U256,
    pub est_seized_col: U256,
    pub borrowed: U256,
    pub hf: f64,
    pub lltv_pct: f64,
    pub lif_bonus_pct: f64,
    pub est_bonus_loan: f64,
    pub debt_human: f64,
    pub loan_tok: Address,
    pub col_tok: Address,
    pub loan_symbol: String,
    pub loan_dec: u8,
    pub col_symbol: String,
    pub col_dec: u8,
    pub status: &'static str,
}

#[derive(Debug, Clone)]
pub struct AaveCandidate {
    pub user: String,
    pub borrower: Address,
    pub collateral_asset: Address,
    pub debt_asset: Address,
    pub coll_symbol: String,
    pub debt_symbol: String,
    pub coll_dec: u8,
    pub debt_dec: u8,
    pub debt_to_cover: U256,
    pub expected_collateral: U256,
    pub liquidation_bonus_bps: u64,
    pub hf: f64,
    pub debt_usd: f64,
    pub coll_usd: f64,
    pub status: &'static str,
}

pub async fn scan_aave_positions(
    rpc: &RpcClient,
    users: &[String],
    hf_threshold: f64,
    min_debt_usd: f64,
) -> Result<Vec<AavePosition>> {
    let mut calls = Vec::with_capacity(users.len());
    let mut valid_users = Vec::with_capacity(users.len());
    for u in users.iter() {
        if let Ok(addr) = Address::from_str(u) {
            let data = IAaveV3Pool::getUserAccountDataCall { user: addr }.abi_encode();
            let idx = calls.len();
            calls.push((AAVE_V3_POOL, data));
            valid_users.push((idx, u.clone()));
        }
    }
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let res = rpc.multicall3(&calls).await?;
    let mut out = Vec::new();
    for (i, u) in valid_users {
        let Some(bytes) = res.get(i).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Ok(d) = IAaveV3Pool::getUserAccountDataCall::abi_decode_returns(bytes) else {
            continue;
        };
        let col_usd = u256_to_f64(d.totalCollateralBase, 8);
        let debt_usd = u256_to_f64(d.totalDebtBase, 8);
        if debt_usd < min_debt_usd {
            continue;
        }
        let hf = u256_to_f64(d.healthFactor, 18);
        let close_factor = if hf < 0.95 || debt_usd <= 2000.0 {
            1.0
        } else {
            0.5
        };
        out.push(AavePosition {
            user: u,
            collateral_usd: col_usd,
            debt_usd,
            hf,
            est_bonus_usd_low: debt_usd * close_factor * 0.045,
            est_bonus_usd_high: debt_usd * close_factor * 0.10,
            status: classify_hf(hf, hf_threshold),
        });
    }
    out.sort_by(|a, b| a.hf.partial_cmp(&b.hf).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

fn be_u256(bytes: &[u8]) -> U256 {
    if bytes.len() >= 32 {
        U256::from_be_slice(&bytes[..32])
    } else {
        U256::ZERO
    }
}

fn be_u64(bytes: &[u8]) -> u64 {
    if bytes.len() < 8 {
        return 0;
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&bytes[bytes.len() - 8..]);
    u64::from_be_bytes(arr)
}

fn u256_to_u64(v: U256) -> u64 {
    v.to_string().parse::<u64>().unwrap_or(u64::MAX)
}

fn percent_mul(value: U256, bps: u64) -> U256 {
    (value * U256::from(bps) + U256::from(5000u64)) / U256::from(10_000u64)
}

fn percent_div(value: U256, bps: u64) -> U256 {
    if bps == 0 {
        return U256::ZERO;
    }
    (value * U256::from(10_000u64) + U256::from(bps / 2)) / U256::from(bps)
}

struct MarketInfo {
    params: MarketParams,
    total_borrow_assets: U256,
    total_borrow_shares: U256,
}

pub async fn collect_morpho_positions(
    rpc: &RpcClient,
    entries: &[String],
    hf_threshold: f64,
    token_cache: &mut TokenCache,
) -> Result<Vec<MorphoCandidate>> {
    let mut parsed: Vec<(String, FixedBytes<32>, Address, String)> = Vec::new();
    let mut market_ids: BTreeSet<String> = BTreeSet::new();

    for e in entries {
        let Some((mid_s, user_s)) = e.split_once(':') else {
            continue;
        };
        let (Ok(mid), Ok(user)) = (FixedBytes::<32>::from_str(mid_s), Address::from_str(user_s)) else {
            continue;
        };
        market_ids.insert(mid_s.to_ascii_lowercase());
        parsed.push((mid_s.to_ascii_lowercase(), mid, user, user_s.to_ascii_lowercase()));
    }
    if parsed.is_empty() {
        return Ok(Vec::new());
    }

    let mkt_list: Vec<String> = market_ids.into_iter().collect();
    let mut mkt_calls = Vec::with_capacity(mkt_list.len() * 2);
    for mid_s in &mkt_list {
        let mid = FixedBytes::<32>::from_str(mid_s)?;
        mkt_calls.push((
            MORPHO_BLUE,
            IMorphoBlue::idToMarketParamsCall { id: mid }.abi_encode(),
        ));
        mkt_calls.push((MORPHO_BLUE, IMorphoBlue::marketCall { id: mid }.abi_encode()));
    }
    let mkt_res = rpc.multicall3(&mkt_calls).await?;

    let mut markets: HashMap<String, MarketInfo> = HashMap::new();
    let mut token_addrs = Vec::new();
    let mut oracle_set: BTreeSet<Address> = BTreeSet::new();
    for (i, mid_s) in mkt_list.iter().enumerate() {
        let Some(pb) = mkt_res.get(i * 2).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Some(tb) = mkt_res.get(i * 2 + 1).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Ok(mp) = IMorphoBlue::idToMarketParamsCall::abi_decode_returns(pb) else {
            continue;
        };
        let Ok(mk) = IMorphoBlue::marketCall::abi_decode_returns(tb) else {
            continue;
        };
        token_addrs.push(mp.loanToken);
        token_addrs.push(mp.collateralToken);
        if mp.oracle != Address::ZERO {
            oracle_set.insert(mp.oracle);
        }
        markets.insert(
            mid_s.clone(),
            MarketInfo {
                params: MarketParams {
                    loanToken: mp.loanToken,
                    collateralToken: mp.collateralToken,
                    oracle: mp.oracle,
                    irm: mp.irm,
                    lltv: mp.lltv,
                },
                total_borrow_assets: U256::from(mk.totalBorrowAssets),
                total_borrow_shares: U256::from(mk.totalBorrowShares),
            },
        );
    }

    let oracles: Vec<Address> = oracle_set.into_iter().collect();
    let price_data = IOracle::priceCall {}.abi_encode();
    let mut calls = Vec::with_capacity(oracles.len() + parsed.len());
    for o in &oracles {
        calls.push((*o, price_data.clone()));
    }
    let mut pos_indices = Vec::with_capacity(parsed.len());
    for (_, mid, user, _) in &parsed {
        let idx = calls.len();
        calls.push((
            MORPHO_BLUE,
            IMorphoBlue::positionCall { id: *mid, user: *user }.abi_encode(),
        ));
        pos_indices.push(idx);
    }
    let res = rpc.multicall3(&calls).await?;

    let mut oracle_price: HashMap<Address, U256> = HashMap::new();
    for (i, o) in oracles.iter().enumerate() {
        if let Some(b) = res.get(i).and_then(|v| v.as_ref()) {
            let p = be_u256(b);
            if !p.is_zero() {
                oracle_price.insert(*o, p);
            }
        }
    }
    resolve_token_meta(rpc, &token_addrs, token_cache).await?;

    let wad = U256::from(WAD);
    let price_scale = U256::from(ORACLE_PRICE_SCALE);
    let mut out = Vec::new();

    for (i, (mid_s, _, user, user_s)) in parsed.into_iter().enumerate() {
        let Some(m) = markets.get(&mid_s) else {
            continue;
        };
        let Some(&price) = oracle_price.get(&m.params.oracle) else {
            continue;
        };
        let Some(bytes) = res.get(pos_indices[i]).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Ok(pos) = IMorphoBlue::positionCall::abi_decode_returns(bytes) else {
            continue;
        };
        let borrow_shares = U256::from(pos.borrowShares);
        if borrow_shares.is_zero() {
            continue;
        }
        let collateral = U256::from(pos.collateral);
        let borrowed = morpho_to_assets_up(borrow_shares, m.total_borrow_assets, m.total_borrow_shares);
        if borrowed.is_zero() {
            continue;
        }
        let borrowed_down = morpho_to_assets_down(borrow_shares, m.total_borrow_assets, m.total_borrow_shares);
        let col_val_in_loan = (collateral * price) / price_scale;
        let max_borrow = (col_val_in_loan * m.params.lltv) / wad;
        let borrowed_f = u256_to_f64(borrowed, 0);
        let hf = if borrowed_f == 0.0 {
            999.0
        } else {
            u256_to_f64(max_borrow, 0) / borrowed_f
        };

        let lif = morpho_lif(m.params.lltv);
        let lif_bonus_pct = (u256_to_f64(lif, 18) - 1.0) * 100.0;

        // Exact Morpho formula when liquidating via repaidShares = borrowShares:
        // seized = toAssetsDown(shares) * lif / WAD * ORACLE_PRICE_SCALE / price
        let seized_from_full = {
            let t = (borrowed_down * lif) / wad;
            (t * price_scale) / price
        };
        let (use_repaid_shares, est_seized_col, est_repaid_loan) = if seized_from_full <= collateral {
            (true, seized_from_full, borrowed)
        } else {
            let repaid_est = (col_val_in_loan * wad) / lif;
            (false, collateral, repaid_est)
        };
        if est_seized_col.is_zero() {
            continue;
        }
        let seized_val_loan = (est_seized_col * price) / price_scale;
        let bonus_raw = seized_val_loan.saturating_sub(est_repaid_loan);

        let loan_key = format!("{:#x}", m.params.loanToken).to_ascii_lowercase();
        let col_key = format!("{:#x}", m.params.collateralToken).to_ascii_lowercase();
        let loan_meta = token_cache.get(&loan_key);
        let col_meta = token_cache.get(&col_key);
        let loan_symbol = loan_meta.map(|x| x.symbol.clone()).unwrap_or_else(|| "?".into());
        let loan_dec = loan_meta.map(|x| x.decimals).unwrap_or(18);
        let col_symbol = col_meta.map(|x| x.symbol.clone()).unwrap_or_else(|| "?".into());
        let col_dec = col_meta.map(|x| x.decimals).unwrap_or(18);

        out.push(MorphoCandidate {
            market_params: m.params.clone(),
            borrower: user,
            borrower_str: user_s,
            borrow_shares,
            use_repaid_shares,
            est_repaid_loan,
            est_seized_col,
            borrowed,
            hf,
            lltv_pct: u256_to_f64(m.params.lltv, 18) * 100.0,
            lif_bonus_pct,
            est_bonus_loan: u256_to_f64(bonus_raw, loan_dec),
            debt_human: u256_to_f64(borrowed, loan_dec),
            loan_tok: m.params.loanToken,
            col_tok: m.params.collateralToken,
            loan_symbol,
            loan_dec,
            col_symbol,
            col_dec,
            status: classify_hf(hf, hf_threshold),
        });
    }

    out.sort_by(|a, b| a.hf.partial_cmp(&b.hf).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

#[derive(Clone)]
struct AaveReserveInfo {
    asset: Address,
    symbol: String,
    decimals: u8,
    bonus_bps: u64,
    protocol_fee_bps: u64,
    emode_category: u64,
    price: U256,
}

/// Collect Aave V3 liquidation candidates (uses AaveProtocolDataProvider + AaveOracle).
/// `max_users` limits full reserve-detail queries to the riskiest N users.
pub async fn collect_aave_candidates(
    rpc: &RpcClient,
    users: &[String],
    hf_threshold: f64,
    min_debt_usd: f64,
    max_users: usize,
    token_cache: &mut TokenCache,
) -> Result<Vec<AaveCandidate>> {
    // 1) account data for all watchlist users (one multicall)
    let mut calls = Vec::with_capacity(users.len());
    let mut valid = Vec::with_capacity(users.len());
    for u in users {
        if let Ok(addr) = Address::from_str(u) {
            let idx = calls.len();
            calls.push((
                AAVE_V3_POOL,
                IAaveV3Pool::getUserAccountDataCall { user: addr }.abi_encode(),
            ));
            valid.push((idx, u.clone(), addr));
        }
    }
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let res = rpc.multicall3(&calls).await?;
    let mut risky: Vec<(f64, f64, String, Address)> = Vec::new();
    for (idx, u, addr) in valid {
        let Some(bytes) = res.get(idx).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Ok(d) = IAaveV3Pool::getUserAccountDataCall::abi_decode_returns(bytes) else {
            continue;
        };
        let debt_usd = u256_to_f64(d.totalDebtBase, 8);
        if debt_usd < min_debt_usd {
            continue;
        }
        let hf = u256_to_f64(d.healthFactor, 18);
        if hf >= hf_threshold {
            continue;
        }
        risky.push((hf, debt_usd, u, addr));
    }
    risky.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if max_users > 0 {
        risky.truncate(max_users);
    }
    if risky.is_empty() {
        return Ok(Vec::new());
    }

    // 2) all Aave reserve tokens + configs + prices
    let raw = rpc
        .eth_call_raw(
            None,
            AAVE_DATA_PROVIDER,
            &IAaveProtocolDataProvider::getAllReservesTokensCall {}.abi_encode(),
        )
        .await?;
    let reserves: Vec<AaveTokenData> =
        IAaveProtocolDataProvider::getAllReservesTokensCall::abi_decode_returns(&raw)?;
    let n = reserves.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut cfg_calls = Vec::with_capacity(n * 2);
    for r in &reserves {
        cfg_calls.push((
            AAVE_V3_POOL,
            IAaveV3Pool::getConfigurationCall {
                asset: r.tokenAddress,
            }
            .abi_encode(),
        ));
    }
    for r in &reserves {
        cfg_calls.push((
            AAVE_ORACLE,
            IAaveOracle::getAssetPriceCall {
                asset: r.tokenAddress,
            }
            .abi_encode(),
        ));
    }
    let cfg_res = rpc.multicall3(&cfg_calls).await?;
    let mut infos: Vec<AaveReserveInfo> = Vec::new();
    for i in 0..n {
        let Some(cb) = cfg_res.get(i).and_then(|v| v.as_ref()) else {
            continue;
        };
        let Some(pb) = cfg_res.get(n + i).and_then(|v| v.as_ref()) else {
            continue;
        };
        let packed = IAaveV3Pool::getConfigurationCall::abi_decode_returns(cb).unwrap_or(U256::ZERO);
        let active = ((packed >> 56usize) & U256::from(1u64)) != U256::ZERO;
        let bonus_bps = u256_to_u64((packed >> 32usize) & U256::from(0xFFFFu64));
        let decimals = u256_to_u64((packed >> 48usize) & U256::from(0xFFu64)) as u8;
        let protocol_fee_bps = u256_to_u64((packed >> 152usize) & U256::from(0xFFFFu64));
        let emode_category = u256_to_u64((packed >> 168usize) & U256::from(0xFFu64));
        if !active || bonus_bps <= 10_000 {
            continue;
        }
        let price = be_u256(pb);
        if price.is_zero() {
            continue;
        }
        infos.push(AaveReserveInfo {
            asset: reserves[i].tokenAddress,
            symbol: reserves[i].symbol.clone(),
            decimals,
            bonus_bps,
            protocol_fee_bps,
            emode_category,
            price,
        });
    }
    if infos.is_empty() {
        return Ok(Vec::new());
    }

    // Skip eMode users (eMode changes collateral price source / bonus)
    let mut emode_calls = Vec::with_capacity(risky.len());
    for (_, _, _, addr) in &risky {
        emode_calls.push((
            AAVE_V3_POOL,
            IAaveV3Pool::getUserEModeCall { user: *addr }.abi_encode(),
        ));
    }
    let emode_res = rpc.multicall3(&emode_calls).await?;
    // eMode category data (bonus + priceSource) for categories used by risky users
    let mut emode_ids: BTreeSet<u64> = BTreeSet::new();
    let mut risky_emode: Vec<u64> = Vec::with_capacity(risky.len());
    for (i, _) in risky.iter().enumerate() {
        let em = emode_res
            .get(i)
            .and_then(|v| v.as_ref())
            .map(|b| u256_to_f64(be_u256(b), 0) as u64)
            .unwrap_or(0);
        risky_emode.push(em);
        if em != 0 {
            emode_ids.insert(em);
        }
    }
    let emode_list: Vec<u64> = emode_ids.into_iter().collect();
    let mut emode_map: HashMap<u64, (u64, Address)> = HashMap::new();
    if !emode_list.is_empty() {
        let mut ecalls = Vec::new();
        for id in &emode_list {
            ecalls.push((
                AAVE_V3_POOL,
                IAaveV3Pool::getEModeCategoryDataCall { id: *id as u8 }.abi_encode(),
            ));
        }
        let eres = rpc.multicall3(&ecalls).await?;
        for (i, id) in emode_list.iter().enumerate() {
            if let Some(b) = eres.get(i).and_then(|v| v.as_ref()) {
                if let Ok(cat) = IAaveV3Pool::getEModeCategoryDataCall::abi_decode_returns(b) {
                    let bonus = cat.liquidationBonus as u64;
                    emode_map.insert(*id, (bonus, cat.priceSource));
                }
            }
        }
    }
    let mut active_users: Vec<(f64, f64, String, Address, u64)> = Vec::new();
    for (i, (hf, debt, u, addr)) in risky.into_iter().enumerate() {
        let em = risky_emode[i];
        if em != 0 && !emode_map.contains_key(&em) {
            eprintln!("[warn] skip Aave eMode user {u}: category {em} data unavailable");
            continue;
        }
        active_users.push((hf, debt, u, addr, em));
    }
    if active_users.is_empty() {
        return Ok(Vec::new());
    }

    // 3) user reserve data for selected users
    let mut ur_calls = Vec::new();
    for (_, _, _, addr, _) in &active_users {
        for info in &infos {
            ur_calls.push((
                AAVE_DATA_PROVIDER,
                IAaveProtocolDataProvider::getUserReserveDataCall {
                    asset: info.asset,
                    user: *addr,
                }
                .abi_encode(),
            ));
        }
    }
    let ur_res = rpc.multicall3(&ur_calls).await?;
    let per_user = infos.len();
    let mut out = Vec::new();

    for (ui, (hf, total_debt_usd, user_s, borrower, user_emode)) in active_users.into_iter().enumerate() {
        let mut emode_price_source = Address::ZERO;
        let mut emode_bonus_bps: Option<u64> = None;
        if user_emode != 0 {
            if let Some((bonus, ps)) = emode_map.get(&user_emode) {
                emode_bonus_bps = Some(*bonus);
                emode_price_source = *ps;
            }
            if emode_price_source != Address::ZERO {
                // Non-zero eMode priceSource: skip for safety (rare stablecoin eMode)
                eprintln!("[warn] skip Aave eMode user {user_s}: non-zero priceSource");
                continue;
            }
        }
        let base = ui * per_user;
        let mut best_debt: Option<(f64, usize, U256, U256)> = None; // (usd, idx, variable_debt, total_debt_asset)
        let mut best_coll: Option<(f64, usize, U256)> = None; // (usd, idx, balance)
        for (j, info) in infos.iter().enumerate() {
            let Some(rb) = ur_res.get(base + j).and_then(|v| v.as_ref()) else {
                continue;
            };
            let Ok(d) = IAaveProtocolDataProvider::getUserReserveDataCall::abi_decode_returns(rb)
            else {
                continue;
            };
            let var_debt = U256::from(d.currentVariableDebt);
            let stable_debt = U256::from(d.currentStableDebt);
            let total_asset_debt = var_debt + stable_debt;
            let price_usd = u256_to_f64(info.price, 8);
            let debt_usd = u256_to_f64(total_asset_debt, info.decimals) * price_usd;
            if debt_usd > 0.0 {
                if best_debt.as_ref().map(|x| debt_usd > x.0).unwrap_or(true) {
                    best_debt = Some((debt_usd, j, var_debt, total_asset_debt));
                }
            }
            let bal = U256::from(d.currentATokenBalance);
            let coll_usd = u256_to_f64(bal, info.decimals) * price_usd;
            if d.usageAsCollateralEnabled && coll_usd > 0.0 {
                if best_coll.as_ref().map(|x| coll_usd > x.0).unwrap_or(true) {
                    best_coll = Some((coll_usd, j, bal));
                }
            }
        }
        let (Some((_, di, var_debt, total_asset_debt)), Some((coll_usd, ci, coll_bal))) =
            (best_debt, best_coll)
        else {
            continue;
        };
        let debt_info = &infos[di];
        let coll_info = &infos[ci];
        if debt_info.asset == coll_info.asset || var_debt.is_zero() {
            continue;
        }
        // Aave close factor: 100% if HF <= 0.95 else 50%
        let close_pct: u64 = if hf <= 0.95 { 100 } else { 50 };
        let max_by_close = (total_asset_debt * U256::from(close_pct)) / U256::from(100u64);
        let debt_to_cover = var_debt.min(max_by_close);
        if debt_to_cover.is_zero() {
            continue;
        }
        // Exact Aave V3 _calculateAvailableCollateralToLiquidate math
        let coll_unit = U256::from(10u128.pow(coll_info.decimals as u32));
        let debt_unit = U256::from(10u128.pow(debt_info.decimals as u32));
        let base_coll = (debt_info.price * debt_to_cover * coll_unit)
            / (coll_info.price * debt_unit);
        let bonus_bps = if user_emode != 0 && coll_info.emode_category == user_emode {
            emode_bonus_bps.unwrap_or(coll_info.bonus_bps)
        } else {
            coll_info.bonus_bps
        };
        let max_coll = percent_mul(base_coll, bonus_bps);
        let collateral_amount = max_coll.min(coll_bal);
        let bonus_collateral =
            collateral_amount.saturating_sub(percent_div(collateral_amount, bonus_bps));
        let protocol_fee = percent_mul(bonus_collateral, coll_info.protocol_fee_bps);
        let received = collateral_amount.saturating_sub(protocol_fee);
        // 0.01% safety margin for integer rounding differences
        let expected_collateral = (received * U256::from(9999u64)) / U256::from(10_000u64);
        if expected_collateral.is_zero() {
            continue;
        }
        // Cache token metadata
        let dk = format!("{:#x}", debt_info.asset).to_ascii_lowercase();
        let ck = format!("{:#x}", coll_info.asset).to_ascii_lowercase();
        token_cache.entry(dk).or_insert(TokenMeta {
            symbol: debt_info.symbol.clone(),
            decimals: debt_info.decimals,
        });
        token_cache.entry(ck).or_insert(TokenMeta {
            symbol: coll_info.symbol.clone(),
            decimals: coll_info.decimals,
        });
        out.push(AaveCandidate {
            user: user_s,
            borrower,
            collateral_asset: coll_info.asset,
            debt_asset: debt_info.asset,
            coll_symbol: coll_info.symbol.clone(),
            debt_symbol: debt_info.symbol.clone(),
            coll_dec: coll_info.decimals,
            debt_dec: debt_info.decimals,
            debt_to_cover,
            expected_collateral,
            liquidation_bonus_bps: bonus_bps,
            hf,
            debt_usd: total_debt_usd,
            coll_usd,
            status: classify_hf(hf, hf_threshold),
        });
    }
    out.sort_by(|a, b| a.hf.partial_cmp(&b.hf).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_scan(
    rpc: &RpcClient,
    cfg: &Config,
    lookback: u64,
    hf_threshold: f64,
    min_debt_usd: f64,
    top_n: usize,
    est_gas_units: u64,
) -> Result<()> {
    let wl_path = cfg.watchlist_path();
    let tc_path = cfg.token_cache_path();
    let mut watchlist = load_watchlist(&wl_path);
    let mut token_cache = load_token_cache(&tc_path);

    let (latest_block, gas_price_wei) = tokio::try_join!(rpc.block_number(), rpc.gas_price())?;
    // publicnode 对落后 head 较远的 eth_getLogs 会要求 archive token；
    // 增量优先扫描上次位置，落后过多时只回看最近 120 个区块，watchlist 已有历史仓位。
    let gap = latest_block.saturating_sub(watchlist.last_scanned_block);
    let from_block = if watchlist.last_scanned_block > 0
        && latest_block > watchlist.last_scanned_block
        && gap <= 120
    {
        watchlist.last_scanned_block + 1
    } else {
        latest_block.saturating_sub(lookback.min(120))
    };

    let log_rpc = RpcClient::new(cfg.log_rpc_url.clone())?;
    let (aave_liqs, morpho_liqs) = discover_resilient(
        &log_rpc,
        from_block,
        latest_block,
        cfg.log_chunk_blocks,
        &mut watchlist,
    )
    .await;

    let aave_res = scan_aave_positions(rpc, &watchlist.aave_users, hf_threshold, min_debt_usd).await?;
    let morpho_res =
        collect_morpho_positions(rpc, &watchlist.morpho_positions, hf_threshold, &mut token_cache)
            .await?;

    save_watchlist(&wl_path, &watchlist)?;
    save_token_cache(&tc_path, &token_cache)?;

    let est_gas_eth = u256_to_f64(gas_price_wei * U256::from(est_gas_units), 18);
    let ts = Local::now().format("%H:%M:%S");
    println!("{}", "=".repeat(92));
    println!(
        "[{ts}] block={latest_block} scanned={from_block}->{latest_block} gas={:.4} gwei est_liq_gas={est_gas_eth:.6} ETH (RUST / READ-ONLY)",
        u256_to_f64(gas_price_wei, 9)
    );
    println!(
        "Watchlist: Aave={} users | Morpho={} pos | Recent liquidations: Aave={aave_liqs}, Morpho={morpho_liqs}",
        watchlist.aave_users.len(),
        watchlist.morpho_positions.len()
    );

    println!("\n--- Aave V3 (Mainnet) Riskiest Positions ---");
    let aave_liq_ready = aave_res.iter().filter(|p| p.hf < 1.0).count();
    let aave_watch = aave_res.iter().filter(|p| p.hf < hf_threshold).count();
    println!(
        "  Active >= ${min_debt_usd:.0}: {} | LIQUIDATABLE (HF<1.0): {aave_liq_ready} | HF<{hf_threshold:.2}: {aave_watch}",
        aave_res.len()
    );
    println!(
        "  {:<13} {:<14} {:>7} {:>12} {:>12} {:>18}",
        "Status", "Borrower", "HF", "Debt($)", "Collat($)", "Est.Bonus($)"
    );
    for p in aave_res.iter().take(top_n) {
        let short_u = short_addr(&p.user);
        let bonus = format!("${:.0}-${:.0}", p.est_bonus_usd_low, p.est_bonus_usd_high);
        println!(
            "  {:<13} {:<14} {:>7.4} {:>12.2} {:>12.2} {:>18}",
            p.status, short_u, p.hf, p.debt_usd, p.collateral_usd, bonus
        );
    }

    println!("\n--- Morpho Blue (Mainnet) Riskiest Positions ---");
    let morpho_liq_ready = morpho_res.iter().filter(|p| p.hf < 1.0).count();
    let morpho_watch = morpho_res.iter().filter(|p| p.hf < hf_threshold).count();
    println!(
        "  Active borrow pos: {} | LIQUIDATABLE (HF<1.0): {morpho_liq_ready} | HF<{hf_threshold:.2}: {morpho_watch}",
        morpho_res.len()
    );
    println!(
        "  {:<13} {:<15} {:<14} {:>7} {:>14} {:>6} {:>6} {:>14}",
        "Status", "Market", "Borrower", "HF", "Debt", "LLTV", "LIF%", "Est.Bonus"
    );
    for p in morpho_res.iter().take(top_n) {
        let pair: String = format!("{}/{}", p.col_symbol, p.loan_symbol)
            .chars()
            .take(14)
            .collect();
        let debt_str = format!("{:.4} {}", p.debt_human, p.loan_symbol);
        let bonus_str = format!("{:.4} {}", p.est_bonus_loan, p.loan_symbol);
        println!(
            "  {:<13} {:<15} {:<14} {:>7.4} {:>14} {:>5.1}% {:>5.2}% {:>14}",
            p.status,
            pair,
            short_addr(&p.borrower_str),
            p.hf,
            debt_str,
            p.lltv_pct,
            p.lif_bonus_pct,
            bonus_str
        );
    }
    println!();
    Ok(())
}

pub fn short_addr(s: &str) -> String {
    if s.len() >= 12 {
        format!("{}..{}", &s[..8], &s[s.len() - 4..])
    } else {
        s.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_loop(
    rpc: &RpcClient,
    cfg: &Config,
    lookback: u64,
    interval_secs: u64,
    hf_threshold: f64,
    min_debt_usd: f64,
    top_n: usize,
    est_gas_units: u64,
    once: bool,
) -> Result<()> {
    loop {
        if let Err(err) = run_scan(rpc, cfg, lookback, hf_threshold, min_debt_usd, top_n, est_gas_units).await {
            eprintln!("[warn] liquidation scan error: {err:#}");
        }
        if once {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
            _ = tokio::signal::ctrl_c() => {
                println!("\nStopped by user.");
                break;
            }
        }
    }
    Ok(())
}
