//! Morpho Blue and Aave V3 liquidations on the deployed `LiquidationExecutor`.
//!
//! Per block: find positions whose health factor is below 1, size the liquidation by the
//! protocol's own rules, quote the collateral sale on KyberSwap, measure the real profit with
//! `eth_call`, and only then submit a private bundle. New borrowers are learned from event logs.

use crate::abi::{
    AaveLiqPlan, IAaveOracle, IERC20Meta, ILiquidationExecutor, IWETH9, MorphoLiqPlan, AAVE_ORACLE,
    AAVE_V3_POOL, KYBER_ROUTER_V2, MORPHO_BLUE, WETH,
};
use crate::bundle::{sign_eip1559_tx, FlashbotsBundleClient};
use crate::config::Config;
use crate::liquidation_monitor::{
    aave_accounts, collect_aave_candidates, collect_morpho_positions, discover_resilient,
    load_token_cache, load_watchlist, push_recent, save_token_cache, save_watchlist, short_addr,
    AaveCandidate, MorphoCandidate, TokenCache, Watchlist, WATCHLIST_CAP,
};
use crate::live::{follow_heads, single_instance, wallet_problems, Head, EXIT_NEEDS_ATTENTION};
use crate::math::{u256_to_f64, ORACLE_PRICE_SCALE, WAD};
use crate::rpc::{parse_hex_u256, parse_hex_u64, RpcClient};
use alloy_primitives::{keccak256, Address, Bytes, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const KYBER_API: &str = "https://aggregator-api.kyberswap.com/ethereum/api/v1";
const MORPHO_API: &str = "https://api.morpho.org/graphql";
/// Positions below this health factor are checked every block, the rest once per `COLD_BLOCKS`.
const HOT_HF: f64 = 1.08;
const COLD_BLOCKS: u64 = 50;
/// How long a position that could not be liquidated profitably is left alone.
const COOLDOWN_BLOCKS: u64 = 10;
/// Smaller Aave debts cannot pay for the gas.
const MIN_AAVE_DEBT_USD: u64 = 100;
/// Below this a position is old bad debt rather than something the last price move caused.
const FRESH_HF: f64 = 0.95;
const WORTHLESS_LOSS: f64 = 0.05;
/// First and longest ban for a collateral that sells far below its oracle price.
const BAN_BLOCKS: (u64, u64) = (25, 1200);
/// Quoting may run this long before a newer block takes precedence over the rest of the queue.
const QUEUE_BUDGET: Duration = Duration::from_secs(8);
const DISCOVERY_BLOCKS: u64 = 5;
const API_REFRESH: Duration = Duration::from_secs(1800);
const SUMMARY_BLOCKS: u64 = 300;
/// The same signed transaction is offered for this many consecutive blocks.
const TARGET_BLOCKS: u64 = 2;
/// Shares of the allowed amount: a large sale can move the price more than the bonus pays.
const SIZES_BPS: [u64; 3] = [10_000, 4_000, 1_500];
const SCAN_TIMEOUT: Duration = Duration::from_secs(40);

pub struct Options {
    pub check_near: bool,
    pub max_quotes: usize,
    pub bribe_ratio: f64,
    pub min_net_usd: f64,
    pub lookback: u64,
    pub max_reverts: u32,
    pub once: bool,
}

fn f64_to_wei(v: f64) -> U256 {
    if !v.is_finite() || v <= 0.0 {
        return U256::ZERO;
    }
    let s = format!("{:.0}", (v * 1e18).round());
    U256::from_str_radix(&s, 10).unwrap_or(U256::ZERO)
}

fn usd_to_token_raw(usd: f64, price_usd: f64, decimals: u8) -> U256 {
    if !usd.is_finite() || usd <= 0.0 || !price_usd.is_finite() || price_usd <= 0.0 {
        return U256::ZERO;
    }
    let raw = (usd / price_usd) * 10f64.powi(decimals as i32);
    if !raw.is_finite() || raw <= 0.0 {
        return U256::ZERO;
    }
    let s = format!("{:.0}", raw.round());
    U256::from_str_radix(&s, 10).unwrap_or(U256::ZERO)
}


async fn kyber_get_route(
    http: &Client,
    base: &str,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Option<Value> {
    let url = format!(
        "{base}/routes?tokenIn={token_in:#x}&tokenOut={token_out:#x}&amountIn={amount_in}"
    );
    for _ in 0..2 {
        let resp = match http.get(&url).send().await {
            Ok(r) => r,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        if resp.status().is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                if data.get("code").and_then(|v| v.as_i64()) == Some(0) {
                    if let Some(rs) = data.get("data").and_then(|d| d.get("routeSummary")) {
                        return Some(rs.clone());
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    None
}

async fn kyber_build_calldata(
    http: &Client,
    base: &str,
    route_summary: &Value,
    sender_and_recipient: Address,
    slippage_bps: u64,
) -> Option<(Address, Bytes)> {
    let deadline = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        + 120;
    let body = json!({
        "routeSummary": route_summary,
        "sender": format!("{sender_and_recipient:#x}"),
        "recipient": format!("{sender_and_recipient:#x}"),
        "slippageTolerance": slippage_bps,
        "deadline": deadline,
        "enableGasEstimation": false,
        "source": "mev-bot-liq",
    });
    for _ in 0..2 {
        let resp = match http
            .post(format!("{base}/route/build"))
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(600)).await;
                continue;
            }
        };
        if resp.status().is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                if data.get("code").and_then(|v| v.as_i64()) == Some(0) {
                    if let Some(inner) = data.get("data") {
                        let router_s = inner.get("routerAddress").and_then(|v| v.as_str());
                        let calldata_s = inner.get("data").and_then(|v| v.as_str());
                        if let (Some(rs), Some(cd)) = (router_s, calldata_s) {
                            if let (Ok(router), Ok(bytes)) = (
                                Address::from_str(rs),
                                alloy_primitives::hex::decode(cd),
                            ) {
                                return Some((router, Bytes::from(bytes)));
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    None
}

/// Send an owner transaction (sweep profit etc.) and wait for it to be mined.
async fn send_owner_tx(
    rpc: &RpcClient,
    cfg: &Config,
    signer: &PrivateKeySigner,
    to: Address,
    data: Vec<u8>,
    gas_limit: u64,
) -> Result<String> {
    let nonce = rpc.tx_count_pending(signer.address()).await?;
    let (_, base_fee) = rpc.latest_block_and_base_fee().await?;
    let max_fee = (base_fee * U256::from(2u64))
        .max(rpc.gas_price().await? * U256::from(2u64))
        + U256::from(1_000_000u64);
    let max_fee_u128: u128 = max_fee.try_into().unwrap_or(1_000_000_000);
    let raw = sign_eip1559_tx(
        &cfg.executor_private_key,
        cfg.chain_id,
        nonce,
        to,
        U256::ZERO,
        gas_limit,
        max_fee_u128,
        50_000_000u128,
        Bytes::from(data),
    )?;
    let h = rpc.send_raw_transaction(&raw).await?;
    let _ = wait_receipt(rpc, &h, 45).await;
    Ok(h)
}

async fn wait_receipt(rpc: &RpcClient, tx_hash: &str, timeout_secs: u64) -> Option<Value> {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(timeout_secs) {
        if let Ok(Some(rc)) = rpc.transaction_receipt(tx_hash).await {
            return Some(rc);
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    None
}


enum Position {
    Morpho(Box<MorphoCandidate>),
    Aave(Box<AaveCandidate>),
}

/// One way to liquidate a position: how much is repaid and how much collateral comes back.
#[derive(Clone, Copy, Debug)]
struct Size {
    share_bps: u64,
    repaid: U256,
    received: U256,
    /// Aave only: `debtToCover`.
    cover: U256,
}

struct Quote {
    size: Size,
    route: Value,
    pnl: f64,
    /// Loss as a share of the debt repaid.
    loss_ratio: f64,
}

enum Quoted {
    Good(Quote),
    Bad,
    /// Even a small sale loses far more than fees and slippage explain.
    Worthless,
}

struct Money {
    min_profit: U256,
    bribe: U256,
    unwrap: bool,
}

impl Position {
    fn key(&self) -> &str {
        match self {
            Position::Morpho(c) => &c.key,
            Position::Aave(c) => &c.user,
        }
    }
    fn hf(&self) -> f64 {
        match self {
            Position::Morpho(c) => c.hf,
            Position::Aave(c) => c.hf,
        }
    }
    fn collateral(&self) -> (Address, &str, u8) {
        match self {
            Position::Morpho(c) => (c.col_tok, &c.col_symbol, c.col_dec),
            Position::Aave(c) => (c.collateral_asset, &c.coll_symbol, c.coll_dec),
        }
    }
    fn loan(&self) -> (Address, &str, u8) {
        match self {
            Position::Morpho(c) => (c.loan_tok, &c.loan_symbol, c.loan_dec),
            Position::Aave(c) => (c.debt_asset, &c.debt_symbol, c.debt_dec),
        }
    }
    fn describe(&self) -> String {
        let (venue, who) = match self {
            Position::Morpho(c) => ("Morpho", &c.borrower_str),
            Position::Aave(c) => ("Aave", &c.user),
        };
        format!(
            "{venue} {}/{} {} HF={:.4}",
            self.collateral().1,
            self.loan().1,
            short_addr(who),
            self.hf()
        )
    }

    fn size(&self, share_bps: u64) -> Option<Size> {
        match self {
            Position::Morpho(c) => morpho_size(c, share_bps),
            Position::Aave(c) => c.terms.size(share_bps).map(|s| Size {
                share_bps,
                repaid: s.repaid,
                // The oracle price and rounding can shift by a hair before inclusion, and
                // swapping more than was received reverts.
                received: s.received - s.received / U256::from(10_000u64),
                cover: s.debt_to_cover,
            }),
        }
    }

    /// Value gained at oracle prices before selling the collateral, in loan tokens.
    fn oracle_gain(&self, size: &Size) -> f64 {
        let dec = self.loan().2;
        let value = match self {
            Position::Morpho(c) => size.received * c.oracle_price / U256::from(ORACLE_PRICE_SCALE),
            Position::Aave(c) => {
                size.received * c.terms.coll_price * c.terms.debt_unit
                    / (c.terms.debt_price * c.terms.coll_unit)
            }
        };
        u256_to_f64(value, dec) - u256_to_f64(size.repaid, dec)
    }

    fn calldata(&self, size: &Size, router: Address, swap: &Bytes, money: &Money, deadline: u64) -> Vec<u8> {
        match self {
            Position::Morpho(c) => {
                let whole = size.share_bps == 10_000 && c.use_repaid_shares;
                ILiquidationExecutor::liquidateMorphoCall {
                    plan: MorphoLiqPlan {
                        params: c.market_params.clone(),
                        borrower: c.borrower,
                        seizedAssets: if whole { U256::ZERO } else { size.received },
                        repaidShares: if whole { c.borrow_shares } else { U256::ZERO },
                        swapRouter: router,
                        swapCalldata: swap.clone(),
                        minProfit: money.min_profit,
                        bribeWei: money.bribe,
                        deadline: U256::from(deadline),
                        unwrapWethForBribe: money.unwrap,
                    },
                }
                .abi_encode()
            }
            Position::Aave(c) => ILiquidationExecutor::liquidateAaveCall {
                plan: AaveLiqPlan {
                    collateralAsset: c.collateral_asset,
                    debtAsset: c.debt_asset,
                    borrower: c.borrower,
                    debtToCover: size.cover,
                    swapRouter: router,
                    swapCalldata: swap.clone(),
                    minProfit: money.min_profit,
                    bribeWei: money.bribe,
                    deadline: U256::from(deadline),
                    unwrapWethForBribe: money.unwrap,
                },
            }
            .abi_encode(),
        }
    }
}

/// Morpho allows any amount. Closing everything goes by debt shares, a part by collateral.
fn morpho_size(c: &MorphoCandidate, share_bps: u64) -> Option<Size> {
    let received = c.est_seized_col * U256::from(share_bps) / U256::from(10_000u64);
    if received.is_zero() {
        return None;
    }
    let repaid = if share_bps == 10_000 {
        c.est_repaid_loan
    } else {
        let value = (received * c.oracle_price).div_ceil(U256::from(ORACLE_PRICE_SCALE));
        (value * U256::from(WAD)).div_ceil(c.lif)
    };
    Some(Size { share_bps, repaid, received, cover: U256::ZERO })
}

/// How to pay the builder and what the contract must check, given the simulated profit.
#[derive(Debug, PartialEq)]
struct Split {
    /// Paid by the contract out of WETH profit.
    bribe: U256,
    /// Paid by the wallet as priority fee, when the profit is in another token.
    tip_per_gas: U256,
    min_profit: U256,
    net_usd: f64,
}

/// `None` when the profit does not cover gas plus `min_net_usd`.
#[allow(clippy::too_many_arguments)]
fn split(
    profit: U256,
    loan_dec: u8,
    loan_usd: f64,
    eth_usd: f64,
    loan_is_weth: bool,
    gas: u64,
    gas_price: U256,
    min_net_usd: f64,
    bribe_ratio: f64,
) -> Option<Split> {
    let profit_usd = u256_to_f64(profit, loan_dec) * loan_usd;
    let gas_usd = u256_to_f64(U256::from(gas) * gas_price, 18) * eth_usd;
    let surplus = profit_usd - gas_usd - min_net_usd;
    if !surplus.is_finite() || surplus <= 0.0 || eth_usd <= 0.0 || loan_usd <= 0.0 {
        return None;
    }
    let bribe_usd = surplus * bribe_ratio.clamp(0.0, 0.95);
    let bribe_wei = f64_to_wei(bribe_usd / eth_usd);
    let min_profit = usd_to_token_raw(gas_usd + min_net_usd + bribe_usd, loan_usd, loan_dec).min(profit);
    let (bribe, tip) = if loan_is_weth {
        (bribe_wei.min(min_profit), U256::ZERO)
    } else {
        (U256::ZERO, bribe_wei / U256::from(gas.max(1)))
    };
    Some(Split { bribe, tip_per_gas: tip, min_profit, net_usd: surplus - bribe_usd + min_net_usd })
}

#[derive(Default)]
struct Stats {
    blocks: u64,
    failed_blocks: u64,
    found: u64,
    verified: u64,
    sent: u64,
    mined: u64,
    reverted: u32,
    missed: u64,
}

struct Bot<'a> {
    rpc: &'a RpcClient,
    log_rpc: RpcClient,
    cfg: &'a Config,
    opts: &'a Options,
    live: bool,
    http: Client,
    kyber: String,
    bundles: FlashbotsBundleClient,
    executor: Option<Address>,
    from: Option<Address>,
    watch: Watchlist,
    tokens: TokenCache,
    /// Last known health factor of each watched position.
    health: HashMap<String, f64>,
    /// Position -> block until which it is ignored.
    cooldown: HashMap<String, u64>,
    prices: HashMap<Address, f64>,
    /// (collateral, loan) -> (banned until block, length of the last ban).
    banned: HashMap<(Address, Address), (u64, u64)>,
    /// Positions below the liquidation line that were not worth it, this block.
    ignored: usize,
    heads: Option<watch::Receiver<Head>>,
    last_api: Option<Instant>,
    stats: Stats,
}

impl Bot<'_> {
    fn head(&self) -> Option<Head> {
        self.heads.as_ref().map(|rx| *rx.borrow()).filter(|h| h.number > 0)
    }

    async fn latest(&self, seen: Head) -> Result<Head> {
        match self.head() {
            Some(h) if h.number >= seen.number => Ok(h),
            _ => {
                let (number, base_fee) = self.rpc.latest_block_and_base_fee().await?;
                Ok(Head { number, base_fee })
            }
        }
    }

    /// Read the prices of all `tokens` in one request.
    async fn load_prices(&mut self, tokens: impl Iterator<Item = Address>) -> Result<()> {
        let missing: Vec<Address> = tokens
            .filter(|t| !self.prices.contains_key(t))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let calls: Vec<_> = missing
            .iter()
            .map(|t| (AAVE_ORACLE, IAaveOracle::getAssetPriceCall { asset: *t }.abi_encode()))
            .collect();
        for (t, b) in missing.iter().zip(self.rpc.multicall3(&calls).await?) {
            let p = b
                .as_ref()
                .and_then(|b| b.get(..32))
                .map_or(0.0, |b| u256_to_f64(U256::from_be_slice(b), 8));
            self.prices.insert(*t, p);
        }
        Ok(())
    }

    /// USD price from Aave's oracle, or `None` for a token it does not list. Anyone can open a
    /// Morpho market with a worthless token, so an unlisted token's "profit" counts for nothing.
    async fn price(&mut self, token: Address) -> Result<Option<f64>> {
        self.load_prices(std::iter::once(token)).await?;
        Ok(self.prices.get(&token).copied().filter(|p| *p > 0.0))
    }

    /// Watched entries due this block: risky or never seen ones, plus a rotating slice.
    fn due(&self, entries: &[String], block: u64) -> Vec<String> {
        entries
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                self.opts.once
                    || self.health.get(*e).is_none_or(|hf| *hf < HOT_HF)
                    || (*i as u64) % COLD_BLOCKS == block % COLD_BLOCKS
            })
            .map(|(_, e)| e.clone())
            .collect()
    }

    async fn scan(&mut self, head: Head) -> Result<Vec<Position>> {
        let morpho_due = self.due(&self.watch.morpho_positions, head.number);
        let aave_due = self.due(&self.watch.aave_users, head.number);
        let (morpho, accounts) = tokio::try_join!(
            collect_morpho_positions(self.rpc, &morpho_due, HOT_HF, &mut self.tokens),
            aave_accounts(self.rpc, &aave_due),
        )?;

        self.load_prices(morpho.iter().map(|c| c.loan_tok).chain([WETH])).await?;

        // Only positions worth liquidating stay on the every-block list. No debt, no trusted
        // price or a bonus below the minimum profit: look again every `COLD_BLOCKS`.
        for e in &morpho_due {
            self.health.insert(e.clone(), f64::MAX);
        }
        let mut worth = Vec::new();
        for c in morpho {
            let usd = self.prices.get(&c.loan_tok).copied().unwrap_or(0.0);
            if c.est_bonus_loan * usd >= self.opts.min_net_usd {
                self.health.insert(c.key.clone(), c.hf);
                worth.push(c);
            } else if c.hf < 1.0 {
                self.ignored += 1;
                if self.opts.once && self.ignored <= 10 {
                    let why = if usd > 0.0 {
                        format!("奖励只有 ${:.4}", c.est_bonus_loan * usd)
                    } else {
                        "借款币在 Aave 预言机没有报价".into()
                    };
                    println!(
                        "  [忽略] Morpho {}/{} {} HF={:.4} 债务 {:.4}：{why}",
                        c.col_symbol, c.loan_symbol, short_addr(&c.borrower_str), c.hf, c.debt_human
                    );
                }
            }
        }
        let morpho = worth;
        let min_debt = U256::from(MIN_AAVE_DEBT_USD) * U256::from(100_000_000u64);
        for a in &accounts {
            let hf = if a.debt_base >= min_debt { a.hf } else { f64::MAX };
            self.health.insert(a.user.clone(), hf);
        }

        let limit = if self.opts.check_near { 1.04 } else { 1.0 };
        let mut risky: Vec<_> = accounts
            .into_iter()
            .filter(|a| a.hf < limit && a.debt_base >= min_debt)
            .filter(|a| self.cooldown.get(&a.user).is_none_or(|b| *b <= head.number))
            .collect();
        risky.sort_by(|a, b| a.hf.total_cmp(&b.hf));
        if self.opts.check_near {
            risky.truncate(self.opts.max_quotes);
        }
        let aave = collect_aave_candidates(self.rpc, &risky).await?;

        let mut out: Vec<Position> = morpho
            .into_iter()
            .filter(|c| c.hf < limit)
            .map(|c| Position::Morpho(Box::new(c)))
            .chain(aave.into_iter().map(|c| Position::Aave(Box::new(c))))
            .filter(|p| self.cooldown.get(p.key()).is_none_or(|b| *b <= head.number))
            .collect();
        out.retain(|p| !self.is_banned(p, head.number));
        Ok(out)
    }

    fn is_banned(&self, p: &Position, block: u64) -> bool {
        self.banned.get(&(p.collateral().0, p.loan().0)).is_some_and(|(until, _)| *until > block)
    }

    /// Stop quoting a collateral nobody buys near its oracle price. Every borrower in such a
    /// market looks profitable, so without this they crowd out real opportunities. Collateral
    /// priced by Aave is exempt: there a bad quote is more likely a passing fault.
    async fn ban(&mut self, p: &Position, block: u64) -> Result<()> {
        let (coll, sym, _) = p.collateral();
        if self.price(coll).await?.is_some() {
            return Ok(());
        }
        let key = (coll, p.loan().0);
        let blocks = self.banned.get(&key).map_or(BAN_BLOCKS.0, |(_, n)| (n * 4).min(BAN_BLOCKS.1));
        self.banned.insert(key, (block + blocks, blocks));
        println!("  [拉黑] {sym}/{} 卖不到预言机价格，{blocks} 个区块内不再报价", p.loan().1);
        Ok(())
    }

    fn nearest(&self) -> String {
        let mut v: Vec<(&String, f64)> =
            self.health.iter().map(|(k, v)| (k, *v)).filter(|(_, v)| *v >= 1.0 && *v < HOT_HF).collect();
        v.sort_by(|a, b| a.1.total_cmp(&b.1));
        let text: Vec<String> = v
            .iter()
            .take(3)
            .map(|(k, hf)| match k.split_once(':') {
                Some((_, user)) => format!("Morpho {} {hf:.4}", short_addr(user)),
                None => format!("Aave {} {hf:.4}", short_addr(k)),
            })
            .collect();
        format!("{}个 {}", v.len(), text.join(", "))
    }

    async fn on_block(&mut self, head: Head) -> Result<()> {
        let started = Instant::now();
        let requests = self.rpc.requests_sent();
        self.prices.clear();
        self.ignored = 0;
        self.cooldown.retain(|_, b| *b > head.number);
        let positions = tokio::time::timeout(SCAN_TIMEOUT, self.scan(head))
            .await
            .map_err(|_| anyhow!("扫描超时"))??;
        let eth_usd = self.price(WETH).await?.ok_or_else(|| anyhow!("查不到 ETH 价格，跳过这个区块"))?;

        // Most valuable first.
        let mut queue = Vec::new();
        for p in positions {
            let price = self.price(p.loan().0).await?;
            let gain = SIZES_BPS.iter().find_map(|s| p.size(*s)).map(|s| p.oracle_gain(&s));
            match (price, gain) {
                (Some(usd), Some(g)) if g * usd >= self.opts.min_net_usd => queue.push((g * usd, usd, p)),
                _ => {
                    self.ignored += 1;
                    self.cooldown.insert(p.key().to_string(), head.number + COOLDOWN_BLOCKS);
                }
            }
        }
        // Fresh ones first, then by value.
        queue.sort_by(|a, b| {
            let stale = |p: &Position| p.hf() < FRESH_HF;
            stale(&a.2).cmp(&stale(&b.2)).then(b.0.total_cmp(&a.0))
        });
        println!(
            "[{}] block={} baseFee={:.4}gwei ETH=${eth_usd:.0} | 监控 Morpho={} Aave={} | 可清算={} 忽略={} 拉黑币种={} | 值得盯的 {} | {}ms {}次请求",
            Local::now().format("%H:%M:%S"),
            head.number,
            u256_to_f64(head.base_fee, 9),
            self.watch.morpho_positions.len(),
            self.watch.aave_users.len(),
            queue.iter().filter(|(_, _, p)| p.hf() < 1.0).count(),
            self.ignored,
            self.banned.values().filter(|(until, _)| *until > head.number).count(),
            self.nearest(),
            started.elapsed().as_millis(),
            self.rpc.requests_sent() - requests
        );
        let quoting = Instant::now();
        let mut quoted = 0;
        for (gain, usd, p) in queue {
            if self.is_banned(&p, head.number) {
                continue;
            }
            if self.opts.check_near && quoted >= self.opts.max_quotes {
                break;
            }
            // Whatever is left is found again by the next scan, with fresh prices.
            if quoting.elapsed() > QUEUE_BUDGET && self.head().is_some_and(|h| h.number > head.number) {
                println!("[提示] 已有新区块，剩下的仓位下次再查");
                break;
            }
            quoted += 1;
            let near = p.hf() >= 1.0;
            println!(
                "[{}] {} | 理论奖励 ${gain:.2}",
                if near { "接近清算" } else { "发现清算机会" },
                p.describe()
            );
            self.stats.found += u64::from(!near);
            let sent = self.stats.sent;
            // One bad position must not stop the others.
            match self.liquidate(&p, head, usd, eth_usd).await {
                Ok(()) => {}
                Err(e) => println!("  [错误] {e:#}"),
            }
            // A bundle that lost the race is worth offering again if the position is still there.
            if self.stats.sent == sent {
                let blocks = if p.hf() < FRESH_HF { COLD_BLOCKS } else { COOLDOWN_BLOCKS };
                self.cooldown.insert(p.key().to_string(), head.number + blocks);
            }
            if self.stats.reverted >= self.opts.max_reverts {
                break;
            }
        }
        Ok(())
    }

    /// Quote one size: the route and its profit in loan tokens.
    async fn quote_size(&self, p: &Position, share_bps: u64) -> Option<Quote> {
        let (coll, coll_sym, coll_dec) = p.collateral();
        let (loan, loan_sym, loan_dec) = p.loan();
        let size = p.size(share_bps)?;
        let Some(route) = kyber_get_route(&self.http, &self.kyber, coll, loan, size.received).await else {
            println!("  [报价] {}% 没拿到报价（没有路线，或 KyberSwap 不可用）", share_bps / 100);
            return None;
        };
        let out = route
            .get("amountOut")
            .and_then(Value::as_str)
            .and_then(|s| U256::from_str_radix(s, 10).ok())
            .unwrap_or_default();
        let repaid = u256_to_f64(size.repaid, loan_dec);
        let pnl = u256_to_f64(out, loan_dec) - repaid;
        println!(
            "  [报价] {}%：得到 {:.4} {coll_sym}，卖出 {:.4} {loan_sym}，偿还 {repaid:.4} {loan_sym}，毛利 {pnl:+.4}",
            share_bps / 100,
            u256_to_f64(size.received, coll_dec),
            u256_to_f64(out, loan_dec),
        );
        Some(Quote { size, route, pnl, loss_ratio: -pnl / repaid })
    }

    /// Everything if that pays; otherwise the smallest share, which shows whether size is the
    /// problem at all, and only then the one in between.
    async fn quote(&self, p: &Position) -> Quoted {
        let [all, middle, least] = SIZES_BPS;
        let full = self.quote_size(p, all).await;
        if let Some(q) = full.filter(|q| q.pnl > 0.0) {
            return Quoted::Good(q);
        }
        match self.quote_size(p, least).await {
            Some(small) if small.pnl > 0.0 => {
                let mid = self.quote_size(p, middle).await;
                Quoted::Good(mid.filter(|m| m.pnl > small.pnl).unwrap_or(small))
            }
            Some(small) if small.loss_ratio < WORTHLESS_LOSS => Quoted::Bad,
            // Also when no size got a quote: nobody buys it.
            Some(_) => Quoted::Worthless,
            None if p.size(least).is_some() => Quoted::Worthless,
            None => Quoted::Bad,
        }
    }

    async fn liquidate(&mut self, p: &Position, seen: Head, loan_usd: f64, eth_usd: f64) -> Result<()> {
        let Quote { size, route, .. } = match self.quote(p).await {
            Quoted::Good(q) => q,
            Quoted::Bad => {
                println!("  [跳过] 没有能赚钱的卖出报价");
                return Ok(());
            }
            Quoted::Worthless => {
                println!("  [跳过] 抵押品卖不掉或严重亏损");
                return self.ban(p, seen.number).await;
            }
        };
        if p.hf() >= 1.0 {
            println!("  [仅报价] 还没到清算线");
            return Ok(());
        }
        let (Some(executor), Some(from)) = (self.executor, self.from) else {
            println!("  [跳过] 没有配置 EXECUTOR_CONTRACT_ADDRESS 或钱包，无法模拟");
            return Ok(());
        };
        let (router, swap) = kyber_build_calldata(&self.http, &self.kyber, &route, executor, 50)
            .await
            .ok_or_else(|| anyhow!("KyberSwap 构建交易失败"))?;
        if router != KYBER_ROUTER_V2 {
            return Err(anyhow!("非预期的路由合约 {router:#x}"));
        }

        // Real profit with nothing withheld.
        let head = self.latest(seen).await?;
        let none = Money { min_profit: U256::ZERO, bribe: U256::ZERO, unwrap: false };
        let probe = p.calldata(&size, router, &swap, &none, head.number + TARGET_BLOCKS);
        let ret = match self.rpc.eth_call_raw_at(Some(from), executor, &probe, "latest", None).await {
            Ok(b) => b,
            Err(e) => {
                println!("  [模拟] 不可行（没有上链，不花Gas）: {e:#}");
                return Ok(());
            }
        };
        let profit = ret.get(..32).map(U256::from_be_slice).unwrap_or_default();
        let gas = self.rpc.estimate_gas(Some(from), executor, &probe).await.context("估算 Gas 失败")?;
        // Room for the coinbase payment, which the probe leaves out.
        let gas = gas + 40_000;
        // The base fee can rise by 1/8 per block.
        let mut gas_price = head.base_fee + U256::from(1u64);
        for _ in 0..TARGET_BLOCKS {
            gas_price = gas_price * U256::from(9u64) / U256::from(8u64) + U256::from(1u64);
        }
        let (loan, loan_sym, loan_dec) = p.loan();
        let gas_usd = u256_to_f64(U256::from(gas) * gas_price, 18) * eth_usd;
        println!(
            "  [模拟] 实测毛利 {:.6} {loan_sym} (${:.2}) | gas≈{gas} (≤${gas_usd:.2})",
            u256_to_f64(profit, loan_dec),
            u256_to_f64(profit, loan_dec) * loan_usd
        );
        let Some(sp) = split(
            profit, loan_dec, loan_usd, eth_usd, loan == WETH, gas, gas_price,
            self.opts.min_net_usd, self.opts.bribe_ratio,
        ) else {
            println!("  [跳过] 扣掉 Gas 后不到 ${:.2}", self.opts.min_net_usd);
            return Ok(());
        };

        let money = Money { min_profit: sp.min_profit, bribe: sp.bribe, unwrap: !sp.bribe.is_zero() };
        let deadline = head.number + TARGET_BLOCKS;
        let data = p.calldata(&size, router, &swap, &money, deadline);
        let gas_limit = gas + gas / 5;
        if let Err(e) = self
            .rpc
            .eth_call_raw_at(Some(from), executor, &data, "latest", Some(gas_limit))
            .await
        {
            println!("  [模拟] 最终交易回滚，放弃（没有上链）: {e:#}");
            return Ok(());
        }
        self.stats.verified += 1;
        let tip_wei = sp.tip_per_gas * U256::from(gas);
        println!(
            "  [模拟] ✅ 通过 | 给 builder {:.6} ETH | 预计到手 ${:.2}",
            u256_to_f64(sp.bribe + tip_wei, 18),
            sp.net_usd
        );
        if !self.live {
            println!("  [仅模拟] 不签名不发送");
            return Ok(());
        }
        self.submit(p, executor, from, data, gas_limit, sp.tip_per_gas, head, deadline, loan_usd).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit(
        &mut self,
        p: &Position,
        executor: Address,
        from: Address,
        data: Vec<u8>,
        gas_limit: u64,
        tip: U256,
        head: Head,
        deadline: u64,
        loan_usd: f64,
    ) -> Result<()> {
        let signer: PrivateKeySigner = self.cfg.executor_private_key.parse()?;
        let base = head.base_fee * U256::from(2u64) + U256::from(1u64);
        let (nonce, balance) =
            tokio::try_join!(self.rpc.tx_count_pending(from), self.rpc.balance(from))?;
        // Offer what the wallet can afford rather than pass on the opportunity.
        let affordable = balance / U256::from(gas_limit);
        if affordable <= base {
            println!(
                "  [跳过] 钱包余额 {:.6} ETH 不够付 Gas（最多需要 {:.6} ETH），请充值",
                u256_to_f64(balance, 18),
                u256_to_f64(base * U256::from(gas_limit), 18)
            );
            return Ok(());
        }
        let tip = if tip > affordable - base {
            let less = affordable - base;
            println!(
                "  [注意] 钱包 ETH 不多，给 builder 的小费只能出到原计划的 {:.1}%，更难抢到",
                u256_to_f64(less, 0) / u256_to_f64(tip, 0) * 100.0
            );
            less
        } else {
            tip
        };
        let max_fee = base + tip;
        let to_u128 = |v: U256| u128::try_from(v).map_err(|_| anyhow!("fee overflow"));
        let raw = sign_eip1559_tx(
            &self.cfg.executor_private_key,
            self.cfg.chain_id,
            nonce,
            executor,
            U256::ZERO,
            gas_limit,
            to_u128(max_fee)?,
            to_u128(tip)?,
            Bytes::from(data),
        )?;
        let hash = format!("{:#x}", keccak256(alloy_primitives::hex::decode(&raw)?));
        let first = self.latest(head).await?.number + 1;
        if first > deadline {
            println!("  [跳过] 准备太久，目标区块已过");
            return Ok(());
        }
        println!("  [清算执行] 提交私有 Bundle tx={hash} 目标区块={first}..{deadline} nonce={nonce}");
        self.stats.sent += 1;
        for target in first..=deadline {
            let sent = self
                .bundles
                .send_bundle_to_relays(&self.cfg.relay_urls, std::slice::from_ref(&raw), target, None)
                .await;
            for (url, res) in sent {
                match res {
                    Ok(v) if v.get("error").is_some_and(|e| !e.is_null()) => {
                        println!("    [Relay] ⚠️ {url} 拒绝: {}", v["error"])
                    }
                    Ok(_) => println!("    [Relay] {url} 已接收（区块 {target}）"),
                    Err(e) => println!("    [Relay] {url} 失败: {e:#}"),
                }
            }
        }

        let Some(rc) = self.wait_until(&hash, deadline).await else {
            self.stats.missed += 1;
            println!("  [清算结果] ⏳ 没有被打包（未花费Gas），多半是别人更快或出价更高");
            return Ok(());
        };
        let fee = parse_hex_u256(&rc["gasUsed"]).unwrap_or_default()
            * parse_hex_u256(&rc["effectiveGasPrice"]).unwrap_or_default();
        if parse_hex_u64(&rc["status"]) != Some(1) {
            self.stats.reverted += 1;
            println!("  [清算结果] ❌ 上链但回滚 tx={hash} 损失Gas={:.6} ETH", u256_to_f64(fee, 18));
            return Ok(());
        }
        self.stats.mined += 1;
        println!("  [清算结果] ✅ 成功 tx={hash} Gas和小费共 {:.6} ETH", u256_to_f64(fee, 18));
        let (loan, sym, dec) = p.loan();
        self.sweep(&signer, executor, loan, sym, dec, loan_usd).await
    }

    /// Receipt of `hash`, or `None` once its last target block has passed without it.
    async fn wait_until(&self, hash: &str, deadline: u64) -> Option<Value> {
        let started = Instant::now();
        loop {
            // Read the head first: a receipt missing *after* that block is final.
            let passed = match self.rpc.block_number().await {
                Ok(n) => n > deadline,
                Err(_) => false,
            };
            if let Ok(Some(rc)) = self.rpc.transaction_receipt(hash).await {
                return Some(rc);
            }
            if passed || started.elapsed() > Duration::from_secs(60) {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }

    /// Move the profit from the contract to the wallet, when it is worth the gas.
    async fn sweep(
        &self,
        signer: &PrivateKeySigner,
        executor: Address,
        token: Address,
        symbol: &str,
        dec: u8,
        usd: f64,
    ) -> Result<()> {
        let data = IERC20Meta::balanceOfCall { account: executor }.abi_encode();
        let raw = self.rpc.eth_call_raw(None, token, &data).await?;
        let bal = raw.get(..32).map(U256::from_be_slice).unwrap_or_default();
        let amount = u256_to_f64(bal, dec);
        if amount * usd < 1.0 {
            println!("  [利润] 合约里有 {amount:.6} {symbol}，不到 $1，先不提取");
            return Ok(());
        }
        let data =
            ILiquidationExecutor::withdrawERC20Call { token, to: signer.address(), amount: bal }.abi_encode();
        let h = send_owner_tx(self.rpc, self.cfg, signer, executor, data, 150_000).await?;
        println!("  [利润] {amount:.6} {symbol} 提取到钱包 tx={h}");
        if token == WETH {
            let data = IWETH9::withdrawCall { wad: bal }.abi_encode();
            let h = send_owner_tx(self.rpc, self.cfg, signer, WETH, data, 60_000).await?;
            println!("  [利润] WETH 换成 ETH tx={h}");
        }
        Ok(())
    }

    /// New borrowers from event logs.
    async fn discover(&mut self, head: u64) {
        let last = self.watch.last_scanned_block;
        let oldest = head.saturating_sub(self.opts.lookback);
        if last > 0 && last + 1 < oldest {
            println!("[监控] 停机期间有 {} 个区块的新借款没有记录到", oldest - last - 1);
        }
        let from = (last + 1).max(oldest);
        let work = discover_resilient(&self.log_rpc, from, head, self.cfg.log_chunk_blocks, &mut self.watch);
        if tokio::time::timeout(Duration::from_secs(20), work).await.is_err() {
            eprintln!("[warn] 读取借款日志超时，下次继续");
        }
    }

    /// Risky Morpho positions from Morpho's public API. Logs only show recent borrowers, while
    /// most liquidations hit positions opened long ago.
    async fn load_from_morpho_api(&mut self) {
        self.last_api = Some(Instant::now());
        let url = std::env::var("MORPHO_API_URL").unwrap_or_else(|_| MORPHO_API.into());
        if url.trim().is_empty() {
            return;
        }
        let known: HashSet<String> = self.watch.morpho_positions.iter().cloned().collect();
        let mut added = 0;
        for page in 0..5 {
            let query = format!(
                "{{ marketPositions(first: 1000, skip: {}, orderBy: HealthFactor, orderDirection: Asc, \
                 where: {{ chainId_in: [{}], healthFactor_lte: 1.3 }}) \
                 {{ items {{ market {{ marketId }} user {{ address }} }} }} }}",
                page * 1000,
                self.cfg.chain_id
            );
            let res: Result<Value> = async {
                let r = self.http.post(&url).json(&json!({ "query": query })).send().await?;
                let status = r.status();
                let v: Value = r.json().await.with_context(|| format!("HTTP {status}"))?;
                match v["data"]["marketPositions"]["items"].is_array() {
                    true => Ok(v),
                    false => Err(anyhow!("{}", v.to_string().chars().take(200).collect::<String>())),
                }
            }
            .await;
            let v = match res {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[warn] Morpho API 不可用，只能靠日志发现借款人: {e:#}");
                    break;
                }
            };
            let items = v["data"]["marketPositions"]["items"].as_array().cloned().unwrap_or_default();
            for it in &items {
                let (Some(m), Some(u)) = (it["market"]["marketId"].as_str(), it["user"]["address"].as_str())
                else {
                    continue;
                };
                let key = format!("{}:{}", m.to_ascii_lowercase(), u.to_ascii_lowercase());
                if !known.contains(&key) {
                    push_recent(&mut self.watch.morpho_positions, key, WATCHLIST_CAP);
                    added += 1;
                }
            }
            if items.len() < 1000 {
                break;
            }
        }
        println!("[监控] Morpho API 新增 {added} 个高风险仓位，共 {} 个", self.watch.morpho_positions.len());
    }

    fn save(&self) {
        let r = save_watchlist(&self.cfg.watchlist_path(), &self.watch)
            .and_then(|_| save_token_cache(&self.cfg.token_cache_path(), &self.tokens));
        if let Err(e) = r {
            eprintln!("[warn] 保存监控名单失败: {e:#}");
        }
    }

    async fn summary(&self) {
        let s = &self.stats;
        let wallet = match self.from {
            Some(a) => self.rpc.balance(a).await.map_or("?".into(), |b| format!("{:.6}", u256_to_f64(b, 18))),
            None => "-".into(),
        };
        println!(
            "[统计] RPC请求={} 区块={} 失败={} 发现={} 验证通过={} 已提交={} 成功={} 回滚={} 未打包={} | 钱包={wallet} ETH",
            self.rpc.requests_sent(), s.blocks, s.failed_blocks, s.found, s.verified, s.sent, s.mined, s.reverted, s.missed
        );
    }

    async fn preflight(&self) -> Result<Vec<String>> {
        let mut bad = Vec::new();
        let chain = self.rpc.call("eth_chainId", json!([])).await?;
        if parse_hex_u64(&chain) != Some(self.cfg.chain_id) {
            bad.push(format!("RPC 的链 ID 是 {chain}，和 CHAIN_ID={} 不一致", self.cfg.chain_id));
        }
        bad.extend(wallet_problems(self.cfg, self.from));
        let Some(executor) = self.executor else {
            bad.push("没有配置 EXECUTOR_CONTRACT_ADDRESS（LiquidationExecutor 的地址）".into());
            return Ok(bad);
        };
        let account = self.from.unwrap_or_default();
        let calls = [
            ILiquidationExecutor::ownerCall {}.abi_encode(),
            ILiquidationExecutor::pausedCall {}.abi_encode(),
            ILiquidationExecutor::wethCall {}.abi_encode(),
            ILiquidationExecutor::morphoCall {}.abi_encode(),
            ILiquidationExecutor::aavePoolCall {}.abi_encode(),
            ILiquidationExecutor::executorsCall { account }.abi_encode(),
            ILiquidationExecutor::approvedRoutersCall { router: KYBER_ROUTER_V2 }.abi_encode(),
        ]
        .map(|d| (executor, d));
        let w: Vec<Option<U256>> = self
            .rpc
            .multicall3(&calls)
            .await?
            .iter()
            .map(|b| b.as_ref().and_then(|b| b.get(..32)).map(U256::from_be_slice))
            .collect();
        let as_word = |a: Address| U256::from_be_slice(a.into_word().as_slice());
        let [Some(owner), Some(paused), Some(weth), Some(morpho), Some(aave), Some(allowed), Some(router)] = w[..]
        else {
            bad.push(format!("{executor:#x} 不是 LiquidationExecutor 合约"));
            return Ok(bad);
        };
        if !paused.is_zero() {
            bad.push("执行合约处于暂停状态".into());
        }
        if weth != as_word(WETH) || morpho != as_word(MORPHO_BLUE) || aave != as_word(AAVE_V3_POOL) {
            bad.push("执行合约里的 WETH / Morpho / Aave 地址不对".into());
        }
        if router.is_zero() {
            bad.push("执行合约没有批准 KyberSwap 路由，请用 owner 调用 setRouterApproved".into());
        }
        if let Some(from) = self.from {
            if owner != as_word(from) {
                if allowed.is_zero() {
                    bad.push(format!("钱包 {from:#x} 不在执行合约的白名单里"));
                } else {
                    println!("[注意] 钱包不是合约 owner，利润无法自动提取，会留在合约里");
                }
            }
            let bal = self.rpc.balance(from).await?;
            println!("钱包 {from:#x} 余额 {:.6} ETH | 执行合约 {executor:#x}", u256_to_f64(bal, 18));
            if bal.is_zero() {
                bad.push("钱包没有 ETH，付不了 Gas".into());
            }
        }
        Ok(bad)
    }

    fn stop_if_reverting(&self) -> bool {
        self.stats.reverted >= self.opts.max_reverts
    }
}

pub async fn run(rpc: &RpcClient, cfg: &Config, opts: &Options) -> Result<()> {
    let parse = |s: &str| Address::from_str(s.trim()).ok();
    let from = parse(&cfg.executor_address).or_else(|| {
        cfg.executor_private_key.parse::<PrivateKeySigner>().ok().map(|s| s.address())
    });
    let live = !cfg.dry_run && !cfg.liq_dry_run;
    let mut bot = Bot {
        rpc,
        log_rpc: RpcClient::new(cfg.log_rpc_url.clone())?,
        cfg,
        opts,
        live,
        http: Client::builder().user_agent("mev-bot-rs-liq/0.3").timeout(Duration::from_secs(8)).build()?,
        kyber: std::env::var("KYBER_API_URL").unwrap_or_else(|_| KYBER_API.into()),
        bundles: FlashbotsBundleClient::new(cfg)?,
        executor: parse(&cfg.executor_contract_address),
        from,
        watch: load_watchlist(&cfg.watchlist_path()),
        tokens: load_token_cache(&cfg.token_cache_path()),
        health: HashMap::new(),
        cooldown: HashMap::new(),
        prices: HashMap::new(),
        banned: HashMap::new(),
        ignored: 0,
        heads: None,
        last_api: None,
        stats: Stats::default(),
    };
    println!(
        "清算套利启动 | 模式={} | 最低净利 ${:.2} | 给 builder 的比例 {:.0}%",
        if live { "LIVE(实盘)" } else { "仅模拟" },
        opts.min_net_usd,
        opts.bribe_ratio.clamp(0.0, 0.95) * 100.0
    );
    if cfg.dry_run != cfg.liq_dry_run {
        println!(
            "[注意] DRY_RUN={} LIQ_DRY_RUN={}：两个都是 false 才会真正发交易",
            cfg.dry_run, cfg.liq_dry_run
        );
    }
    let problems = bot.preflight().await?;
    for p in &problems {
        println!("[配置问题] {p}");
    }
    let mut _lock = None;
    if live {
        if !problems.is_empty() {
            println!("实盘模式下必须先解决以上问题，程序退出。");
            std::process::exit(EXIT_NEEDS_ATTENTION);
        }
        match single_instance(cfg, bot.from) {
            Ok(l) => _lock = Some(l),
            Err(e) => {
                println!("{e:#}，程序退出。");
                std::process::exit(EXIT_NEEDS_ATTENTION);
            }
        }
    }

    let (number, base_fee) = rpc.latest_block_and_base_fee().await?;
    bot.load_from_morpho_api().await;
    bot.discover(number).await;
    bot.save();
    if opts.once {
        let r = bot.on_block(Head { number, base_fee }).await;
        bot.save();
        return r;
    }

    let (tx, mut rx) = watch::channel(Head::default());
    bot.heads = Some(rx.clone());
    let follower = tokio::spawn(follow_heads(rpc.clone(), cfg.rpc_wss_url.clone(), tx));
    loop {
        tokio::select! {
            changed = rx.changed() => {
                changed.context("head follower stopped")?;
                let head = *rx.borrow_and_update();
                bot.stats.blocks += 1;
                // Waiting for a bundle can take several blocks; a stop request must not have to.
                let done = tokio::select! {
                    r = bot.on_block(head) => r,
                    _ = tokio::signal::ctrl_c() => {
                        println!("\n正在停止。如果刚提交过 Bundle，它仍可能在目标区块内成交。");
                        bot.summary().await;
                        bot.save();
                        follower.abort();
                        return Ok(());
                    }
                };
                if let Err(e) = done {
                    bot.stats.failed_blocks += 1;
                    eprintln!("[warn] block={} {e:#}", head.number);
                }
                if bot.stop_if_reverting() {
                    bot.summary().await;
                    println!("[保护] 累计 {} 笔交易上链后回滚，已停止，请先查明原因。", bot.stats.reverted);
                    std::process::exit(EXIT_NEEDS_ATTENTION);
                }
                // Housekeeping comes after the time-critical part.
                if head.number >= bot.watch.last_scanned_block + DISCOVERY_BLOCKS {
                    bot.discover(head.number).await;
                    bot.save();
                }
                if bot.last_api.is_none_or(|t| t.elapsed() > API_REFRESH) {
                    bot.load_from_morpho_api().await;
                }
                if bot.stats.blocks % SUMMARY_BLOCKS == 0 {
                    bot.summary().await;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("\nStopped by user.");
                bot.summary().await;
                bot.save();
                follower.abort();
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gwei(v: u64) -> U256 {
        U256::from(v) * U256::from(1_000_000_000u64)
    }

    #[test]
    fn split_charges_the_wallet_only_what_the_contract_guarantees() {
        // 100 USDC profit, 1M gas at 1 gwei = 0.001 ETH = $2, keep $1, half of the $97 surplus.
        let s = split(U256::from(100_000_000u64), 6, 1.0, 2000.0, false, 1_000_000, gwei(1), 1.0, 0.5).unwrap();
        assert!(s.bribe.is_zero());
        let tip_usd = u256_to_f64(s.tip_per_gas * U256::from(1_000_000u64), 18) * 2000.0;
        assert!((tip_usd - 48.5).abs() < 0.01);
        // The contract insists on gas + tip + minimum before anything is paid.
        assert!((u256_to_f64(s.min_profit, 6) - 51.5).abs() < 0.01);
        assert!((s.net_usd - 49.5).abs() < 0.01);
    }

    #[test]
    fn split_pays_from_weth_profit_and_rejects_unknown_prices() {
        let tenth = U256::from(WAD / 10);
        let s = split(tenth, 18, 2000.0, 2000.0, true, 1_000_000, gwei(1), 1.0, 0.9).unwrap();
        assert!(s.tip_per_gas.is_zero() && s.bribe < s.min_profit && s.min_profit < tenth);
        assert!(split(tenth, 18, 2000.0, 0.0, true, 1_000_000, gwei(1), 1.0, 0.5).is_none());
        assert!(split(tenth, 18, 0.0, 2000.0, false, 1_000_000, gwei(1), 1.0, 0.5).is_none());
        assert!(split(U256::from(1u64), 18, 2000.0, 2000.0, true, 1_000_000, gwei(1), 1.0, 0.5).is_none());
    }
}
