//! Multi-hop WETH cycle arbitrage across UniV2, SushiSwap and every UniV3 fee tier.
//!
//! Modelled on the on-chain searcher 0x5738C66F... (see analysis_0x5738.md): a zero-fee
//! Morpho flash loan of WETH, several atomic swaps, profit settled in WETH and a direct
//! `block.coinbase` payment to the builder. Runs on the deployed `AtomicArbExecutor`.
//!
//! Per block:
//!   1. read every pool's state with Multicall3, pinned to that block;
//!   2. rank all cycles locally. A constant-product swap is `a*x / (1 + c*x)`, and so is any
//!      chain of them, so the best input has a closed form. A V3 pool is treated as constant
//!      product at its current liquidity, which is only a first filter;
//!   3. re-price those cycles locally by walking each V3 pool's real tick liquidity;
//!   4. re-quote the best few exactly (QuoterV2 for V3, integer maths for V2);
//!   5. simulate the real transaction, price gas and bribe, simulate again, then submit.

use crate::abi::{
    ArbPlan, CallStep, ExactInputSingleParams, IAtomicArbExecutor, IERC20Meta, IQuoterV2,
    ISwapRouter02, ITickLens, IUniswapV2Factory, IUniswapV2Pair, IUniswapV3Factory, IUniswapV3Pool,
    QuoteParams, WETH,
};
use crate::bundle::{sign_eip1559_tx, FlashbotsBundleClient};
use crate::config::Config;
use crate::math::{u256_to_f64, univ2_get_amount_out};
use crate::rpc::{parse_hex_u256, parse_hex_u64, RpcClient};
use alloy_primitives::{address, aliases::U24, keccak256, Address, Bytes, U160, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub const MAX_HOPS: usize = 4;
const V3_FEES: [u32; 4] = [100, 500, 3000, 10_000];
/// Fractions of the locally computed best input that get an exact quote.
const SIZE_BPS: [u64; 4] = [10_300, 10_000, 9_000, 6_000];
/// Cycles that go from the closed-form filter to the tick-accurate local pricing.
const REFINE_LIMIT: usize = 4_000;
/// Tick liquidity changes only when someone adds or removes a position, so each pool is
/// re-read once per this many blocks, or as soon as its price leaves the loaded range.
const TICK_REFRESH_BLOCKS: u64 = 40;
/// A scan that takes longer than this has missed its block anyway; give up on it.
const BLOCK_TIMEOUT: Duration = Duration::from_secs(20);
const SUMMARY_BLOCKS: u64 = 300;
/// Exit status for problems a restart cannot fix (bad config, repeated reverts). The systemd
/// unit is told not to restart on it.
const EXIT_NEEDS_ATTENTION: i32 = 78;
/// Rough gas used only for ranking; the real figure comes from eth_estimateGas.
const GAS_BASE: u64 = 180_000;
const GAS_V2: u64 = 75_000;
const GAS_V3: u64 = 115_000;

/// Mainnet tokens with transfer semantics that are safe for plain swaps (no fee-on-transfer,
/// no rebasing). WETH is always token 0.
const TOKENS: &[(&str, Address)] = &[
    ("USDC", address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48")),
    ("USDT", address!("dAC17F958D2ee523a2206206994597C13D831ec7")),
    ("DAI", address!("6B175474E89094C44Da98b954EedeAC495271d0F")),
    ("WBTC", address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599")),
    ("cbBTC", address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf")),
    ("LINK", address!("514910771AF9Ca656af840dff83E8264EcF986CA")),
    ("BNT", address!("1F573D6Fb3F13d689FF844B4cE37794d79a7FF1C")),
    ("UNI", address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984")),
    ("AAVE", address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9")),
    ("wstETH", address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0")),
    ("rETH", address!("ae78736Cd615f374D3085123A210448E74Fc6393")),
    ("USDe", address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3")),
    ("CRV", address!("D533a949740bb3306d119CC777fa900bA034cd52")),
    ("LDO", address!("5A98FcBEA516Cf06857215779Fd812CA3beF1B32")),
    ("ENS", address!("C18360217D8F7Ab5e7c516566761Ea12Ce7F9D72")),
    ("MKR", address!("9f8F72aA9304c8B593d555F12eF6589cC3A579A2")),
    ("SNX", address!("C011a73ee8576Fb46F5E1c5751cA3B9Fe0af2a6F")),
    ("COMP", address!("c00e94Cb662C3520282E6f5717214004A7f26888")),
    ("PEPE", address!("6982508145454Ce325dDbE47a25d4ec3d2311933")),
    ("SHIB", address!("95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE")),
];

pub struct Options {
    pub max_hops: usize,
    pub min_keep_wei: U256,
    pub bribe_ratio: f64,
    pub max_loan: U256,
    pub top_k: usize,
    pub sim_from: Option<Address>,
    pub tokens_file: Option<String>,
    pub max_reverts: u32,
    pub once: bool,
}

/// Contract addresses; override through the environment to run on another chain or a local node.
#[derive(Clone, Copy)]
struct Venues {
    v2_factory: Address,
    sushi_factory: Address,
    v3_factory: Address,
    quoter: Address,
    tick_lens: Address,
    router: Address,
}

impl Venues {
    fn load() -> Result<Self> {
        fn get(key: &str, default: Address) -> Result<Address> {
            match std::env::var(key) {
                Ok(s) if !s.trim().is_empty() => {
                    Address::from_str(s.trim()).with_context(|| format!("invalid {key}"))
                }
                _ => Ok(default),
            }
        }
        Ok(Self {
            v2_factory: get("UNIV2_FACTORY", address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"))?,
            sushi_factory: get("SUSHI_FACTORY", address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac"))?,
            v3_factory: get("UNIV3_FACTORY", address!("1F98431c8aD98523631AE4a59f267346ea31F984"))?,
            quoter: get("UNIV3_QUOTER_V2", address!("61fFE014bA17989E743c5F6cB21bF9697530B21e"))?,
            tick_lens: get("UNIV3_TICK_LENS", address!("bfd8137f7d1516D3ea5cA83523914859ec47F573"))?,
            router: get("UNIV3_SWAP_ROUTER02", address!("68b3465833fb72A70ecDF485E0e4C7bD8665Fc45"))?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    V2,
    Sushi,
    V3(u32),
}

impl Kind {
    fn label(self) -> String {
        match self {
            Kind::V2 => "v2".into(),
            Kind::Sushi => "sushi".into(),
            Kind::V3(fee) => format!("v3-{fee}"),
        }
    }
    fn is_v3(self) -> bool {
        matches!(self, Kind::V3(_))
    }
    fn tick_spacing(self) -> i32 {
        match self {
            Kind::V3(100) => 1,
            Kind::V3(500) => 10,
            Kind::V3(3000) => 60,
            _ => 200,
        }
    }
    /// Share of the input left after the pool fee.
    fn gamma(self) -> f64 {
        match self {
            Kind::V3(fee) => 1.0 - fee as f64 / 1e6,
            _ => 0.997,
        }
    }
}

#[derive(Clone, Debug)]
struct Pool {
    kind: Kind,
    addr: Address,
    /// Token indices ordered by address, as the pool orders them on-chain.
    t0: usize,
    t1: usize,
}

/// V2: (reserve0, reserve1). V3: (sqrtPriceX96, liquidity).
type State = (U256, U256);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Leg {
    pool: usize,
    zero_for_one: bool,
}

#[derive(Clone, Debug)]
struct Candidate {
    legs: Vec<Leg>,
    est_input: f64,
    /// Estimated gross profit minus ranking gas, in wei.
    est_net: f64,
}

#[derive(Clone, Debug)]
struct Quote {
    legs: Vec<Leg>,
    /// amounts[0] is the loan, amounts[i + 1] the output of leg i.
    amounts: Vec<U256>,
}

impl Quote {
    fn gross(&self) -> U256 {
        self.amounts[self.amounts.len() - 1].saturating_sub(self.amounts[0])
    }
}

/// `out(x) = a*x / (1 + c*x)`: one swap, or any chain of swaps.
#[derive(Clone, Copy, Debug)]
struct Curve {
    a: f64,
    c: f64,
}

impl Curve {
    const IDENTITY: Curve = Curve { a: 1.0, c: 0.0 };

    fn swap(r_in: f64, r_out: f64, gamma: f64) -> Curve {
        Curve { a: gamma * r_out / r_in, c: gamma / r_in }
    }
    fn then(self, next: Curve) -> Curve {
        Curve { a: self.a * next.a, c: self.c + next.c * self.a }
    }
    #[cfg(test)]
    fn out(self, x: f64) -> f64 {
        self.a * x / (1.0 + self.c * x)
    }
    /// Input that maximises `out(x) - x`, capped at `cap`, and the profit there.
    fn best(self, cap: f64) -> Option<(f64, f64)> {
        if !(self.a > 1.0) || !(self.c > 0.0) {
            return None;
        }
        let x = ((self.a.sqrt() - 1.0) / self.c).min(cap);
        let profit = self.a * x / (1.0 + self.c * x) - x;
        (x.is_finite() && profit > 0.0).then_some((x, profit))
    }
}

fn leg_curve(pool: &Pool, state: &State, zero_for_one: bool) -> Option<Curve> {
    let (r0, r1) = if pool.kind.is_v3() {
        // Virtual reserves inside the current tick range.
        let sqrt_p = u256_to_f64(state.0, 0) / 2f64.powi(96);
        let liquidity = u256_to_f64(state.1, 0);
        (liquidity / sqrt_p, liquidity * sqrt_p)
    } else {
        (u256_to_f64(state.0, 0), u256_to_f64(state.1, 0))
    };
    let (r_in, r_out) = if zero_for_one { (r0, r1) } else { (r1, r0) };
    (r_in.is_finite() && r_out.is_finite() && r_in > 0.0 && r_out > 0.0)
        .then(|| Curve::swap(r_in, r_out, pool.kind.gamma()))
}

/// Initialised ticks of a V3 pool as (sqrt price, net liquidity), ascending, together with
/// the sqrt price range they were read for.
#[derive(Clone, Debug, Default)]
struct Ticks {
    ticks: Vec<(f64, f64)>,
    lo: f64,
    hi: f64,
    loaded_at: u64,
}

fn sqrt_at_tick(tick: i32) -> f64 {
    1.0001f64.powf(tick as f64 / 2.0)
}

fn sqrt_price(state: &State) -> f64 {
    u256_to_f64(state.0, 0) / 2f64.powi(96)
}

/// Output of a V3 swap, crossing ticks. Input that would push the price past the loaded range
/// earns nothing, so a pool is never credited with liquidity that has not been seen.
fn v3_out(state: &State, t: &Ticks, gamma: f64, amount_in: f64, zero_for_one: bool) -> f64 {
    if t.hi <= 0.0 {
        return 0.0; // liquidity not loaded
    }
    let mut s = sqrt_price(state);
    let mut liq = u256_to_f64(state.1, 0);
    let mut left = amount_in * gamma;
    let mut out = 0.0;
    // First tick still ahead of the price in the direction of travel.
    let split = t.ticks.partition_point(|&(p, _)| p <= s);
    let mut i = if zero_for_one { split as isize - 1 } else { split as isize };
    loop {
        let tick = (i >= 0).then(|| t.ticks.get(i as usize)).flatten().copied();
        let end = match tick {
            Some((p, _)) => p,
            None if zero_for_one => t.lo,
            None => t.hi,
        };
        if zero_for_one {
            let need = (liq * (1.0 / end - 1.0 / s)).max(0.0);
            if left <= need {
                let next = liq / (liq / s + left);
                return out + liq * (s - next);
            }
            out += (liq * (s - end)).max(0.0);
            left -= need;
        } else {
            let need = (liq * (end - s)).max(0.0);
            if left <= need {
                let next = s + left / liq;
                return out + liq * (1.0 / s - 1.0 / next);
            }
            out += (liq * (1.0 / s - 1.0 / end)).max(0.0);
            left -= need;
        }
        let Some((p, net)) = tick else { return out };
        s = p;
        liq = (if zero_for_one { liq - net } else { liq + net }).max(0.0);
        i += if zero_for_one { -1 } else { 1 };
    }
}

struct Graph {
    symbols: Vec<String>,
    tokens: Vec<Address>,
    pools: Vec<Pool>,
    /// adj[token] = outgoing (leg, destination token)
    adj: Vec<Vec<(Leg, usize)>>,
}

impl Graph {
    fn new(symbols: Vec<String>, tokens: Vec<Address>, pools: Vec<Pool>) -> Self {
        let mut adj = vec![Vec::new(); tokens.len()];
        for (i, p) in pools.iter().enumerate() {
            adj[p.t0].push((Leg { pool: i, zero_for_one: true }, p.t1));
            adj[p.t1].push((Leg { pool: i, zero_for_one: false }, p.t0));
        }
        Self { symbols, tokens, pools, adj }
    }

    fn token_out(&self, leg: Leg) -> usize {
        let p = &self.pools[leg.pool];
        if leg.zero_for_one { p.t1 } else { p.t0 }
    }

    fn token_in(&self, leg: Leg) -> usize {
        let p = &self.pools[leg.pool];
        if leg.zero_for_one { p.t0 } else { p.t1 }
    }

    fn describe(&self, legs: &[Leg]) -> String {
        let mut s = self.symbols[0].clone();
        for l in legs {
            s += &format!(
                " -[{}]-> {}",
                self.pools[l.pool].kind.label(),
                self.symbols[self.token_out(*l)]
            );
        }
        s
    }

    fn rank_gas(&self, legs: &[Leg]) -> u64 {
        GAS_BASE
            + legs
                .iter()
                .map(|l| if self.pools[l.pool].kind.is_v3() { GAS_V3 } else { GAS_V2 })
                .sum::<u64>()
    }

    /// Output of a whole cycle for `x` WETH in, using real tick liquidity.
    fn cycle_out(&self, legs: &[Leg], states: &[Option<State>], ticks: &[Ticks], x: f64) -> f64 {
        legs.iter().fold(x, |x, l| {
            let pool = &self.pools[l.pool];
            let Some(st) = &states[l.pool] else { return 0.0 };
            if pool.kind.is_v3() {
                return v3_out(st, &ticks[l.pool], pool.kind.gamma(), x, l.zero_for_one);
            }
            let (r0, r1) = (u256_to_f64(st.0, 0), u256_to_f64(st.1, 0));
            let (i, o) = if l.zero_for_one { (r0, r1) } else { (r1, r0) };
            let x = x * pool.kind.gamma();
            x * o / (i + x)
        })
    }

    /// Replaces the closed-form estimate with the best input found on real tick liquidity.
    /// Profit is concave in the input, so a ternary search (on a log scale) finds the peak.
    fn refine(&self, c: &mut Candidate, states: &[Option<State>], ticks: &[Ticks], cap: f64, gas_price: f64) {
        let profit = |lx: f64| {
            let x = lx.exp();
            self.cycle_out(&c.legs, states, ticks, x) - x
        };
        let mut hi = (c.est_input * 8.0).min(cap).max(2.0).ln();
        let mut lo = (hi - 16.0).max(0.0);
        for _ in 0..50 {
            let (a, b) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
            if profit(a) < profit(b) {
                lo = a;
            } else {
                hi = b;
            }
        }
        let best = (lo + hi) / 2.0;
        c.est_net = profit(best) - self.rank_gas(&c.legs) as f64 * gas_price;
        c.est_input = best.exp();
    }

    /// WETH cycles worth pricing properly, best closed-form estimate first. Liquidity can grow
    /// past the current tick, so the estimate only has to reach a third of gas plus `keep`.
    fn rank(
        &self,
        states: &[Option<State>],
        max_hops: usize,
        cap: f64,
        gas_price: f64,
        keep: f64,
    ) -> Vec<Candidate> {
        let curves: Vec<[Option<Curve>; 2]> = self
            .pools
            .iter()
            .zip(states)
            .map(|(p, s)| match s {
                Some(s) => [leg_curve(p, s, false), leg_curve(p, s, true)],
                None => [None, None],
            })
            .collect();
        let mut out = Vec::new();
        let mut path = Vec::with_capacity(max_hops);
        let mut visited = vec![false; self.tokens.len()];
        self.dfs(0, Curve::IDENTITY, &curves, max_hops, &mut path, &mut visited, &mut |legs, curve| {
            if let Some((x, gross)) = curve.best(cap) {
                let net = gross - self.rank_gas(legs) as f64 * gas_price;
                if 3.0 * gross > gross - net + keep {
                    out.push(Candidate { legs: legs.to_vec(), est_input: x, est_net: net });
                }
            }
        });
        out.sort_by(|a, b| b.est_net.total_cmp(&a.est_net));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        &self,
        at: usize,
        curve: Curve,
        curves: &[[Option<Curve>; 2]],
        max_hops: usize,
        path: &mut Vec<Leg>,
        visited: &mut [bool],
        found: &mut impl FnMut(&[Leg], Curve),
    ) {
        for &(leg, to) in &self.adj[at] {
            let closes = to == 0;
            if (!closes && (visited[to] || path.len() + 1 >= max_hops))
                || path.iter().any(|l| l.pool == leg.pool)
            {
                continue;
            }
            let Some(c) = curves[leg.pool][leg.zero_for_one as usize] else { continue };
            let next = curve.then(c);
            path.push(leg);
            if closes {
                found(path, next);
            } else {
                visited[to] = true;
                self.dfs(to, next, curves, max_hops, path, visited, found);
                visited[to] = false;
            }
            path.pop();
        }
    }
}

fn load_tokens(file: Option<&str>) -> Result<(Vec<String>, Vec<Address>)> {
    let mut symbols = vec!["WETH".to_string()];
    let mut tokens = vec![WETH];
    let mut push = |sym: String, addr: Address| {
        if !tokens.contains(&addr) {
            symbols.push(sym);
            tokens.push(addr);
        }
    };
    match file {
        None => TOKENS.iter().for_each(|(s, a)| push(s.to_string(), *a)),
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
            let items: Vec<Value> = serde_json::from_str(&text).with_context(|| format!("parse {path}"))?;
            for it in items {
                let addr = it.get("address").and_then(Value::as_str).unwrap_or_default();
                let sym = it.get("symbol").and_then(Value::as_str).unwrap_or("?");
                push(sym.to_string(), Address::from_str(addr).with_context(|| format!("token {sym}"))?);
            }
        }
    }
    Ok((symbols, tokens))
}

async fn discover(rpc: &RpcClient, v: &Venues, tokens_file: Option<&str>) -> Result<Graph> {
    let (symbols, tokens) = load_tokens(tokens_file)?;
    let mut calls = Vec::new();
    let mut meta = Vec::new();
    for i in 0..tokens.len() {
        for j in i + 1..tokens.len() {
            let (a, b) = (tokens[i], tokens[j]);
            let (t0, t1) = if a < b { (i, j) } else { (j, i) };
            let pair = IUniswapV2Factory::getPairCall { a, b }.abi_encode();
            for (kind, factory) in [(Kind::V2, v.v2_factory), (Kind::Sushi, v.sushi_factory)] {
                calls.push((factory, pair.clone()));
                meta.push((kind, t0, t1));
            }
            for fee in V3_FEES {
                calls.push((
                    v.v3_factory,
                    IUniswapV3Factory::getPoolCall { a, b, fee: U24::from(fee) }.abi_encode(),
                ));
                meta.push((Kind::V3(fee), t0, t1));
            }
        }
    }
    let res = rpc
        .multicall3(&calls)
        .await
        .context("查找池子失败，请检查 RPC_HTTP_URL 指向的节点")?;
    let failed = res.iter().filter(|r| r.is_none()).count();
    if failed > 0 {
        eprintln!("[warn] {failed}/{} 个池子查询失败，这些池子不会参与扫描", calls.len());
    }
    let pools: Vec<Pool> = meta
        .into_iter()
        .zip(res)
        .filter_map(|((kind, t0, t1), r)| {
            let addr = Address::from_slice(r?.get(12..32)?);
            (addr != Address::ZERO).then_some(Pool { kind, addr, t0, t1 })
        })
        .collect();
    if pools.is_empty() {
        return Err(anyhow!("一个池子都没找到，请确认 RPC_HTTP_URL 是以太坊主网节点"));
    }
    Ok(Graph::new(symbols, tokens, pools))
}

/// Pool states at one block. The HTTP node can trail the WSS node that announced the block,
/// so an unknown block is retried briefly instead of silently reading an older state.
async fn load_states(rpc: &RpcClient, g: &Graph, tag: &str) -> Result<Vec<Option<State>>> {
    let mut calls = Vec::new();
    for p in &g.pools {
        if p.kind.is_v3() {
            calls.push((p.addr, keccak256("slot0()")[..4].to_vec()));
            calls.push((p.addr, IUniswapV3Pool::liquidityCall {}.abi_encode()));
        } else {
            calls.push((p.addr, IUniswapV2Pair::getReservesCall {}.abi_encode()));
        }
    }
    let mut attempt = 0;
    let res = loop {
        match rpc.multicall3_at(&calls, tag, 300).await {
            Ok(r) => break r,
            Err(e) if attempt >= 5 => return Err(e),
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        }
    };
    let word = |b: &Option<Vec<u8>>, i: usize| -> Option<U256> {
        Some(U256::from_be_slice(b.as_ref()?.get(i * 32..(i + 1) * 32)?))
    };
    let mut it = res.iter();
    Ok(g.pools
        .iter()
        .map(|p| {
            let first = it.next()?;
            let (a, b) = if p.kind.is_v3() {
                let second = it.next()?;
                (word(first, 0)?, word(second, 0)?)
            } else {
                (word(first, 0)?, word(first, 1)?)
            };
            (!a.is_zero() && !b.is_zero()).then_some((a, b))
        })
        .collect())
}

fn word_of(tick: i32, spacing: i32) -> i32 {
    tick.div_euclid(spacing) >> 8
}

/// Reads tick liquidity for pools that have none yet, whose price left the loaded range, or
/// whose turn it is. Each pool gets the bitmap word around the price and one on either side.
async fn refresh_ticks(
    rpc: &RpcClient,
    v: &Venues,
    g: &Graph,
    states: &[Option<State>],
    ticks: &mut [Ticks],
    block: u64,
    tag: &str,
) -> Result<()> {
    let mut calls = Vec::new();
    let mut plan = Vec::new();
    for (i, p) in g.pools.iter().enumerate() {
        let (Kind::V3(_), Some(st)) = (p.kind, &states[i]) else { continue };
        let s = sqrt_price(st);
        let t = &ticks[i];
        let inside = s > t.lo * 1.0005 && s < t.hi * 0.9995;
        // Spread the periodic refresh evenly over the blocks.
        let due = block >= t.loaded_at + TICK_REFRESH_BLOCKS
            || (block + i as u64) % TICK_REFRESH_BLOCKS == 0;
        if t.hi > 0.0 && inside && !due {
            continue;
        }
        let spacing = p.kind.tick_spacing();
        let word = word_of((2.0 * s.ln() / 1.0001f64.ln()).floor() as i32, spacing);
        for w in word - 1..=word + 1 {
            calls.push((
                v.tick_lens,
                ITickLens::getPopulatedTicksInWordCall { pool: p.addr, tickBitmapIndex: w as i16 }
                    .abi_encode(),
            ));
        }
        plan.push((i, word, spacing));
    }
    if calls.is_empty() {
        return Ok(());
    }
    let res = rpc.multicall3_at(&calls, tag, 60).await?;
    let mut failed = 0;
    for ((i, word, spacing), r) in plan.into_iter().zip(res.chunks(3)) {
        let words: Option<Vec<_>> = r
            .iter()
            .map(|b| ITickLens::getPopulatedTicksInWordCall::abi_decode_returns(b.as_ref()?).ok())
            .collect();
        let Some(words) = words else {
            // Unknown liquidity counts as none: the pool sits out until the next refresh.
            failed += 1;
            ticks[i] = Ticks::default();
            continue;
        };
        let mut list: Vec<(f64, f64)> = words
            .into_iter()
            .flatten()
            .map(|t| (sqrt_at_tick(t.tick.as_i32()), t.liquidityNet as f64))
            .collect();
        list.sort_by(|a, b| a.0.total_cmp(&b.0));
        ticks[i] = Ticks {
            ticks: list,
            lo: sqrt_at_tick(((word - 1) * 256 * spacing).max(-887_272)),
            hi: sqrt_at_tick(((word + 2) * 256 * spacing).min(887_272)),
            loaded_at: block,
        };
    }
    if failed > 0 {
        eprintln!("[warn] {failed} 个 V3 池子的流动性读取失败，本轮不参与");
    }
    Ok(())
}

/// Exact output of every candidate at every size, leg by leg. V3 legs of all rows share one
/// multicall, so this takes at most one round trip per hop.
async fn exact_quotes(
    rpc: &RpcClient,
    v: &Venues,
    g: &Graph,
    states: &[Option<State>],
    cands: &[Candidate],
    cap: U256,
    tag: &str,
) -> Result<Vec<Quote>> {
    let mut rows: Vec<Option<Quote>> = Vec::new();
    for c in cands {
        let base = f64_to_u256(c.est_input);
        let mut seen = HashSet::new();
        for bps in SIZE_BPS {
            let x = (base * U256::from(bps) / U256::from(10_000u64)).min(cap);
            if !x.is_zero() && seen.insert(x) {
                rows.push(Some(Quote { legs: c.legs.clone(), amounts: vec![x] }));
            }
        }
    }
    for hop in 0..MAX_HOPS {
        let mut calls = Vec::new();
        let mut idx = Vec::new();
        for (i, slot) in rows.iter_mut().enumerate() {
            let Some(q) = slot else { continue };
            let Some(&leg) = q.legs.get(hop) else { continue };
            let amount_in = q.amounts[hop];
            let pool = &g.pools[leg.pool];
            if let Kind::V3(fee) = pool.kind {
                calls.push((
                    v.quoter,
                    IQuoterV2::quoteExactInputSingleCall {
                        params: QuoteParams {
                            tokenIn: g.tokens[g.token_in(leg)],
                            tokenOut: g.tokens[g.token_out(leg)],
                            amountIn: amount_in,
                            fee: U24::from(fee),
                            sqrtPriceLimitX96: U160::ZERO,
                        },
                    }
                    .abi_encode(),
                ));
                idx.push(i);
            } else {
                let out = states[leg.pool].map(|(r0, r1)| {
                    let (r_in, r_out) = if leg.zero_for_one { (r0, r1) } else { (r1, r0) };
                    univ2_get_amount_out(amount_in, r_in, r_out, 30)
                });
                match out {
                    Some(o) if !o.is_zero() => q.amounts.push(o),
                    _ => *slot = None,
                }
            }
        }
        if calls.is_empty() {
            continue;
        }
        for (i, r) in idx.into_iter().zip(rpc.multicall3_at(&calls, tag, 24).await?) {
            let out = r
                .and_then(|b| b.get(..32).map(U256::from_be_slice))
                .filter(|o| !o.is_zero());
            match (out, rows[i].as_mut()) {
                (Some(o), Some(q)) => q.amounts.push(o),
                _ => rows[i] = None,
            }
        }
    }
    Ok(rows.into_iter().flatten().collect())
}

/// Tokens are pushed straight to whoever needs them next, so no approvals are used:
/// a V2 pair is paid before `swap`, and SwapRouter02 spends its own balance (`amountIn = 0`).
fn build_steps(v: &Venues, g: &Graph, executor: Address, q: &Quote) -> Vec<CallStep> {
    let payee = |leg: Leg| {
        let p = &g.pools[leg.pool];
        if p.kind.is_v3() { v.router } else { p.addr }
    };
    let step = |target, data: Vec<u8>| CallStep { target, value: U256::ZERO, data: Bytes::from(data) };
    let mut steps = vec![step(
        g.tokens[0],
        IERC20Meta::transferCall { to: payee(q.legs[0]), amount: q.amounts[0] }.abi_encode(),
    )];
    for (i, &leg) in q.legs.iter().enumerate() {
        let pool = &g.pools[leg.pool];
        let to = q.legs.get(i + 1).map_or(executor, |n| payee(*n));
        let out = q.amounts[i + 1];
        steps.push(match pool.kind {
            Kind::V3(fee) => step(
                v.router,
                ISwapRouter02::exactInputSingleCall {
                    params: ExactInputSingleParams {
                        tokenIn: g.tokens[g.token_in(leg)],
                        tokenOut: g.tokens[g.token_out(leg)],
                        fee: U24::from(fee),
                        recipient: to,
                        amountIn: U256::ZERO,
                        amountOutMinimum: U256::ZERO, // minProfit guards the whole cycle
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode(),
            ),
            _ => {
                let (o0, o1) = if leg.zero_for_one { (U256::ZERO, out) } else { (out, U256::ZERO) };
                step(
                    pool.addr,
                    IUniswapV2Pair::swapCall { amount0Out: o0, amount1Out: o1, to, data: Bytes::new() }
                        .abi_encode(),
                )
            }
        });
    }
    steps
}

fn encode_plan(steps: Vec<CallStep>, loan: U256, min_profit: U256, bribe: U256, deadline: u64) -> Vec<u8> {
    IAtomicArbExecutor::executeMorphoFlashArbCall {
        loanToken: WETH,
        loanAmount: loan,
        plan: ArbPlan {
            profitToken: WETH,
            minProfit: min_profit,
            bribeWei: bribe,
            deadline: U256::from(deadline),
            unwrapWethForBribe: !bribe.is_zero(),
            steps,
        },
    }
    .abi_encode()
}

/// Split gross profit. `None` when it does not cover gas plus the amount to keep.
/// Returns (bribe, minProfit); the contract checks minProfit before paying the bribe.
fn split_profit(gross: U256, gas_cost: U256, keep: U256, bribe_ratio: f64) -> Option<(U256, U256)> {
    let floor = gas_cost + keep;
    if gross <= floor {
        return None;
    }
    let bps = (bribe_ratio.clamp(0.0, 0.95) * 10_000.0).round() as u64;
    let bribe = (gross - floor) * U256::from(bps) / U256::from(10_000u64);
    Some((bribe, floor + bribe))
}

fn f64_to_u256(v: f64) -> U256 {
    if !v.is_finite() || v < 1.0 {
        return U256::ZERO;
    }
    U256::from_str_radix(&format!("{:.0}", v.floor()), 10).unwrap_or(U256::ZERO)
}

fn eth(v: U256) -> f64 {
    u256_to_f64(v, 18)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Head {
    number: u64,
    base_fee: U256,
}

/// Publishes the newest head only, so a slow scan never works through a backlog of old blocks.
/// Falls back to HTTP polling while the websocket is down.
async fn follow_heads(rpc: RpcClient, wss_url: String, tx: watch::Sender<Head>) {
    let publish = |h: Head| {
        tx.send_if_modified(|cur| {
            let newer = h.number > cur.number;
            if newer {
                *cur = h;
            }
            newer
        });
    };
    loop {
        if !wss_url.trim().is_empty() {
            if let Err(e) = follow_wss(&wss_url, &publish).await {
                eprintln!("[warn] WSS 断开，暂时改用 HTTP 轮询: {e:#}");
            }
        }
        for _ in 0..10 {
            if let Ok((number, base_fee)) = rpc.latest_block_and_base_fee().await {
                publish(Head { number, base_fee });
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if tx.is_closed() {
            return;
        }
    }
}

async fn follow_wss(url: &str, publish: &impl Fn(Head)) -> Result<()> {
    let (ws, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(url))
        .await
        .context("connect timeout")??;
    let (mut write, mut read) = ws.split();
    let sub = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_subscribe", "params": ["newHeads"]});
    write.send(Message::Text(sub.to_string().into())).await?;
    println!("[wss] 已订阅 newHeads");
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(40), read.next())
            .await
            .context("no new head for 40s")?
            .ok_or_else(|| anyhow!("stream ended"))??;
        match msg {
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap_or_default();
                let head = &v["params"]["result"];
                // Without a base fee the gas cost would look like zero, so such a head is ignored.
                if let (Some(number), Some(base_fee)) =
                    (parse_hex_u64(&head["number"]), parse_hex_u256(&head["baseFeePerGas"]))
                {
                    publish(Head { number, base_fee });
                }
            }
            Message::Ping(p) => write.send(Message::Pong(p)).await?,
            Message::Close(_) => return Err(anyhow!("closed by server")),
            _ => {}
        }
    }
}

struct Bot<'a> {
    rpc: &'a RpcClient,
    cfg: &'a Config,
    opts: &'a Options,
    venues: Venues,
    graph: Graph,
    bundles: FlashbotsBundleClient,
    executor: Option<Address>,
    from: Option<Address>,
    /// Cycles whose exact quote failed, keyed by the pool states it was made against. Pools
    /// rarely move between blocks, so this keeps false positives from using up every slot.
    rejected: HashMap<Vec<Leg>, Vec<State>>,
    pending: Vec<(String, u64)>,
    ticks: Vec<Ticks>,
    /// Newest head, to notice that the block being worked on is already out of date.
    heads: Option<watch::Receiver<Head>>,
    stats: Stats,
}

#[derive(Default)]
struct Stats {
    blocks: u64,
    failed_blocks: u64,
    verified: u64,
    sent: u64,
    mined: u64,
    reverted: u32,
    missed: u64,
}

impl Bot<'_> {
    fn fingerprint(&self, legs: &[Leg], states: &[Option<State>]) -> Vec<State> {
        legs.iter().filter_map(|l| states[l.pool]).collect()
    }

    fn outdated(&self, head: Head) -> bool {
        self.heads.as_ref().is_some_and(|rx| rx.borrow().number > head.number)
    }

    async fn report_pending(&mut self, head: u64) {
        // Entries leave `pending` only once settled, so a cancelled scan cannot lose one.
        for (hash, target) in self.pending.clone() {
            if head < target {
                continue;
            }
            match self.rpc.transaction_receipt(&hash).await {
                Ok(Some(rc)) => {
                    let ok = parse_hex_u64(&rc["status"]) == Some(1);
                    let gas = parse_hex_u256(&rc["gasUsed"]).unwrap_or_default()
                        * parse_hex_u256(&rc["effectiveGasPrice"]).unwrap_or_default();
                    if ok {
                        self.stats.mined += 1;
                    } else {
                        self.stats.reverted += 1;
                    }
                    println!(
                        "[套利结果] {} tx={hash} Gas费={:.6} ETH",
                        if ok { "✅ 成功" } else { "❌ 上链但回滚" },
                        eth(gas)
                    );
                }
                Ok(None) | Err(_) if head <= target + 1 => continue,
                Ok(None) => {
                    self.stats.missed += 1;
                    println!("[套利结果] ⏳ 目标区块 {target} 未打包（未花费Gas） tx={hash}");
                }
                Err(_) if head <= target + 20 => continue,
                Err(e) => println!("[套利结果] 查询失败，请手动核对 tx={hash}: {e:#}"),
            }
            self.pending.retain(|(h, _)| *h != hash);
        }
    }

    async fn summary(&self) {
        let s = &self.stats;
        let wallet = match self.from {
            Some(a) => self.rpc.balance(a).await.map_or("?".into(), |b| format!("{:.6}", eth(b))),
            None => "-".into(),
        };
        let held = match self.executor {
            Some(a) => self.weth_balance(a).await.map_or("?".into(), |b| format!("{:.6}", eth(b))),
            None => "-".into(),
        };
        println!(
            "[统计] 区块={} 失败={} 验证通过={} 已提交={} 成交={} 回滚={} 未打包={} | 钱包={wallet} ETH 合约内利润={held} WETH",
            s.blocks, s.failed_blocks, s.verified, s.sent, s.mined, s.reverted, s.missed
        );
    }

    async fn weth_balance(&self, account: Address) -> Result<U256> {
        let data = IERC20Meta::balanceOfCall { account }.abi_encode();
        let b = self.rpc.eth_call_raw(None, WETH, &data).await?;
        b.get(..32).map(U256::from_be_slice).ok_or_else(|| anyhow!("empty balance"))
    }

    /// Everything that would make live trading fail silently, checked once at startup.
    async fn preflight(&self) -> Result<Vec<String>> {
        let mut bad = Vec::new();
        let chain = self.rpc.call("eth_chainId", json!([])).await?;
        if parse_hex_u64(&chain) != Some(self.cfg.chain_id) {
            bad.push(format!("RPC 的链 ID 是 {chain}，和 CHAIN_ID={} 不一致", self.cfg.chain_id));
        }
        let signer = self.cfg.executor_private_key.parse::<PrivateKeySigner>().ok();
        match &signer {
            None if self.cfg.executor_private_key.is_empty() => {
                bad.push(".env 里的 wallet_private_key 是空的".into())
            }
            None => bad.push("wallet_private_key 格式不对（应为 64 位十六进制）".into()),
            Some(s) => {
                if self.from.is_some_and(|f| f != s.address()) {
                    bad.push(format!(
                        "EXECUTOR_ADDRESS / --from 与私钥对应的钱包 {:#x} 不一致",
                        s.address()
                    ));
                }
                if let Ok(w) = std::env::var("wallet_address") {
                    match Address::from_str(w.trim()) {
                        Ok(a) if a == s.address() => {}
                        Ok(_) => bad.push(format!(
                            "wallet_address 与私钥对应的钱包 {:#x} 不一致",
                            s.address()
                        )),
                        Err(_) => bad.push(format!(
                            "wallet_address 不是完整地址（应为 0x 加 40 位），私钥对应的是 {:#x}",
                            s.address()
                        )),
                    }
                }
            }
        }
        if self.cfg.flashbots_auth_key.parse::<PrivateKeySigner>().is_err() {
            bad.push("FLASHBOTS_AUTH_KEY 为空或格式不对，无法提交 Bundle".into());
        }
        let Some(executor) = self.executor else {
            bad.push("没有配置 ARB_EXECUTOR_CONTRACT_ADDRESS".into());
            return Ok(bad);
        };
        let account = self.from.unwrap_or(Address::ZERO);
        let calls = [
            IAtomicArbExecutor::ownerCall {}.abi_encode(),
            IAtomicArbExecutor::pausedCall {}.abi_encode(),
            IAtomicArbExecutor::wethCall {}.abi_encode(),
            IAtomicArbExecutor::executorsCall { account }.abi_encode(),
        ]
        .map(|d| (executor, d));
        let res = self.rpc.multicall3(&calls).await?;
        let word = |i: usize| -> Option<U256> {
            res[i].as_ref().and_then(|b| b.get(..32)).map(U256::from_be_slice)
        };
        let as_word = |a: Address| U256::from_be_slice(a.into_word().as_slice());
        match (word(0), word(1), word(2), word(3)) {
            (Some(owner), Some(paused), Some(weth), Some(allowed)) => {
                if !paused.is_zero() {
                    bad.push("执行合约处于暂停状态".into());
                }
                if weth != as_word(WETH) {
                    bad.push("执行合约的 WETH 地址不对".into());
                }
                if self.from.is_some() && allowed.is_zero() && owner != as_word(account) {
                    bad.push(format!("钱包 {account:#x} 不在执行合约的白名单里"));
                }
            }
            _ => bad.push(format!("{executor:#x} 不是 AtomicArbExecutor 合约")),
        }
        if let Some(from) = self.from {
            let bal = self.rpc.balance(from).await?;
            println!("钱包 {from:#x} 余额 {:.6} ETH | 执行合约 {executor:#x}", eth(bal));
            if bal.is_zero() {
                bad.push("钱包没有 ETH，付不了 Gas".into());
            }
        }
        Ok(bad)
    }

    async fn on_block(&mut self, head: Head) -> Result<()> {
        let started = Instant::now();
        self.report_pending(head.number).await;
        if u256_to_f64(head.base_fee, 9) > self.cfg.max_gas_price_gwei {
            println!("[跳过] block={} baseFee 超过 MAX_GAS_PRICE_GWEI", head.number);
            return Ok(());
        }
        let tag = format!("0x{:x}", head.number);
        let states = load_states(self.rpc, &self.graph, &tag).await?;
        // The base fee can rise by at most 1/8 in the block we target.
        let gas_price = head.base_fee * U256::from(9u64) / U256::from(8u64) + U256::from(1u64);

        refresh_ticks(
            self.rpc, &self.venues, &self.graph, &states, &mut self.ticks, head.number, &tag,
        )
        .await?;

        let (cap, gas_f) = (u256_to_f64(self.opts.max_loan, 0), u256_to_f64(gas_price, 0));
        let keep_f = u256_to_f64(self.opts.min_keep_wei, 0);
        let mut ranked = self.graph.rank(&states, self.opts.max_hops, cap, gas_f, keep_f);
        let total = ranked.len();
        ranked.truncate(REFINE_LIMIT);
        for c in &mut ranked {
            self.graph.refine(c, &states, &self.ticks, cap, gas_f);
        }
        ranked.sort_by(|a, b| b.est_net.total_cmp(&a.est_net));
        let closest = ranked.first().map_or("-".to_string(), |c| {
            format!("{:+.6} ETH {}", c.est_net / 1e18, self.graph.describe(&c.legs))
        });
        ranked.retain(|c| c.est_net > keep_f);
        let real = ranked.len();
        let fresh: Vec<Candidate> = ranked
            .into_iter()
            .filter(|c| self.rejected.get(&c.legs) != Some(&self.fingerprint(&c.legs, &states)))
            .take(self.opts.top_k)
            .collect();
        let quotes =
            exact_quotes(self.rpc, &self.venues, &self.graph, &states, &fresh, self.opts.max_loan, &tag)
                .await?;

        // Best size of each cycle, by exact gross profit minus ranking gas.
        let mut best: HashMap<Vec<Leg>, (f64, Quote)> = HashMap::new();
        for q in quotes {
            let last = q.amounts[q.amounts.len() - 1];
            let net = eth(last) - eth(q.amounts[0])
                - self.graph.rank_gas(&q.legs) as f64 * eth(gas_price);
            if best.get(&q.legs).is_none_or(|(n, _)| net > *n) {
                best.insert(q.legs.clone(), (net, q));
            }
        }
        let keep = eth(self.opts.min_keep_wei);
        if self.rejected.len() > 50_000 {
            self.rejected.clear();
        }
        for c in &fresh {
            if best.get(&c.legs).is_none_or(|(n, _)| *n <= keep) {
                let fp = self.fingerprint(&c.legs, &states);
                self.rejected.insert(c.legs.clone(), fp);
            }
        }
        let mut good: Vec<(f64, Quote)> = best.into_values().collect();
        good.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!(
            "[{}] block={} baseFee={:.4}gwei 初筛={total} 精算有利润={real} 链上验证={} 耗时={}ms | 最好的路线: {closest}",
            Local::now().format("%H:%M:%S"),
            head.number,
            u256_to_f64(head.base_fee, 9),
            fresh.len(),
            started.elapsed().as_millis()
        );
        if let Some((n, q)) = good.first() {
            println!("  [链上报价] 净利={n:+.6} ETH {}", self.graph.describe(&q.legs));
        }
        for (net, q) in good.into_iter().filter(|(n, _)| *n > keep).take(3) {
            if self.outdated(head) {
                println!("[跳过] 已经有新区块，放弃 block={} 的机会", head.number);
                break;
            }
            if self.try_execute(head, gas_price, net, &q).await? {
                break; // one nonce, one bundle per block
            }
            // Reverted or not worth its gas: the same pools would give the same answer again.
            // Not when a newer block arrived meanwhile, which also makes a simulation fail.
            if !self.outdated(head) {
                let fp = self.fingerprint(&q.legs, &states);
                self.rejected.insert(q.legs, fp);
            }
        }
        Ok(())
    }

    /// Returns true once a transaction has been simulated successfully (and sent, when live).
    async fn try_execute(&mut self, head: Head, gas_price: U256, net: f64, q: &Quote) -> Result<bool> {
        let target = head.number + 1;
        println!(
            "[发现机会] {} | 借入={:.4} WETH 毛利={:.6} 估算净利={net:.6} ETH",
            self.graph.describe(&q.legs),
            eth(q.amounts[0]),
            eth(q.gross())
        );
        let (Some(executor), Some(from)) = (self.executor, self.from) else {
            println!("  [模拟] 跳过：需要 ARB_EXECUTOR_CONTRACT_ADDRESS 和 EXECUTOR_ADDRESS（或 --from）");
            return Ok(false);
        };
        let steps = build_steps(&self.venues, &self.graph, executor, q);
        let keep = self.opts.min_keep_wei;

        // A 1 wei bribe makes the estimate include the unwrap and coinbase transfer.
        let probe = encode_plan(steps.clone(), q.amounts[0], U256::ZERO, U256::from(1u64), target);
        let gas = match self.rpc.estimate_gas(Some(from), executor, &probe).await {
            Ok(g) => g,
            Err(e) => {
                println!("  [模拟] 回滚，放弃（未上链）: {e:#}");
                return Ok(false);
            }
        };
        let gas_cost = U256::from(gas) * gas_price;
        let Some((bribe, min_profit)) = split_profit(q.gross(), gas_cost, keep, self.opts.bribe_ratio) else {
            println!("  [模拟] 实测 gas={gas}（{:.6} ETH），利润不够，放弃", eth(gas_cost));
            return Ok(false);
        };
        if bribe.is_zero() {
            println!("  [跳过] 贿赂为 0，builder 不会打包");
            return Ok(false);
        }
        let gas_limit = gas + gas / 5 + 30_000;
        let data = encode_plan(steps, q.amounts[0], min_profit, bribe, target);
        let ret = match self
            .rpc
            .eth_call_raw_at(Some(from), executor, &data, "latest", Some(gas_limit))
            .await
        {
            Ok(b) => b,
            Err(e) => {
                println!("  [模拟] 最终交易回滚，放弃（未上链）: {e:#}");
                return Ok(false);
            }
        };
        let profit = ret.get(..32).map(U256::from_be_slice).unwrap_or_default();
        println!(
            "  [模拟] ✅ 通过 毛利={:.6} gas={gas} Gas费≤{:.6} 贿赂={:.6} 到手≥{:.6} ETH",
            eth(profit),
            eth(gas_cost),
            eth(bribe),
            eth(profit.saturating_sub(gas_cost + bribe))
        );
        self.stats.verified += 1;
        self.record(target, q, profit, gas_cost, bribe);
        if self.cfg.dry_run {
            println!("  [DRY_RUN=true] 只模拟，不签名不发送");
            return Ok(true);
        }

        let key = &self.cfg.executor_private_key;
        let signer: PrivateKeySigner = key.parse().context("DRY_RUN=false 需要有效的私钥")?;
        if signer.address() != from {
            return Err(anyhow!("模拟地址 {from:#x} 与签名钱包 {:#x} 不一致，拒绝发送", signer.address()));
        }
        let max_fee: u128 = (head.base_fee * U256::from(2u64) + U256::from(1u64))
            .try_into()
            .map_err(|_| anyhow!("max fee overflow"))?;
        let (nonce, balance) =
            tokio::try_join!(self.rpc.tx_count_pending(from), self.rpc.balance(from))?;
        let need = U256::from(gas_limit) * U256::from(max_fee);
        if balance < need {
            println!(
                "  [跳过] 钱包余额 {:.6} ETH 不够付 Gas 上限 {:.6} ETH，请充值",
                eth(balance),
                eth(need)
            );
            return Ok(true);
        }
        if self.outdated(head) {
            println!("  [跳过] 已经有新区块，不再提交");
            return Ok(true);
        }
        // Priority fee is zero: the builder is paid through the coinbase transfer.
        let raw = sign_eip1559_tx(
            key, self.cfg.chain_id, nonce, executor, U256::ZERO, gas_limit, max_fee, 0, data.into(),
        )?;
        let hash = format!("{:#x}", keccak256(alloy_primitives::hex::decode(&raw)?));
        println!("  [套利执行] 提交私有 Bundle tx={hash} 目标区块={target} nonce={nonce}");
        // Tracked before sending, so the result is reported even if this scan is cut short.
        self.pending.push((hash, target));
        self.stats.sent += 1;
        for (url, res) in self
            .bundles
            .send_bundle_to_relays(&self.cfg.relay_urls, &[raw], target, None)
            .await
        {
            match res {
                Ok(v) if v.get("error").is_some_and(|e| !e.is_null()) => {
                    println!("    [Relay] ⚠️ {url} 拒绝: {}", v["error"])
                }
                Ok(v) => println!("    [Relay] {url}: {v}"),
                Err(e) => println!("    [Relay] {url} 失败: {e:#}"),
            }
        }
        Ok(true)
    }

    /// Append verified opportunities to logs/cycle_opps.jsonl for judging the strategy offline.
    fn record(&self, target: u64, q: &Quote, profit: U256, gas_cost: U256, bribe: U256) {
        let line = json!({
            "time": Local::now().to_rfc3339(),
            "target_block": target,
            "path": self.graph.describe(&q.legs),
            "loan_eth": eth(q.amounts[0]),
            "gross_eth": eth(profit),
            "gas_eth": eth(gas_cost),
            "bribe_eth": eth(bribe),
            "dry_run": self.cfg.dry_run,
        });
        let dir = self.cfg.base_dir.join("logs");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("cycle_opps.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Two live copies would fight over one wallet's nonce. The lock is released when the process ends.
fn single_instance(cfg: &Config) -> Result<std::fs::File> {
    let dir = cfg.base_dir.join("logs");
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::File::create(dir.join("cycle_bot.lock"))?;
    f.try_lock().map_err(|_| anyhow!("已经有一个 cycle-bot 在实盘运行"))?;
    Ok(f)
}

pub async fn run(rpc: &RpcClient, cfg: &Config, opts: &Options) -> Result<()> {
    let parse = |s: &str| Address::from_str(s.trim()).ok();
    let from = opts.sim_from.or_else(|| parse(&cfg.executor_address)).or_else(|| {
        cfg.executor_private_key.parse::<PrivateKeySigner>().ok().map(|s| s.address())
    });
    let venues = Venues::load()?;
    let graph = discover(rpc, &venues, opts.tokens_file.as_deref()).await?;
    println!(
        "多跳套利启动 | 模式={} | 代币={} 池子={} | 最多 {} 跳 | 最低保留 {:.6} ETH | 贿赂比例 {:.0}%",
        if cfg.dry_run { "DRY_RUN(仅模拟)" } else { "LIVE(实盘)" },
        graph.tokens.len(),
        graph.pools.len(),
        opts.max_hops,
        eth(opts.min_keep_wei),
        opts.bribe_ratio.clamp(0.0, 0.95) * 100.0
    );
    let ticks = vec![Ticks::default(); graph.pools.len()];
    let mut bot = Bot {
        rpc,
        cfg,
        opts,
        venues,
        graph,
        bundles: FlashbotsBundleClient::new(cfg)?,
        executor: parse(&cfg.arb_executor_contract_address),
        from,
        rejected: HashMap::new(),
        ticks,
        pending: Vec::new(),
        heads: None,
        stats: Stats::default(),
    };
    let problems = bot.preflight().await?;
    for p in &problems {
        println!("[配置问题] {p}");
    }
    let mut _lock = None;
    if !cfg.dry_run {
        if !problems.is_empty() {
            println!("实盘模式下必须先解决以上问题，程序退出。");
            std::process::exit(EXIT_NEEDS_ATTENTION);
        }
        match single_instance(cfg) {
            Ok(l) => _lock = Some(l),
            Err(e) => {
                println!("{e:#}，程序退出。");
                std::process::exit(EXIT_NEEDS_ATTENTION);
            }
        }
    }
    if opts.once {
        let (number, base_fee) = rpc.latest_block_and_base_fee().await?;
        return bot.on_block(Head { number, base_fee }).await;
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
                let result = tokio::time::timeout(BLOCK_TIMEOUT, bot.on_block(head))
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("扫描超时，跳过这个区块")));
                if let Err(e) = result {
                    bot.stats.failed_blocks += 1;
                    eprintln!("[warn] block={} {e:#}", head.number);
                }
                if bot.stats.blocks % SUMMARY_BLOCKS == 0 {
                    bot.summary().await;
                }
                if bot.stats.reverted >= opts.max_reverts {
                    bot.summary().await;
                    println!("[保护] 累计 {} 笔交易上链后回滚，已停止，请先查明原因。", bot.stats.reverted);
                    std::process::exit(EXIT_NEEDS_ATTENTION);
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("\nStopped by user.");
                bot.summary().await;
                follower.abort();
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e18(n: u64) -> U256 {
        U256::from(n) * U256::from(10u64).pow(U256::from(18u64))
    }

    fn v2_out(x: f64, i: f64, o: f64) -> f64 {
        0.997 * x * o / (i + 0.997 * x)
    }

    #[test]
    fn composed_curve_matches_sequential_swaps_and_its_optimum_is_a_maximum() {
        let r = [(1000.0, 3.2e6), (3.0e6, 70.0), (68.0, 1005.0)];
        let c = r.iter().fold(Curve::IDENTITY, |c, (i, o)| c.then(Curve::swap(*i, *o, 0.997)));
        let seq = |x: f64| r.iter().fold(x, |x, (i, o)| v2_out(x, *i, *o));
        for x in [0.01, 1.0, 50.0, 900.0] {
            assert!((c.out(x) / seq(x) - 1.0).abs() < 1e-12);
        }
        let (x, p) = c.best(1e9).unwrap();
        for k in [0.5, 0.9, 0.99, 1.01, 1.1, 2.0] {
            assert!(seq(x * k) - x * k < p);
        }
        assert_eq!(c.best(x / 2.0).unwrap().0, x / 2.0);
    }

    #[test]
    fn v3_virtual_reserves_reproduce_the_spot_price() {
        let pool = Pool { kind: Kind::V3(500), addr: Address::ZERO, t0: 0, t1: 1 };
        // sqrtP = 2 -> price 4 token1 per token0
        let state = (U256::from(2u64) << 96, e18(1_000_000));
        assert!((leg_curve(&pool, &state, true).unwrap().a - 4.0 * 0.9995).abs() < 1e-9);
        assert!((leg_curve(&pool, &state, false).unwrap().a - 0.25 * 0.9995).abs() < 1e-9);
    }

    #[test]
    fn tick_walk_uses_changing_liquidity_and_stops_at_the_loaded_range() {
        // Price 1, L = 1e6 inside [0.99, 1.01], 1e5 outside it.
        let t = Ticks { ticks: vec![(0.99, 9e5), (1.01, -9e5)], lo: 0.5, hi: 2.0, loaded_at: 0 };
        let st = (U256::from(1u64) << 96, U256::from(1_000_000u64));
        // Small swaps match the constant-product formula in both directions.
        for zfo in [true, false] {
            let x = 5_000.0;
            assert!((v3_out(&st, &t, 1.0, x, zfo) - x * 1e6 / (1e6 + x)).abs() < 1e-6);
        }
        // To 1.01 costs 1e4; the remaining 1e4 moves the price by 0.1 at a tenth of the liquidity.
        let want = 1e6 * (1.0 - 1.0 / 1.01) + 1e5 * (1.0 / 1.01 - 1.0 / 1.11);
        assert!((v3_out(&st, &t, 1.0, 2e4, false) - want).abs() < 1e-6);
        let want = 1e6 * 0.01 + 1e5 * (0.99 - 1.0 / (1.0 / 0.99 + 0.1));
        let to_tick = 1e6 * (1.0 / 0.99 - 1.0);
        assert!((v3_out(&st, &t, 1.0, to_tick + 1e4, true) - want).abs() < 1e-6);
        // Beyond the loaded range extra input earns nothing.
        assert_eq!(v3_out(&st, &t, 1.0, 1e9, false), v3_out(&st, &t, 1.0, 1e12, false));
        for zfo in [true, false] {
            assert_eq!(v3_out(&st, &Ticks::default(), 1.0, 1e3, zfo), 0.0);
        }
        assert_eq!((word_of(-1, 10), word_of(2559, 10), word_of(2560, 10)), (-1, 0, 1));
    }

    fn triangle() -> (Graph, Vec<Option<State>>) {
        let t: Vec<Address> = (1..=3u8).map(Address::with_last_byte).collect();
        let p = |kind, n, t0, t1| Pool { kind, addr: Address::with_last_byte(n), t0, t1 };
        let g = Graph::new(
            vec!["WETH".into(), "A".into(), "B".into()],
            t,
            vec![p(Kind::V2, 11, 0, 1), p(Kind::Sushi, 12, 1, 2), p(Kind::V2, 13, 0, 2)],
        );
        // The B/WETH pool overpays by 5%, so only W->A->B->W is profitable.
        let s = vec![
            Some((e18(1000), e18(1000))),
            Some((e18(1000), e18(1000))),
            Some((e18(1050), e18(1000))),
        ];
        (g, s)
    }

    #[test]
    fn ranks_only_the_profitable_direction_and_respects_max_hops() {
        let (g, s) = triangle();
        let r = g.rank(&s, 4, 1e30, 0.0, 0.0);
        assert_eq!(r.len(), 1);
        assert_eq!(g.describe(&r[0].legs), "WETH -[v2]-> A -[sushi]-> B -[v2]-> WETH");
        assert!(g.rank(&s, 2, 1e30, 0.0, 0.0).is_empty());
        assert!(g.rank(&s, 4, 1e30, 1e15, 0.0).is_empty()); // gas larger than the profit
    }

    #[test]
    fn missing_pool_state_disables_the_pool() {
        let (g, mut s) = triangle();
        s[1] = None;
        assert!(g.rank(&s, 4, 1e30, 0.0, 0.0).is_empty());
    }

    #[test]
    fn profit_split_always_keeps_the_minimum() {
        let (gross, gas, keep) = (e18(10), e18(2), e18(1));
        let (bribe, min) = split_profit(gross, gas, keep, 0.5).unwrap();
        assert_eq!(bribe, e18(7) / U256::from(2u64));
        assert_eq!(min - bribe, gas + keep);
        // A ratio above 1 is clamped, so something is always left over.
        let (bribe, min) = split_profit(gross, gas, keep, 5.0).unwrap();
        assert!(min <= gross && gross - bribe - gas >= keep);
        assert!(split_profit(e18(3), gas, keep, 0.5).is_none());
    }
}
