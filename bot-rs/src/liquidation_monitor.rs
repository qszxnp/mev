use crate::abi::{
    decode_erc20_symbol, AaveTokenData, IAaveOracle, IAaveProtocolDataProvider, IAaveV3Pool,
    IERC20Meta, IIrm, IMorphoBlue, IMulticall3, IOracle, MarketParams, MorphoMarket,
    AAVE_DATA_PROVIDER, AAVE_ORACLE, AAVE_V3_POOL, MORPHO_BLUE, MULTICALL3, TOPIC_AAVE_BORROW, TOPIC_AAVE_LIQ, TOPIC_MORPHO_BORROW, TOPIC_MORPHO_LIQ,
};
use crate::config::Config;
use crate::math::{
    morpho_interest, morpho_lif, morpho_to_assets_down, morpho_to_assets_up, u256_to_f64, ORACLE_PRICE_SCALE, WAD,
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

pub const WATCHLIST_CAP: usize = 20_000;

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
    write_atomic(path, &serde_json::to_string_pretty(data)?)
}

/// A crash halfway through a plain write would leave broken JSON, which loads as an empty list.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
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
    write_atomic(path, &serde_json::to_string_pretty(data)?)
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
            .and_then(|b| IERC20Meta::decimalsCall::abi_decode_returns(b).ok());
        // Guessing 18 would misprice the token by orders of magnitude; leave it unknown instead.
        let Some(decimals) = decimals else { continue };
        cache.insert(key.clone(), TokenMeta { symbol, decimals });
    }
    Ok(())
}

/// Keep a deduplicated, recency-ordered list capped at `cap` entries.
/// (Previously BTreeSet was used and "last cap" took lexicographically largest
/// addresses, silently evicting recently active positions at random.)
pub fn push_recent(vec: &mut Vec<String>, item: String, cap: usize) {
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

    let cap = WATCHLIST_CAP;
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
    /// `marketId:borrower`, as stored in the watchlist.
    pub key: String,
    pub market_params: MarketParams,
    /// Liquidation incentive factor and oracle price, for sizing partial liquidations.
    pub lif: U256,
    pub oracle_price: U256,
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

/// One Aave position: the collateral/debt pair with the largest liquidation bonus.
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
    pub hf: f64,
    pub debt_usd: f64,
    pub terms: AaveTerms,
}

/// Inputs of Aave's liquidation maths. Prices and `total_debt_base` use 8 decimals.
#[derive(Debug, Clone, Copy)]
pub struct AaveTerms {
    pub hf: U256,
    pub total_debt_base: U256,
    pub debt: U256,
    pub debt_price: U256,
    pub debt_unit: U256,
    pub coll: U256,
    pub coll_price: U256,
    pub coll_unit: U256,
    pub bonus_bps: U256,
    pub fee_bps: U256,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AaveSize {
    /// Value to pass as `debtToCover` (and to borrow with the flash loan).
    pub debt_to_cover: U256,
    /// Debt the pool will actually take.
    pub repaid: U256,
    /// Collateral the liquidator receives, after the protocol fee.
    pub received: U256,
}

impl AaveTerms {
    /// Mirrors `LiquidationLogic.executeLiquidationCall` (aave-v3-origin, v3.3 and later) for
    /// `share_bps` of the largest allowed amount. `None` when the pool would refuse it.
    pub fn size(&self, share_bps: u64) -> Option<AaveSize> {
        let bps = U256::from(10_000u64);
        let base = |v: u64| U256::from(v) * U256::from(100_000_000u64);
        let debt_base = (self.debt * self.debt_price).div_ceil(self.debt_unit);
        let coll_base = self.coll * self.coll_price / self.coll_unit;

        // Half of the *total* debt is the limit, but only for positions of $2000 and up that
        // are not deeply under water. Everything else may be, and often must be, closed fully.
        let mut max = self.debt;
        if coll_base >= base(2000)
            && debt_base >= base(2000)
            && self.hf > U256::from(950_000_000_000_000_000u64)
        {
            let half = self.total_debt_base / U256::from(2u64);
            if debt_base > half {
                max = half * self.debt_unit / self.debt_price;
            }
        }
        let cover = max * U256::from(share_bps) / bps;
        let wanted = self.debt_price * cover * self.coll_unit / (self.coll_price * self.debt_unit)
            * self.bonus_bps / bps;
        let (taken, repaid) = if wanted > self.coll {
            let need = self.coll_price * self.coll * self.debt_unit / (self.debt_price * self.coll_unit);
            (self.coll, (need * bps).div_ceil(self.bonus_bps))
        } else {
            (wanted, cover)
        };
        // Leaving less than $1000 of both debt and collateral reverts with MustNotLeaveDust.
        // One dollar of margin absorbs interest and rounding.
        if repaid < self.debt && taken < self.coll {
            let debt_left = (self.debt - repaid) * self.debt_price / self.debt_unit;
            let coll_left = (self.coll - taken) * self.coll_price / self.coll_unit;
            if debt_left < base(1001) || coll_left < base(1001) {
                return None;
            }
        }
        let bonus = taken - taken * bps / self.bonus_bps;
        let received = taken - (bonus * self.fee_bps).div_ceil(bps);
        // When a side is closed completely, interest accrued before inclusion must be covered
        // too, or dust is left behind. The pool only takes what it needs; the rest goes back.
        let closes = repaid == self.debt || taken == self.coll;
        let debt_to_cover = if closes {
            repaid + repaid / U256::from(1000u64) + U256::from(1u64)
        } else {
            repaid
        };
        (!received.is_zero() && !repaid.is_zero()).then_some(AaveSize { debt_to_cover, repaid, received })
    }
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

fn u256_to_u64(v: U256) -> u64 {
    v.saturating_to()
}

struct MarketInfo {
    raw: MorphoMarket,
    params: MarketParams,
    total_borrow_assets: U256,
    total_borrow_shares: U256,
}

/// `market()` reports debt as of the last interaction, but `liquidate` accrues interest first.
/// In quiet markets with a high LLTV that difference alone decides whether a position is liquidatable.
async fn accrue_interest(rpc: &RpcClient, markets: &mut HashMap<String, MarketInfo>) -> Result<()> {
    let ids: Vec<String> = markets
        .iter()
        .filter(|(_, m)| m.params.irm != Address::ZERO)
        .map(|(id, _)| id.clone())
        .collect();
    let mut calls = vec![(MULTICALL3, IMulticall3::getCurrentBlockTimestampCall {}.abi_encode())];
    for id in &ids {
        let m = &markets[id];
        calls.push((
            m.params.irm,
            IIrm::borrowRateViewCall { marketParams: m.params.clone(), market: m.raw.clone() }.abi_encode(),
        ));
    }
    let res = rpc.multicall3(&calls).await?;
    let word = |i: usize| res[i].as_ref().filter(|b| b.len() >= 32).map(|b| be_u256(b));
    let now = word(0).ok_or_else(|| anyhow::anyhow!("block timestamp unavailable"))?;
    for (i, id) in ids.iter().enumerate() {
        let (Some(rate), Some(m)) = (word(i + 1), markets.get_mut(id)) else { continue };
        let elapsed = now.saturating_sub(U256::from(m.raw.lastUpdate));
        m.total_borrow_assets += morpho_interest(m.total_borrow_assets, rate, elapsed);
    }
    Ok(())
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
                raw: MorphoMarket {
                    totalSupplyAssets: mk.totalSupplyAssets,
                    totalSupplyShares: mk.totalSupplyShares,
                    totalBorrowAssets: mk.totalBorrowAssets,
                    totalBorrowShares: mk.totalBorrowShares,
                    lastUpdate: mk.lastUpdate,
                    fee: mk.fee,
                },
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

    accrue_interest(rpc, &mut markets).await?;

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
    // These reads are cheap, so more of them fit in one request than the default.
    let res = rpc.multicall3_at(&calls, "latest", 400).await?;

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
        let (Some(loan_meta), Some(col_meta)) = (token_cache.get(&loan_key), token_cache.get(&col_key))
        else {
            continue;
        };
        let (loan_symbol, loan_dec) = (loan_meta.symbol.clone(), loan_meta.decimals);
        let (col_symbol, col_dec) = (col_meta.symbol.clone(), col_meta.decimals);

        out.push(MorphoCandidate {
            key: format!("{mid_s}:{user_s}"),
            market_params: m.params.clone(),
            lif,
            oracle_price: price,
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

struct AaveReserveInfo {
    asset: Address,
    symbol: String,
    decimals: u8,
    bonus_bps: u64,
    protocol_fee_bps: u64,
    /// Position in the pool's reserve list, which is also its bit in the eMode bitmaps.
    id: usize,
    price: U256,
}

#[derive(Debug, Clone)]
pub struct AaveAccount {
    pub user: String,
    pub addr: Address,
    pub hf: f64,
    pub hf_wad: U256,
    pub debt_base: U256,
}

/// Health of each user; `None` where the call failed.
pub async fn aave_accounts(rpc: &RpcClient, users: &[String]) -> Result<Vec<AaveAccount>> {
    let valid: Vec<(String, Address)> = users
        .iter()
        .filter_map(|u| Address::from_str(u).ok().map(|a| (u.clone(), a)))
        .collect();
    let calls: Vec<_> = valid
        .iter()
        .map(|(_, a)| (AAVE_V3_POOL, IAaveV3Pool::getUserAccountDataCall { user: *a }.abi_encode()))
        .collect();
    let res = rpc.multicall3(&calls).await?;
    Ok(valid
        .into_iter()
        .zip(res)
        .filter_map(|((user, addr), b)| {
            let d = IAaveV3Pool::getUserAccountDataCall::abi_decode_returns(&b?).ok()?;
            Some(AaveAccount {
                user,
                addr,
                hf: u256_to_f64(d.healthFactor, 18),
                hf_wad: d.healthFactor,
                debt_base: d.totalDebtBase,
            })
        })
        .collect())
}

async fn aave_reserves(rpc: &RpcClient) -> Result<Vec<AaveReserveInfo>> {
    let raw = rpc
        .eth_call_raw(
            None,
            AAVE_DATA_PROVIDER,
            &IAaveProtocolDataProvider::getAllReservesTokensCall {}.abi_encode(),
        )
        .await?;
    let list: Vec<AaveTokenData> =
        IAaveProtocolDataProvider::getAllReservesTokensCall::abi_decode_returns(&raw)?;
    let reserve_data = alloy_primitives::keccak256("getReserveData(address)")[..4].to_vec();
    let mut calls = Vec::with_capacity(list.len() * 2);
    for r in &list {
        let mut data = reserve_data.clone();
        data.extend_from_slice(r.tokenAddress.into_word().as_slice());
        calls.push((AAVE_V3_POOL, data));
        calls.push((AAVE_ORACLE, IAaveOracle::getAssetPriceCall { asset: r.tokenAddress }.abi_encode()));
    }
    let res = rpc.multicall3(&calls).await?;
    let mut out = Vec::new();
    for (r, pair) in list.iter().zip(res.chunks(2)) {
        let (Some(rd), Some(pb)) = (&pair[0], &pair[1]) else { continue };
        // ReserveDataLegacy: word 0 is the packed configuration, word 7 the reserve id.
        let (Some(cfg), Some(id)) = (rd.get(..32), rd.get(7 * 32..8 * 32)) else { continue };
        let packed = U256::from_be_slice(cfg);
        let bits = |shift: usize, mask: u64| u256_to_u64((packed >> shift) & U256::from(mask));
        let price = be_u256(pb);
        if bits(56, 1) == 0 || price.is_zero() {
            continue;
        }
        out.push(AaveReserveInfo {
            asset: r.tokenAddress,
            symbol: r.symbol.clone(),
            decimals: bits(48, 0xFF) as u8,
            bonus_bps: bits(32, 0xFFFF),
            protocol_fee_bps: bits(152, 0xFFFF),
            id: u256_to_u64(U256::from_be_slice(id)) as usize,
            price,
        });
    }
    Ok(out)
}

/// Collateral/debt pair with the largest bonus for each liquidatable account.
pub async fn collect_aave_candidates(
    rpc: &RpcClient,
    accounts: &[AaveAccount],
) -> Result<Vec<AaveCandidate>> {
    if accounts.is_empty() {
        return Ok(Vec::new());
    }
    let reserves = aave_reserves(rpc).await?;

    // eMode: which category each user is in, then that category's bonus and collateral set.
    let calls: Vec<_> = accounts
        .iter()
        .map(|a| (AAVE_V3_POOL, IAaveV3Pool::getUserEModeCall { user: a.addr }.abi_encode()))
        .collect();
    let modes: Vec<Option<u8>> = rpc
        .multicall3(&calls)
        .await?
        .iter()
        .map(|b| b.as_ref().map(|b| u256_to_u64(be_u256(b)) as u8))
        .collect();
    let ids: Vec<u8> = modes.iter().flatten().copied().filter(|m| *m != 0).collect::<BTreeSet<_>>().into_iter().collect();
    let mut calls = Vec::new();
    for id in &ids {
        calls.push((AAVE_V3_POOL, IAaveV3Pool::getEModeCategoryDataCall { id: *id }.abi_encode()));
        calls.push((AAVE_V3_POOL, IAaveV3Pool::getEModeCategoryCollateralBitmapCall { id: *id }.abi_encode()));
    }
    let res = rpc.multicall3(&calls).await?;
    let mut categories: HashMap<u8, (u64, U256)> = HashMap::new();
    for (id, pair) in ids.iter().zip(res.chunks(2)) {
        let data = pair[0]
            .as_ref()
            .and_then(|b| IAaveV3Pool::getEModeCategoryDataCall::abi_decode_returns(b).ok());
        if let (Some(d), Some(bitmap)) = (data, &pair[1]) {
            categories.insert(*id, (d.liquidationBonus as u64, be_u256(bitmap)));
        }
    }

    let mut calls = Vec::with_capacity(accounts.len() * reserves.len());
    for a in accounts {
        for r in &reserves {
            calls.push((
                AAVE_DATA_PROVIDER,
                IAaveProtocolDataProvider::getUserReserveDataCall { asset: r.asset, user: a.addr }.abi_encode(),
            ));
        }
    }
    let res = rpc.multicall3(&calls).await?;
    let unit = |d: u8| U256::from(10u64).pow(U256::from(d));
    let mut out = Vec::new();
    for ((a, mode), rows) in accounts.iter().zip(&modes).zip(res.chunks(reserves.len().max(1))) {
        // With an unknown eMode the bonus is unknown, and a wrong one makes the swap revert.
        let Some(mode) = mode else { continue };
        let category = match mode {
            0 => None,
            m => match categories.get(m) {
                Some(c) => Some(c),
                None => {
                    eprintln!("[warn] Aave {}: eMode {m} 数据读取失败，跳过", short_addr(&a.user));
                    continue;
                }
            },
        };
        let rows: Vec<_> = reserves
            .iter()
            .zip(rows)
            .filter_map(|(r, b)| {
                let d = IAaveProtocolDataProvider::getUserReserveDataCall::abi_decode_returns(b.as_ref()?).ok()?;
                Some((r, d))
            })
            .collect();
        let mut best: Option<(f64, AaveCandidate)> = None;
        for (c, cd) in rows.iter().filter(|(_, d)| d.usageAsCollateralEnabled && !d.currentATokenBalance.is_zero()) {
            let bonus = match category {
                Some((bonus, bitmap)) if bitmap.bit(c.id) => *bonus,
                _ => c.bonus_bps,
            };
            if bonus <= 10_000 {
                continue;
            }
            for (d, dd) in rows.iter().filter(|(_, d)| !d.currentVariableDebt.is_zero()) {
                if d.asset == c.asset {
                    continue;
                }
                let terms = AaveTerms {
                    hf: a.hf_wad,
                    total_debt_base: a.debt_base,
                    debt: dd.currentVariableDebt,
                    debt_price: d.price,
                    debt_unit: unit(d.decimals),
                    coll: cd.currentATokenBalance,
                    coll_price: c.price,
                    coll_unit: unit(c.decimals),
                    bonus_bps: U256::from(bonus),
                    fee_bps: U256::from(c.protocol_fee_bps),
                };
                let Some(size) = terms.size(10_000) else { continue };
                let gain = u256_to_f64(size.received, c.decimals) * u256_to_f64(c.price, 8)
                    - u256_to_f64(size.repaid, d.decimals) * u256_to_f64(d.price, 8);
                if best.as_ref().is_none_or(|(g, _)| gain > *g) {
                    best = Some((
                        gain,
                        AaveCandidate {
                            user: a.user.clone(),
                            borrower: a.addr,
                            collateral_asset: c.asset,
                            debt_asset: d.asset,
                            coll_symbol: c.symbol.clone(),
                            debt_symbol: d.symbol.clone(),
                            coll_dec: c.decimals,
                            debt_dec: d.decimals,
                            hf: a.hf,
                            debt_usd: u256_to_f64(a.debt_base, 8),
                            terms,
                        },
                    ));
                }
            }
        }
        out.extend(best.map(|(_, c)| c));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// $`debt` of a 6-decimal $1 token against `coll` WETH at $2000; 5% bonus, 10% fee on it.
    fn terms(debt: u64, coll_usd: u64, hf_pct: u64) -> AaveTerms {
        let e8 = U256::from(100_000_000u64);
        let wad = U256::from(WAD);
        AaveTerms {
            hf: wad * U256::from(hf_pct) / U256::from(100u64),
            total_debt_base: U256::from(debt) * e8,
            debt: U256::from(debt) * U256::from(1_000_000u64),
            debt_price: e8,
            debt_unit: U256::from(1_000_000u64),
            coll: U256::from(coll_usd) * wad / U256::from(2000u64),
            coll_price: U256::from(2000u64) * e8,
            coll_unit: wad,
            bonus_bps: U256::from(10_500u64),
            fee_bps: U256::from(1000u64),
        }
    }
    fn usd6(v: u64) -> U256 {
        U256::from(v) * U256::from(1_000_000u64)
    }

    #[test]
    fn aave_small_positions_are_closed_in_full() {
        let s = terms(1500, 1900, 98).size(10_000).unwrap();
        assert_eq!(s.repaid, usd6(1500));
        assert!(s.debt_to_cover > s.repaid); // room for interest, so no dust is left
        assert!(terms(1500, 1900, 98).size(5_000).is_none()); // would leave dust
    }

    #[test]
    fn aave_large_positions_are_limited_to_half_unless_deeply_under_water() {
        assert_eq!(terms(10_000, 12_000, 98).size(10_000).unwrap().repaid, usd6(5_000));
        assert_eq!(terms(10_000, 12_000, 94).size(10_000).unwrap().repaid, usd6(10_000));
        // Half of the total debt, not of this reserve's debt.
        let mut t = terms(10_000, 30_000, 98);
        t.total_debt_base *= U256::from(2u64);
        assert_eq!(t.size(10_000).unwrap().repaid, usd6(10_000));
    }

    #[test]
    fn aave_repayment_shrinks_when_collateral_runs_out() {
        // $1050 of collateral pays for $1000 of debt at a 5% bonus.
        let s = terms(5_000, 1_050, 20).size(10_000).unwrap();
        assert_eq!(s.repaid, usd6(1000));
        // 10% of the $50 bonus goes to the protocol: $1045 at $2000 each.
        assert_eq!(s.received, U256::from(WAD) * U256::from(1045u64) / U256::from(2000u64));
    }
}
