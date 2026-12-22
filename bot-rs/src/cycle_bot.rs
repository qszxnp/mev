//! Multi-hop cycle arbitrage across every venue in `cycle_venues`.
//!
//! Modelled on the on-chain searcher 0x5738C66F... (see analysis_0x5738.md): a zero-fee Morpho
//! flash loan, several atomic swaps, and a direct `block.coinbase` payment to the builder. Runs
//! on the deployed `AtomicArbExecutor`, which can borrow any token and run any list of calls.
//!
//! Per block:
//!   1. read every pool's state with Multicall3, pinned to that block;
//!   2. rank all cycles locally. A constant-product swap is `a*x / (1 + c*x)`, and so is any
//!      chain of them, so the best input has a closed form. Other pools are approximated by such
//!      a curve, which is only a first filter;
//!   3. re-price those cycles locally: real tick liquidity, or interpolated quotes;
//!   4. re-quote the best few exactly, on chain;
//!   5. simulate the real transaction, price gas and bribe, simulate again, then submit.
//!
//! Cycles start from any token Morpho can lend, not only WETH: USDC -> USDT -> USDC never touches
//! WETH and would otherwise be missed. Each cycle is searched once, from the first such token.

use crate::abi::{ArbPlan, CallStep, IAtomicArbExecutor, IERC20Meta, MORPHO_BLUE, WETH};
use crate::bundle::{sign_eip1559_tx, FlashbotsBundleClient};
use crate::config::Config;
use crate::cycle_venues::{
    convert_quote, convert_steps, discover, f64_to_u256, multicall, refresh_ticks, sqrt_price, tick_walk, word,
    DiscoverOptions, HookScope, Kind, Leg, Market, PoolKey, Quote as Price, State, Ticks, Venues, LOAN_TOKENS,
};
use crate::hook_bot::{self, Tracker, Windows};
use crate::live::{follow_heads, single_instance, wallet_problems, Head, EXIT_NEEDS_ATTENTION};
use crate::math::u256_to_f64;
use crate::rpc::{parse_hex_u256, parse_hex_u64, RpcClient};
use alloy_primitives::{keccak256, Address, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const MAX_HOPS: usize = 4;
/// Fractions of the locally computed best input that get an exact quote.
const SIZE_BPS: [u64; 4] = [10_300, 10_000, 9_000, 6_000];
/// Cycles that go from the closed-form filter to the accurate local pricing.
const REFINE_LIMIT: usize = 4_000;
/// Between two tokens, only this many pools per direction are followed: the best priced ones,
/// and the deepest ones.
const BEST_PRICED: usize = 5;
const DEEPEST: usize = 3;
/// Tick liquidity changes only when someone adds or removes a position, so each pool is
/// re-read once per this many blocks, or as soon as its price leaves the loaded range.
const TICK_REFRESH_BLOCKS: u64 = 40;
/// Pools appear and dry up; the whole list is rebuilt this often (about six hours).
const REDISCOVER_BLOCKS: u64 = 1_800;
/// How much of each token Morpho can lend is re-read this often.
const LOAN_REFRESH_BLOCKS: u64 = 50;
/// A scan that takes longer than this has missed its block anyway; give up on it.
const BLOCK_TIMEOUT: Duration = Duration::from_secs(20);
const SUMMARY_BLOCKS: u64 = 300;
const GAS_BASE: u64 = 180_000;
/// Swapping part of the profit to ETH for the builder, when the loan is not WETH.
const GAS_CONVERT: u64 = 150_000;
/// A pool paying less than this share of the local price is not trusted.
const LOCAL_PRICE_TOLERANCE: f64 = 0.95;
const MUTE_BLOCKS: u64 = 100;
/// Verification rounds per block: a round only repeats when it exposed a bad pool.
const VERIFY_ROUNDS: usize = 6;

pub struct Options {
    pub max_hops: usize,
    pub min_keep_wei: U256,
    pub bribe_ratio: f64,
    pub max_loan: U256,
    pub top_k: usize,
    pub sim_from: Option<Address>,
    pub tokens_file: Option<String>,
    pub long_tail: bool,
    pub min_depth_eth: f64,
    pub max_pools: usize,
    pub skip_venues: Vec<String>,
    pub max_reverts: u32,
    pub once: bool,
    /// Set for `hook-bot`: watch new V4 pools with a hook, and only trade cycles through one.
    pub hooks: Option<hook_bot::Options>,
}

#[derive(Clone, Debug)]
struct Candidate {
    start: usize,
    legs: Vec<Leg>,
    est_input: f64,
    /// Estimated gross profit minus ranking gas, in wei.
    est_net: f64,
}

#[derive(Clone, Debug)]
struct Quote {
    start: usize,
    legs: Vec<Leg>,
    /// amounts[0] is the loan, amounts[i + 1] the output of leg i.
    amounts: Vec<U256>,
}

impl Quote {
    fn gross(&self) -> U256 {
        self.amounts[self.amounts.len() - 1].saturating_sub(self.amounts[0])
    }
}

/// A token cycles may start from.
#[derive(Clone, Copy, Debug)]
struct Start {
    token: usize,
    /// Largest loan, in raw units.
    cap: f64,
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

fn leg_curve(m: &Market, state: &State, leg: Leg) -> Option<Curve> {
    let pool = &m.pools[leg.pool];
    let (r0, r1) = match pool.kind {
        Kind::Alt(_) => {
            let (a, c) = m.ladders[leg.pool][leg.zero_for_one as usize].curve()?;
            return Some(Curve { a, c });
        }
        Kind::V2 => (u256_to_f64(state.a, 0), u256_to_f64(state.b, 0)),
        _ => {
            // Virtual reserves inside the current tick range.
            let (sqrt_p, liquidity) = (sqrt_price(state), u256_to_f64(state.b, 0));
            (liquidity / sqrt_p, liquidity * sqrt_p)
        }
    };
    let (r_in, r_out) = if leg.zero_for_one { (r0, r1) } else { (r1, r0) };
    let gamma = 1.0 - state.fee[leg.zero_for_one as usize] as f64 / 1e6;
    (r_in.is_finite() && r_out.is_finite() && r_in > 0.0 && r_out > 0.0 && gamma > 0.0)
        .then(|| Curve::swap(r_in, r_out, gamma))
}

/// Local estimate of what one leg pays.
fn leg_out(m: &Market, states: &[Option<State>], ticks: &[Ticks], leg: Leg, x: f64) -> f64 {
    let Some(st) = &states[leg.pool] else { return 0.0 };
    match m.pools[leg.pool].kind {
        Kind::V2 => {
            let (a, b) = (u256_to_f64(st.a, 0), u256_to_f64(st.b, 0));
            let (i, o) = if leg.zero_for_one { (a, b) } else { (b, a) };
            let x = x * (1.0 - st.fee[0] as f64 / 1e6);
            x * o / (i + x)
        }
        Kind::Alt(_) => m.ladders[leg.pool][leg.zero_for_one as usize].out(x),
        _ => tick_walk(st, &ticks[leg.pool], x, leg.zero_for_one),
    }
}

fn token_in(m: &Market, l: Leg) -> usize {
    let p = &m.pools[l.pool];
    if l.zero_for_one { p.t0 } else { p.t1 }
}

fn token_out(m: &Market, l: Leg) -> usize {
    let p = &m.pools[l.pool];
    if l.zero_for_one { p.t1 } else { p.t0 }
}

fn describe(m: &Market, legs: &[Leg]) -> String {
    let mut s = m.tokens[token_in(m, legs[0])].symbol.clone();
    for l in legs {
        s += &format!(" -[{}]-> {}", m.pools[l.pool].label, m.tokens[token_out(m, *l)].symbol);
    }
    s
}

fn rank_gas(m: &Market, start: usize, legs: &[Leg]) -> u64 {
    let convert = if start == 0 { 0 } else { GAS_CONVERT };
    GAS_BASE + convert + legs.iter().map(|l| m.pools[l.pool].gas()).sum::<u64>()
}

struct Edge {
    leg: Leg,
    to: usize,
    curve: Curve,
}

/// The pools worth following out of every token.
fn edges(m: &Market, states: &[Option<State>], muted: &HashMap<Leg, (u64, State)>) -> Vec<Vec<Edge>> {
    let mut by_pair: HashMap<(usize, usize), Vec<Edge>> = HashMap::new();
    for (i, st) in states.iter().enumerate() {
        let Some(st) = st else { continue };
        for zero_for_one in [true, false] {
            let leg = Leg { pool: i, zero_for_one };
            if muted.contains_key(&leg) {
                continue;
            }
            if let Some(curve) = leg_curve(m, st, leg) {
                let to = token_out(m, leg);
                by_pair.entry((token_in(m, leg), to)).or_default().push(Edge { leg, to, curve });
            }
        }
    }
    let mut adj: Vec<Vec<Edge>> = (0..m.tokens.len()).map(|_| Vec::new()).collect();
    for ((from, _), mut list) in by_pair {
        list.sort_by(|x, y| y.curve.a.total_cmp(&x.curve.a));
        if list.len() > BEST_PRICED + DEEPEST {
            let mut rest = list.split_off(BEST_PRICED);
            rest.sort_by(|x, y| x.curve.c.total_cmp(&y.curve.c));
            rest.truncate(DEEPEST);
            list.extend(rest);
        }
        adj[from].extend(list);
    }
    adj
}

struct Search<'a> {
    adj: &'a [Vec<Edge>],
    start: usize,
    max_hops: usize,
    /// back[h][t]: best possible rate from t to the start in at most h legs. An upper bound, so
    /// cutting on it loses nothing.
    back: Vec<Vec<f64>>,
}

impl Search<'_> {
    /// `closed` marks tokens that may not be visited: earlier starts, whose cycles were searched.
    fn new<'a>(adj: &'a [Vec<Edge>], start: usize, max_hops: usize, closed: &[bool]) -> Search<'a> {
        let mut back = vec![vec![0.0; adj.len()]];
        back[0][start] = 1.0;
        for h in 1..max_hops {
            let mut row = back[h - 1].clone();
            for (t, list) in adj.iter().enumerate() {
                if closed[t] || t == start {
                    continue;
                }
                for e in list.iter().filter(|e| !closed[e.to]) {
                    row[t] = f64::max(row[t], e.curve.a * back[h - 1][e.to]);
                }
            }
            back.push(row);
        }
        Search { adj, start, max_hops, back }
    }

    fn walk(&self, at: usize, curve: Curve, path: &mut Vec<Leg>, visited: &mut [bool], found: &mut impl FnMut(&[Leg], Curve)) {
        let left = self.max_hops - path.len() - 1;
        for e in &self.adj[at] {
            if visited[e.to] && e.to != self.start {
                continue;
            }
            if curve.a * e.curve.a * self.back[left][e.to] <= 1.0 || path.iter().any(|l| l.pool == e.leg.pool) {
                continue;
            }
            let next = curve.then(e.curve);
            path.push(e.leg);
            if e.to == self.start {
                found(path, next);
            } else {
                visited[e.to] = true;
                self.walk(e.to, next, path, visited, found);
                visited[e.to] = false;
            }
            path.pop();
        }
    }
}

/// Cycles worth pricing properly, best closed-form estimate first, and how many there were. Liquidity can grow past the
/// current tick, so the estimate only has to reach a third of gas plus `keep`.
fn rank(m: &Market, adj: &[Vec<Edge>], starts: &[Start], max_hops: usize, gas_price: f64, keep: f64, hooked_only: bool) -> (Vec<Candidate>, usize) {
    let mut out: Vec<Candidate> = Vec::new();
    // One absurdly priced pool can make a million paths look good: keep only the best.
    let mut floor = f64::NEG_INFINITY;
    let mut total = 0;
    let best_first = |a: &Candidate, b: &Candidate| b.est_net.total_cmp(&a.est_net);
    let mut closed = vec![false; m.tokens.len()];
    for s in starts {
        let price = m.price[s.token];
        let mut visited = closed.clone();
        Search::new(adj, s.token, max_hops, &closed).walk(s.token, Curve::IDENTITY, &mut Vec::new(), &mut visited, &mut |legs, curve| {
            if hooked_only && !legs.iter().any(|l| m.pools[l.pool].hooked()) {
                return;
            }
            if let Some((x, gross)) = curve.best(s.cap) {
                let (gross, gas) = (gross * price, rank_gas(m, s.token, legs) as f64 * gas_price);
                if 3.0 * gross <= gas + keep {
                    return;
                }
                total += 1;
                if gross - gas > floor {
                    out.push(Candidate { start: s.token, legs: legs.to_vec(), est_input: x, est_net: gross - gas });
                    if out.len() >= 4 * REFINE_LIMIT {
                        out.sort_unstable_by(best_first);
                        out.truncate(REFINE_LIMIT);
                        floor = out[REFINE_LIMIT - 1].est_net;
                    }
                }
            }
        });
        closed[s.token] = true;
    }
    out.sort_unstable_by(best_first);
    out.truncate(REFINE_LIMIT);
    (out, total)
}

/// Replaces the closed-form estimate with the best input found on real liquidity. Profit is
/// concave in the input, so a ternary search (on a log scale) finds the peak.
fn refine(m: &Market, c: &mut Candidate, states: &[Option<State>], ticks: &[Ticks], cap: f64, gas_price: f64) {
    let profit = |lx: f64| {
        let x = lx.exp();
        c.legs.iter().fold(x, |x, l| leg_out(m, states, ticks, *l, x)) - x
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
    c.est_net = profit(best) * m.price[c.start] - rank_gas(m, c.start, &c.legs) as f64 * gas_price;
    c.est_input = best.exp();
}

/// Exact output of every candidate at every size, leg by leg. The calls of all rows share one
/// multicall, so this takes at most one round trip per hop. Also returns the legs whose on-chain
/// price contradicts the local one.
#[allow(clippy::too_many_arguments)]
async fn exact_quotes(
    rpc: &RpcClient,
    v: &Venues,
    m: &Market,
    states: &[Option<State>],
    ticks: &[Ticks],
    cands: &[Candidate],
    starts: &[Start],
    tag: &str,
) -> Result<(Vec<Quote>, HashMap<Leg, &'static str>)> {
    // Leg -> what is wrong with it, or None once any size matched the local price.
    let mut verdict: HashMap<Leg, Option<&'static str>> = HashMap::new();
    let mut rows: Vec<Option<Quote>> = Vec::new();
    for c in cands {
        let cap = starts.iter().find(|s| s.token == c.start).map_or(0.0, |s| s.cap);
        let mut seen = HashSet::new();
        for bps in SIZE_BPS {
            let x = f64_to_u256((c.est_input * bps as f64 / 1e4).min(cap));
            if !x.is_zero() && seen.insert(x) {
                rows.push(Some(Quote { start: c.start, legs: c.legs.clone(), amounts: vec![x] }));
            }
        }
    }
    for hop in 0..MAX_HOPS {
        let mut calls = Vec::new();
        let mut asked = Vec::new();
        let mut answers: Vec<(usize, Option<U256>)> = Vec::new();
        for (i, slot) in rows.iter().enumerate() {
            let Some(q) = slot else { continue };
            let Some(&leg) = q.legs.get(hop) else { continue };
            match m.exact(v, leg, states[leg.pool].as_ref(), q.amounts[hop]) {
                Price::Known(o) => answers.push((i, Some(o))),
                Price::Call(c) => {
                    calls.push(c);
                    asked.push((i, leg));
                }
                // No quoter to ask: trust the local walk, the final simulation checks it.
                Price::Unavailable if m.pools[leg.pool].kind == Kind::Cl => {
                    let x = u256_to_f64(q.amounts[hop], 0);
                    let o = f64_to_u256(leg_out(m, states, ticks, leg, x));
                    answers.push((i, Some(o).filter(|o| !o.is_zero())));
                }
                Price::Unavailable => answers.push((i, None)),
            }
        }
        for ((i, leg), r) in asked.into_iter().zip(multicall(rpc, calls, tag, 24).await?) {
            answers.push((i, r.and_then(|b| m.decode(leg, &b))));
        }
        for (i, out) in answers {
            let Some(q) = rows[i].as_mut() else { continue };
            let leg = q.legs[hop];
            let local = leg_out(m, states, ticks, leg, u256_to_f64(q.amounts[hop], 0));
            let problem = match out {
                None => Some("链上报价失败"),
                Some(o) if u256_to_f64(o, 0) < local * LOCAL_PRICE_TOLERANCE => Some("链上报价远低于本地估价"),
                Some(_) => None,
            };
            let known = verdict.entry(leg).or_insert(problem);
            if problem.is_none() {
                *known = None;
            }
            match out.map(|o| m.haircut(leg, o)).filter(|o| !o.is_zero()) {
                Some(o) => q.amounts.push(o),
                None => rows[i] = None,
            }
        }
    }
    let bad = verdict.into_iter().filter_map(|(l, p)| Some((l, p?))).collect();
    Ok((rows.into_iter().flatten().collect(), bad))
}

fn encode_plan(token: Address, steps: Vec<CallStep>, loan: U256, min_profit: U256, bribe: U256, deadline: u64) -> Vec<u8> {
    IAtomicArbExecutor::executeMorphoFlashArbCall {
        loanToken: token,
        loanAmount: loan,
        plan: ArbPlan {
            profitToken: token,
            minProfit: min_profit,
            bribeWei: bribe,
            deadline: U256::from(deadline),
            // Other tokens are swapped to ETH by the last steps, so the ETH is already there.
            unwrapWethForBribe: !bribe.is_zero() && token == WETH,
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

/// Index of the step that failed, from the executor's `StepFailed(uint256,bytes)`.
fn failed_step(error: &str) -> Option<usize> {
    let selector = alloy_primitives::hex::encode(&keccak256("StepFailed(uint256,bytes)")[..4]);
    let at = error.find(&selector)? + selector.len();
    usize::from_str_radix(error.get(at..at + 64)?.trim_start_matches('0'), 16).ok().or(Some(0))
}

fn eth(v: U256) -> f64 {
    u256_to_f64(v, 18)
}

struct Bot<'a> {
    rpc: &'a RpcClient,
    cfg: &'a Config,
    opts: &'a Options,
    venues: Venues,
    market: Market,
    starts: Vec<Start>,
    starts_at: u64,
    priced_at: u64,
    found_at: u64,
    bundles: FlashbotsBundleClient,
    executor: Option<Address>,
    from: Option<Address>,
    /// The flash lender the executor was deployed with.
    morpho: Address,
    /// Cycles whose exact quote failed, keyed by the pool states it was made against. Pools
    /// rarely move between blocks, so this keeps false positives from using up every slot.
    rejected: HashMap<Vec<Leg>, Vec<State>>,
    /// Pool directions whose on-chain price contradicts the local one: (until block, state).
    muted: HashMap<Leg, (u64, State)>,
    /// How often each was muted. A hook that takes quotes but refuses swaps rarely changes its
    /// mind, so in hook mode every mute lasts twice as long as the one before.
    strikes: HashMap<Leg, u32>,
    hooks: Option<Tracker>,
    windows: Windows,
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
        println!(
            "[统计] 区块={} 失败={} 验证通过={} 已提交={} 成交={} 回滚={} 未打包={} | RPC请求={} | 钱包={wallet} ETH | 合约内利润={}",
            s.blocks, s.failed_blocks, s.verified, s.sent, s.mined, s.reverted, s.missed,
            self.rpc.requests_sent(), self.holdings().await
        );
        if self.hooks.is_some() {
            println!("[统计] {}", self.windows.summary());
        }
    }

    /// Profit waiting in the contract, in every token it can be earned in.
    async fn holdings(&self) -> String {
        let Some(executor) = self.executor else { return "-".into() };
        let account = IERC20Meta::balanceOfCall { account: executor }.abi_encode();
        let mut calls = Vec::new();
        for s in &self.starts {
            calls.push((self.market.tokens[s.token].addr, account.clone()));
            calls.push((self.market.tokens[s.token].addr, IERC20Meta::decimalsCall {}.abi_encode()));
        }
        let Ok(r) = self.rpc.multicall3(&calls).await else { return "?".into() };
        let mut out = Vec::new();
        for (s, r) in self.starts.iter().zip(r.chunks(2)) {
            let get = |i: usize| r[i].as_ref().and_then(|b| word(b, 0));
            if let (Some(b), Some(d)) = (get(0), get(1)) {
                if !b.is_zero() {
                    out.push(format!("{:.6} {}", u256_to_f64(b, d.as_limbs()[0] as u8), self.market.tokens[s.token].symbol));
                }
            }
        }
        if out.is_empty() { "0".into() } else { out.join(" + ") }
    }

    /// Everything that would make live trading fail silently, checked once at startup.
    async fn preflight(&self) -> Result<Vec<String>> {
        let mut bad = Vec::new();
        let chain = self.rpc.call("eth_chainId", json!([])).await?;
        if parse_hex_u64(&chain) != Some(self.cfg.chain_id) {
            bad.push(format!("RPC 的链 ID 是 {chain}，和 CHAIN_ID={} 不一致", self.cfg.chain_id));
        }
        bad.extend(wallet_problems(self.cfg, self.from));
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

    /// Which tokens can be borrowed right now, and how much of each.
    async fn refresh_starts(&mut self, block: u64) -> Result<()> {
        let m = &self.market;
        let wanted: Vec<usize> = LOAN_TOKENS.iter().filter_map(|s| m.token(s)).filter(|&t| m.price[t] > 0.0).collect();
        let morpho = self.morpho;
        let calls = wanted
            .iter()
            .map(|&t| (m.tokens[t].addr, IERC20Meta::balanceOfCall { account: morpho }.abi_encode()))
            .collect();
        let held = multicall(self.rpc, calls, "latest", 50).await?;
        let max_loan = u256_to_f64(self.opts.max_loan, 0);
        let mut starts = Vec::new();
        for (t, b) in wanted.into_iter().zip(held) {
            let Some(held) = b.and_then(|b| word(&b, 0)) else { continue };
            let price = m.price[t];
            let cap = (u256_to_f64(held, 0) * 0.99).min(max_loan / price);
            // The builder is paid in ETH, so there must be a way to turn the profit into it.
            if cap * price < 0.05e18 || (t != 0 && convert_fees(m, t).is_empty()) {
                continue;
            }
            starts.push(Start { token: t, cap });
        }
        if starts.is_empty() {
            return Err(anyhow!("Morpho 里没有可以借的币"));
        }
        self.starts = starts;
        self.starts_at = block;
        Ok(())
    }

    /// Reads everything once without a deadline: the first tick load is far larger than any later.
    async fn warm_up(&mut self) -> Result<()> {
        let (number, _) = self.rpc.latest_block_and_base_fee().await?;
        self.ticks = vec![Ticks::default(); self.market.pools.len()];
        self.rejected.clear();
        self.muted.clear();
        self.refresh_starts(number).await?;
        let states = self.market.load_states(self.rpc, &self.venues, "latest").await?;
        refresh_ticks(self.rpc, &self.venues, &self.market, &states, &mut self.ticks, number, TICK_REFRESH_BLOCKS, "latest").await?;
        self.found_at = number;
        self.priced_at = number;
        Ok(())
    }

    async fn rediscover(&mut self) -> Result<()> {
        println!("[更新] 重新查找池子……");
        // Swapped in only when complete, so a failure leaves the working list untouched.
        let keys = hook_keys(self.opts, self.hooks.as_ref());
        self.market = discover(self.rpc, &self.venues, &discover_options(self.opts, &keys, false)).await?;
        self.strikes.clear();
        self.ticks = vec![Ticks::default(); self.market.pools.len()];
        self.rejected.clear();
        self.muted.clear();
        // Token numbers belong to the old list; an empty one is filled again before the next scan.
        self.starts.clear();
        self.starts_at = 0;
        self.warm_up().await?;
        println!("[更新] 池子={}（{}）", self.market.pools.len(), self.market.summary());
        Ok(())
    }

    /// Hook mode, after every scan: reads which pools were created and takes in those that can
    /// already be traded against something else.
    async fn track_hooks(&mut self, head: Head) -> Result<()> {
        let Some(t) = self.hooks.as_mut() else { return Ok(()) };
        for k in t.follow(head.number).await? {
            println!("[新池] {:#x} / {:#x} 费率={} hook={:#x}", k.currency0, k.currency1, k.fee, k.hooks);
        }
        let keys = t.due(head.number);
        if !keys.is_empty() {
            match discover(self.rpc, &self.venues, &discover_options(self.opts, &keys, true)).await {
                Ok(found) => {
                    for i in self.market.absorb(found) {
                        self.ticks.push(Ticks::default());
                        let (m, p) = (&self.market, &self.market.pools[i]);
                        if p.hooked() {
                            println!("[加入] {}/{} [{}] 池子 {:#x}", m.tokens[p.t0].symbol, m.tokens[p.t1].symbol, p.label, p.addr);
                        }
                    }
                    for p in self.market.pools.iter().filter(|p| p.hooked()) {
                        t.settled(p.id);
                    }
                }
                Err(e) => eprintln!("[warn] 检查新池子失败，稍后再试: {e:#}"),
            }
        }
        self.close_windows(head.number);
        Ok(())
    }

    fn close_windows(&mut self, block: u64) {
        for w in self.windows.close(block) {
            println!("[机会结束] 持续 {} 个区块，最高净利 {:.6} ETH | {}", w["blocks"], w["best_net_eth"].as_f64().unwrap_or(0.0), w["path"].as_str().unwrap_or("?"));
            append_log(self.cfg, "hook_windows.jsonl", &w);
        }
    }

    fn mute(&mut self, leg: Leg, why: &str, head: u64, states: &[Option<State>]) {
        let Some(st) = states[leg.pool] else { return };
        let strikes = self.strikes.entry(leg).or_default();
        let blocks = if self.opts.hooks.is_some() { MUTE_BLOCKS << (*strikes).min(6) } else { MUTE_BLOCKS };
        *strikes += 1;
        let m = &self.market;
        println!(
            "[停用] {} -[{}]-> {} 池子 {:#x}：{why}，{blocks} 个区块内或池子变化前不用",
            m.tokens[token_in(m, leg)].symbol,
            m.pools[leg.pool].label,
            m.tokens[token_out(m, leg)].symbol,
            m.pools[leg.pool].addr
        );
        self.muted.insert(leg, (head + blocks, st));
        self.ticks[leg.pool] = Ticks::default(); // read its liquidity again next block
        self.market.forget_ladder(leg.pool);
    }

    async fn on_block(&mut self, head: Head) -> Result<()> {
        let started = Instant::now();
        let requests = self.rpc.requests_sent();
        self.report_pending(head.number).await;
        if u256_to_f64(head.base_fee, 9) > self.cfg.max_gas_price_gwei {
            println!("[跳过] block={} baseFee 超过 MAX_GAS_PRICE_GWEI", head.number);
            return Ok(());
        }
        let tag = format!("0x{:x}", head.number);
        if head.number >= self.starts_at + LOAN_REFRESH_BLOCKS {
            self.refresh_starts(head.number).await?;
        }
        let states = self.market.load_states(self.rpc, &self.venues, &tag).await?;
        if head.number >= self.priced_at + LOAN_REFRESH_BLOCKS {
            self.market.refresh_prices(&states);
            self.priced_at = head.number;
        }
        self.market.refresh_ladders(self.rpc, &self.venues, &states, &tag).await?;
        // The base fee can rise by at most 1/8 in the block we target.
        let gas_price = head.base_fee * U256::from(9u64) / U256::from(8u64) + U256::from(1u64);
        refresh_ticks(self.rpc, &self.venues, &self.market, &states, &mut self.ticks, head.number, TICK_REFRESH_BLOCKS, &tag)
            .await?;

        let gas_f = u256_to_f64(gas_price, 0);
        let keep_f = u256_to_f64(self.opts.min_keep_wei, 0);
        // An interest-bearing or sampled pool looks different every block, so its mute only expires.
        self.muted.retain(|l, (until, st)| {
            head.number < *until && (self.market.pools[l.pool].alt().is_some() || states[l.pool] == Some(*st))
        });
        let (market, ticks, starts) = (&self.market, &self.ticks, &self.starts);
        let adj = edges(market, &states, &self.muted);
        let (mut ranked, total) = rank(market, &adj, starts, self.opts.max_hops, gas_f, keep_f, self.opts.hooks.is_some());
        let part = ranked.len().div_ceil(std::thread::available_parallelism().map_or(1, |n| n.get().min(4))).max(64);
        std::thread::scope(|scope| {
            for chunk in ranked.chunks_mut(part) {
                scope.spawn(|| {
                    for c in chunk {
                        let cap = starts.iter().find(|s| s.token == c.start).map_or(0.0, |s| s.cap);
                        refine(market, c, &states, ticks, cap, gas_f);
                    }
                });
            }
        });
        ranked.sort_by(|a, b| b.est_net.total_cmp(&a.est_net));
        let closest = ranked.first().map_or("-".to_string(), |c| {
            format!("{:+.6} ETH {}", c.est_net / 1e18, describe(market, &c.legs))
        });
        ranked.retain(|c| c.est_net > keep_f);
        let real = ranked.len();
        // One mispriced pool can put thousands of false cycles on top. Such a pool is muted as soon
        // as the chain disagrees with it, and the freed places go to the next cycles right away.
        let mut fresh: Vec<Candidate> = Vec::new();
        let mut quotes: Vec<Quote> = Vec::new();
        for _ in 0..VERIFY_ROUNDS {
            let batch: Vec<Candidate> = ranked
                .iter()
                .filter(|c| !c.legs.iter().any(|l| self.muted.contains_key(l)))
                .filter(|c| !fresh.iter().any(|f| f.legs == c.legs))
                .filter(|c| self.rejected.get(&c.legs) != Some(&self.fingerprint(&c.legs, &states)))
                .take(self.opts.top_k)
                .cloned()
                .collect();
            if batch.is_empty() {
                break;
            }
            let (found, bad) =
                exact_quotes(self.rpc, &self.venues, &self.market, &states, &self.ticks, &batch, &self.starts, &tag).await?;
            fresh.extend(batch);
            quotes.extend(found);
            if bad.is_empty() {
                break;
            }
            for (leg, why) in bad {
                self.mute(leg, why, head.number, &states);
            }
        }

        // Best size of each cycle, by exact gross profit minus ranking gas.
        let mut best: HashMap<Vec<Leg>, (f64, Quote)> = HashMap::new();
        for q in quotes {
            let gain = u256_to_f64(q.amounts[q.amounts.len() - 1], 0) - u256_to_f64(q.amounts[0], 0);
            let net = gain * self.market.price[q.start] / 1e18
                - rank_gas(&self.market, q.start, &q.legs) as f64 * eth(gas_price);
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
            "[{}] block={} baseFee={:.4}gwei 初筛={total} 精算有利润={real} 链上验证={} 耗时={}ms {}次请求 | 最好的路线: {closest}",
            Local::now().format("%H:%M:%S"),
            head.number,
            u256_to_f64(head.base_fee, 9),
            fresh.len(),
            started.elapsed().as_millis(),
            self.rpc.requests_sent() - requests,
        );
        if let Some((n, q)) = good.first() {
            println!("  [链上报价] 净利={n:+.6} ETH {}", describe(&self.market, &q.legs));
        }
        for (net, q) in good.into_iter().filter(|(n, _)| *n > keep).take(6) {
            if self.outdated(head) {
                println!("[跳过] 已经有新区块，放弃 block={} 的机会", head.number);
                break;
            }
            // The attempt before this one may have shown that a pool they share does not work.
            if q.legs.iter().any(|l| self.muted.contains_key(l)) {
                continue;
            }
            if self.try_execute(head, gas_price, net, &q, &states).await? {
                if self.opts.hooks.is_some() {
                    self.windows.seen(describe(&self.market, &q.legs), head.number, net);
                    if self.cfg.dry_run {
                        continue; // nothing is sent, so measure the others too
                    }
                }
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

    /// Splits the profit for a gas cost and builds the transaction data.
    /// Returns (data, bribe in wei, profit kept in wei), or `None` when it is not worth it.
    async fn plan(&self, q: &Quote, steps: &[CallStep], gas_cost: U256, target: u64, probe: bool) -> Result<Option<(Vec<u8>, U256, U256)>> {
        let keep = self.opts.min_keep_wei;
        let token = self.market.tokens[q.start].addr;
        let price = self.market.price[q.start];
        let gross_wei = if q.start == 0 { q.gross() } else { f64_to_u256(u256_to_f64(q.gross(), 0) * price) };
        let Some((bribe, floor)) = split_profit(gross_wei, gas_cost, keep, self.opts.bribe_ratio) else { return Ok(None) };
        if bribe.is_zero() {
            return Ok(None);
        }
        let mut steps = steps.to_vec();
        if q.start == 0 {
            let floor = if probe { U256::ZERO } else { floor };
            return Ok(Some((encode_plan(token, steps, q.amounts[0], floor, bribe, target), bribe, gross_wei - gas_cost - bribe)));
        }
        // Sell just enough of the profit for the bribe; the rest stays in the loan token.
        let sell = f64_to_u256(u256_to_f64(bribe, 0) / price);
        let Some((fee, got)) = self.convert(q.start, sell).await? else { return Ok(None) };
        // The price can slip a little before our block; what is not used stays in the contract.
        let bribe = got - got / U256::from(500u64);
        steps.extend(convert_steps(&self.venues, token, fee, sell, bribe, self.executor.unwrap_or_default()));
        let min_profit = if probe { U256::ZERO } else { f64_to_u256(u256_to_f64(gas_cost + keep, 0) / price) };
        if q.gross() < sell + min_profit {
            return Ok(None);
        }
        let kept = f64_to_u256(u256_to_f64(q.gross() - sell, 0) * price).saturating_sub(gas_cost);
        Ok(Some((encode_plan(token, steps, q.amounts[0], min_profit, bribe, target), bribe, kept)))
    }

    /// Best (fee tier, ETH received) for selling an amount on Uniswap V3.
    async fn convert(&self, token: usize, amount: U256) -> Result<Option<(u32, U256)>> {
        let fees = convert_fees(&self.market, token);
        let addr = self.market.tokens[token].addr;
        let calls: Vec<_> = fees.iter().map(|f| convert_quote(&self.venues, addr, *f, amount)).collect();
        let r = self.rpc.multicall3(&calls).await?;
        let got = fees.into_iter().zip(r).filter_map(|(f, r)| Some((f, word(&r?, 0)?)));
        Ok(got.max_by_key(|g| g.1).filter(|g| g.1 > U256::from(1000u64)))
    }

    /// Returns true once a transaction has been simulated successfully (and sent, when live).
    async fn try_execute(&mut self, head: Head, gas_price: U256, net: f64, q: &Quote, states: &[Option<State>]) -> Result<bool> {
        let target = head.number + 1;
        let price = self.market.price[q.start] / 1e18;
        println!(
            "[发现机会] {} | 借入={:.4} ETH等值 毛利={:.6} 估算净利={net:.6} ETH",
            describe(&self.market, &q.legs),
            u256_to_f64(q.amounts[0], 0) * price,
            u256_to_f64(q.gross(), 0) * price
        );
        let (Some(executor), Some(from)) = (self.executor, self.from) else {
            println!("  [模拟] 跳过：需要 ARB_EXECUTOR_CONTRACT_ADDRESS 和 EXECUTOR_ADDRESS（或 --from）");
            return Ok(false);
        };
        let (steps, leg_of) = self.market.steps(&self.venues, executor, &q.legs, &q.amounts);

        // The probe already pays a bribe, so the estimate covers everything the real one does.
        let guess = U256::from(rank_gas(&self.market, q.start, &q.legs) / 2) * gas_price;
        let Some((probe, ..)) = self.plan(q, &steps, guess, target, true).await? else {
            println!("  [跳过] 利润不够付 Gas 和 builder");
            return Ok(false);
        };
        let gas = match self.rpc.estimate_gas(Some(from), executor, &probe).await {
            Ok(g) => g,
            Err(e) => {
                let text = format!("{e:#}");
                let step = failed_step(&text);
                println!("  [模拟] 回滚，放弃（未上链）: {}", text.chars().take(300).collect::<String>());
                // The quote was exact, so a failing swap means the venue refuses it: stop trying.
                if let (Some(&leg), false) = (step.and_then(|s| leg_of.get(s)), self.outdated(head)) {
                    self.mute(q.legs[leg], "报价可以但实际兑换会失败", head.number, states);
                }
                return Ok(false);
            }
        };
        let gas_limit = gas + gas / 5 + 30_000;
        // An unknown hook can burn more gas in the block than in the simulation, up to the limit.
        // Charging the whole limit keeps every mined trade above the minimum profit even then.
        let billed = if self.opts.hooks.is_some() { gas_limit } else { gas };
        let gas_cost = U256::from(billed) * gas_price;
        let Some((data, bribe, kept)) = self.plan(q, &steps, gas_cost, target, false).await? else {
            println!("  [模拟] 实测 gas={gas}（{:.6} ETH），利润不够，放弃", eth(gas_cost));
            return Ok(false);
        };
        let ret = match self.rpc.eth_call_raw_at(Some(from), executor, &data, "latest", Some(gas_limit)).await {
            Ok(b) => b,
            Err(e) => {
                println!("  [模拟] 最终交易回滚，放弃（未上链）: {e:#}");
                return Ok(false);
            }
        };
        let left = u256_to_f64(ret.get(..32).map(U256::from_be_slice).unwrap_or_default(), 0) * price;
        println!(
            "  [模拟] ✅ 通过 合约收到={left:.6} gas={gas} Gas费≤{:.6} 贿赂={:.6} 到手≥{:.6} ETH",
            eth(gas_cost),
            eth(bribe),
            eth(kept)
        );
        self.stats.verified += 1;
        self.record(target, q, gas_cost, bribe, kept);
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
    fn record(&self, target: u64, q: &Quote, gas_cost: U256, bribe: U256, kept: U256) {
        let price = self.market.price[q.start] / 1e18;
        let line = json!({
            "time": Local::now().to_rfc3339(),
            "target_block": target,
            "path": describe(&self.market, &q.legs),
            "loan_token": self.market.tokens[q.start].symbol,
            "loan_eth": u256_to_f64(q.amounts[0], 0) * price,
            "gross_eth": u256_to_f64(q.gross(), 0) * price,
            "gas_eth": eth(gas_cost),
            "bribe_eth": eth(bribe),
            "net_eth": eth(kept),
            "dry_run": self.cfg.dry_run,
        });
        append_log(self.cfg, if self.opts.hooks.is_some() { "hook_opps.jsonl" } else { "cycle_opps.jsonl" }, &line);
    }
}

fn append_log(cfg: &Config, file: &str, line: &serde_json::Value) {
    let dir = cfg.base_dir.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(file)) {
        let _ = writeln!(f, "{line}");
    }
}

/// Fee tiers of the Uniswap V3 pools between a token and WETH.
fn convert_fees(m: &Market, token: usize) -> Vec<u32> {
    m.pools
        .iter()
        .filter(|p| p.kind == Kind::V3(0) && p.t0.min(p.t1) == 0 && p.t0.max(p.t1) == token)
        .map(|p| p.fee)
        .collect()
}

fn hook_keys(o: &Options, t: Option<&Tracker>) -> Vec<PoolKey> {
    t.zip(o.hooks.as_ref()).map_or(Vec::new(), |(t, h)| t.keys(h.max_tokens))
}

fn discover_options<'a>(o: &'a Options, keys: &'a [PoolKey], quick: bool) -> DiscoverOptions<'a> {
    DiscoverOptions {
        tokens_file: o.tokens_file.as_deref(),
        long_tail: o.long_tail,
        min_depth_eth: o.min_depth_eth,
        max_pools: o.max_pools,
        skip: &o.skip_venues,
        hooks: o.hooks.as_ref().map(|_| HookScope { keys, quick }),
    }
}

pub async fn run(rpc: &RpcClient, cfg: &Config, opts: &Options) -> Result<()> {
    let parse = |s: &str| Address::from_str(s.trim()).ok();
    let from = opts.sim_from.or_else(|| parse(&cfg.executor_address)).or_else(|| {
        cfg.executor_private_key.parse::<PrivateKeySigner>().ok().map(|s| s.address())
    });
    let venues = Venues::load()?;
    let mut hooks = None;
    if let Some(h) = &opts.hooks {
        // History comes from the log node liq-bot uses too: it takes far larger ranges.
        let history = RpcClient::new(cfg.log_rpc_url.clone())?;
        let mut t = Tracker::load(
            rpc.clone(), Some((history, cfg.log_chunk_blocks)), venues.v4_manager(), cfg.base_dir.join("logs").join("hook_pools.json"),
        );
        let head = rpc.block_number().await?;
        println!("正在读取最近 {} 个区块里新建的 V4 池子（只有第一次慢，之后接着读）……", h.lookback);
        t.backfill(head, h.lookback).await?;
        let (all, hooked) = t.counts();
        println!("V4 池子 {all} 个，其中带 hook 的 {hooked} 个");
        hooks = Some(t);
    }
    println!("正在查找所有交易场所的池子，大约需要一分钟……");
    let keys = hook_keys(opts, hooks.as_ref());
    let market = discover(rpc, &venues, &discover_options(opts, &keys, false)).await?;
    if opts.hooks.is_some() {
        println!("能和别的池子组成循环的 hook 池：{} 个", market.pools.iter().filter(|p| p.hooked()).count());
    }
    println!(
        "{}启动 | 模式={} | 代币={} 池子={} | 最多 {} 跳 | 最低保留 {:.6} ETH | 贿赂比例 {:.0}%",
        if opts.hooks.is_some() { "V4 hook 池套利" } else { "多跳套利" },
        if cfg.dry_run { "DRY_RUN(仅模拟)" } else { "LIVE(实盘)" },
        market.pools.iter().flat_map(|p| [p.t0, p.t1]).collect::<HashSet<_>>().len(),
        market.pools.len(),
        opts.max_hops,
        eth(opts.min_keep_wei),
        opts.bribe_ratio.clamp(0.0, 0.95) * 100.0
    );
    println!("交易场所：{}", market.summary());
    let mut bot = Bot {
        rpc,
        cfg,
        opts,
        venues,
        market,
        starts: Vec::new(),
        starts_at: 0,
        priced_at: 0,
        found_at: 0,
        morpho: MORPHO_BLUE,
        bundles: FlashbotsBundleClient::new(cfg)?,
        executor: parse(&cfg.arb_executor_contract_address),
        from,
        rejected: HashMap::new(),
        muted: HashMap::new(),
        strikes: HashMap::new(),
        hooks,
        windows: Windows::default(),
        ticks: Vec::new(),
        pending: Vec::new(),
        heads: None,
        stats: Stats::default(),
    };
    if let Some(executor) = bot.executor {
        let r = rpc.multicall3(&[(executor, IAtomicArbExecutor::morphoCall {}.abi_encode())]).await?;
        if let Some(w) = r[0].as_ref().and_then(|b| word(b, 0)) {
            bot.morpho = Address::from_word(w.into());
        }
    }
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
        match single_instance(cfg, bot.from) {
            Ok(l) => _lock = Some(l),
            Err(e) => {
                println!("{e:#}，程序退出。");
                std::process::exit(EXIT_NEEDS_ATTENTION);
            }
        }
    }
    bot.warm_up().await?;
    println!("可以借来起步的币：{}", bot.starts.iter().map(|s| bot.market.tokens[s.token].symbol.as_str()).collect::<Vec<_>>().join("、"));
    if opts.once {
        let (number, base_fee) = rpc.latest_block_and_base_fee().await?;
        return bot.on_block(Head { number, base_fee }).await;
    }
    let (tx, mut rx) = watch::channel(Head::default());
    bot.heads = Some(rx.clone());
    let follower = tokio::spawn(follow_heads(rpc.clone(), cfg.rpc_wss_url.clone(), tx));
    // One listener for the whole run: a fresh one per loop would miss a Ctrl-C during a scan.
    let mut stop = tokio::spawn(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            changed = rx.changed() => {
                changed.context("head follower stopped")?;
                let mut head = *rx.borrow_and_update();
                if head.number >= bot.found_at + REDISCOVER_BLOCKS {
                    if let Err(e) = bot.rediscover().await {
                        // The old list is still good; try again in an hour.
                        eprintln!("[warn] 重新查找池子失败，继续用原来的: {e:#}");
                        bot.found_at = head.number + 300 - REDISCOVER_BLOCKS;
                    }
                    head = *rx.borrow_and_update();
                }
                bot.stats.blocks += 1;
                let scan = async {
                    let scanned = tokio::time::timeout(BLOCK_TIMEOUT, bot.on_block(head)).await;
                    // Looking for pools comes second, so it never delays a trade.
                    if let Err(e) = tokio::time::timeout(BLOCK_TIMEOUT, bot.track_hooks(head)).await.unwrap_or_else(|_| Err(anyhow!("超时"))) {
                        eprintln!("[warn] 读取新池子失败，下个区块再试: {e:#}");
                    }
                    scanned
                };
                let result = tokio::select! {
                    r = scan => r.unwrap_or_else(|_| Err(anyhow!("扫描超时，跳过这个区块"))),
                    _ = &mut stop => {
                        println!("\nStopped by user.");
                        bot.close_windows(u64::MAX);
                        bot.summary().await;
                        follower.abort();
                        return Ok(());
                    }
                };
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
            _ = &mut stop => {
                println!("\nStopped by user.");
                bot.close_windows(u64::MAX);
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
    use crate::cycle_venues::Pool;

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

    fn pool(kind: Kind, n: u8, t0: usize, t1: usize) -> Pool {
        Pool {
            label: if kind == Kind::V2 { "v2" } else { "v3-500" }.into(),
            kind, addr: Address::with_last_byte(n), id: Default::default(), key: None, fee: 3000, spacing: 10, t0, t1,
        }
    }

    fn state(a: U256, b: U256, fee: u32) -> Option<State> {
        Some(State { a, b, tick: 0, fee: [fee; 2] })
    }

    #[test]
    fn v3_virtual_reserves_reproduce_the_spot_price() {
        let m = Market::for_test(&["WETH", "A"], vec![pool(Kind::V3(0), 1, 0, 1)]);
        // sqrtP = 2 -> price 4 token1 per token0
        let st = state(U256::from(2u64) << 96, e18(1_000_000), 500).unwrap();
        let a = |zero_for_one| leg_curve(&m, &st, Leg { pool: 0, zero_for_one }).unwrap().a;
        assert!((a(true) - 4.0 * 0.9995).abs() < 1e-9);
        assert!((a(false) - 0.25 * 0.9995).abs() < 1e-9);
    }

    #[test]
    fn tick_walk_uses_changing_liquidity_and_stops_at_the_loaded_range() {
        // Price 1, L = 1e6 inside [0.99, 1.01], 1e5 outside it.
        let t = Ticks { ticks: vec![(-200, 0.99, 9e5), (200, 1.01, -9e5)], lo: 0.5, hi: 2.0, loaded_at: 0 };
        let st = state(U256::from(1u64) << 96, U256::from(1_000_000u64), 0).unwrap();
        // Small swaps match the constant-product formula in both directions.
        for zfo in [true, false] {
            let x = 5_000.0;
            assert!((tick_walk(&st, &t, x, zfo) - x * 1e6 / (1e6 + x)).abs() < 1e-6);
        }
        // To 1.01 costs 1e4; the remaining 1e4 moves the price by 0.1 at a tenth of the liquidity.
        let want = 1e6 * (1.0 - 1.0 / 1.01) + 1e5 * (1.0 / 1.01 - 1.0 / 1.11);
        assert!((tick_walk(&st, &t, 2e4, false) - want).abs() < 1e-6);
        let want = 1e6 * 0.01 + 1e5 * (0.99 - 1.0 / (1.0 / 0.99 + 0.1));
        let to_tick = 1e6 * (1.0 / 0.99 - 1.0);
        assert!((tick_walk(&st, &t, to_tick + 1e4, true) - want).abs() < 1e-6);
        // Beyond the loaded range extra input earns nothing.
        assert_eq!(tick_walk(&st, &t, 1e9, false), tick_walk(&st, &t, 1e12, false));
        for zfo in [true, false] {
            assert_eq!(tick_walk(&st, &Ticks::default(), 1e3, zfo), 0.0);
        }
    }

    #[test]
    fn a_price_resting_on_a_tick_does_not_cross_it_twice() {
        // The price came down through 1.0 and stopped there: the pool's tick is already -1 and its
        // liquidity already includes the position that ends at tick 0.
        let t = Ticks { ticks: vec![(-10, 0.9, 1e6), (0, 1.0, -1e6)], lo: 0.5, hi: 2.0, loaded_at: 0 };
        let st = State { a: U256::from(1u64) << 96, b: U256::from(1_000_000u64), tick: -1, fee: [0; 2] };
        let x = 1_000.0;
        assert!((tick_walk(&st, &t, x, true) - x * 1e6 / (1e6 + x)).abs() < 1e-6);
        // Upwards that position ends at once and there is nothing left to buy.
        assert_eq!(tick_walk(&st, &t, x, false), 0.0);
    }

    const ALL: &[&str] = &["WETH", "A", "B"];

    /// The B/WETH pool overpays by 5%, so only W->A->B->W is profitable.
    fn triangle() -> (Market, Vec<Option<State>>) {
        let m = Market::for_test(ALL, vec![pool(Kind::V2, 11, 0, 1), pool(Kind::V2, 12, 1, 2), pool(Kind::V2, 13, 0, 2)]);
        let s = vec![
            state(e18(1000), e18(1000), 3000),
            state(e18(1000), e18(1000), 3000),
            state(e18(1050), e18(1000), 3000),
        ];
        (m, s)
    }

    fn search(m: &Market, s: &[Option<State>], starts: &[usize], hops: usize, gas: f64) -> Vec<Candidate> {
        let starts: Vec<Start> = starts.iter().map(|&token| Start { token, cap: 1e30 }).collect();
        rank(m, &edges(m, s, &HashMap::new()), &starts, hops, gas, 0.0, false).0
    }

    #[test]
    fn ranks_only_the_profitable_direction_and_respects_max_hops() {
        let (m, s) = triangle();
        let r = search(&m, &s, &[0], 4, 0.0);
        assert_eq!(r.len(), 1);
        assert_eq!(describe(&m, &r[0].legs), "WETH -[v2]-> A -[v2]-> B -[v2]-> WETH");
        assert!(search(&m, &s, &[0], 2, 0.0).is_empty());
        assert!(search(&m, &s, &[0], 4, 1e15).is_empty()); // gas larger than the profit
    }

    #[test]
    fn a_cycle_is_searched_once_and_one_without_weth_is_not_missed() {
        let (m, s) = triangle();
        assert_eq!(search(&m, &s, &[0, 1, 2], 4, 0.0).len(), 1, "the same cycle from another start");
        // A and B trade against each other in two pools that disagree; WETH plays no part.
        let m = Market::for_test(ALL, vec![pool(Kind::V2, 21, 1, 2), pool(Kind::V2, 22, 1, 2)]);
        let s = vec![state(e18(1000), e18(1000), 3000), state(e18(1000), e18(1050), 3000)];
        assert!(search(&m, &s, &[0], 4, 0.0).is_empty());
        assert_eq!(search(&m, &s, &[0, 1, 2], 4, 0.0).len(), 1);
    }

    #[test]
    fn missing_pool_state_disables_the_pool() {
        let (m, mut s) = triangle();
        s[1] = None;
        assert!(search(&m, &s, &[0], 4, 0.0).is_empty());
    }

    #[test]
    fn pruned_search_finds_what_an_exhaustive_one_finds() {
        // A small deterministic market with many pools per pair.
        let names = ["WETH", "A", "B", "C", "D"];
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        let (mut pools, mut states) = (Vec::new(), Vec::new());
        for i in 0..5 {
            for j in i + 1..5 {
                for _ in 0..3 {
                    pools.push(pool(Kind::V2, pools.len() as u8, i, j));
                    states.push(state(f64_to_u256(1e21 * (1.0 + 0.02 * next())), f64_to_u256(1e21 * (1.0 + 0.02 * next())), 3000));
                }
            }
        }
        let m = Market::for_test(&names, pools);
        let adj = edges(&m, &states, &HashMap::new());
        fn all(adj: &[Vec<Edge>], at: usize, c: Curve, path: &mut Vec<Leg>, seen: &mut Vec<usize>, n: &mut usize) {
            for e in &adj[at] {
                if path.len() >= 4 || path.iter().any(|l| l.pool == e.leg.pool) || (e.to != 0 && seen.contains(&e.to)) {
                    continue;
                }
                let next = c.then(e.curve);
                if e.to == 0 {
                    *n += next.best(1e30).is_some() as usize;
                    continue;
                }
                path.push(e.leg);
                seen.push(e.to);
                all(adj, e.to, next, path, seen, n);
                seen.pop();
                path.pop();
            }
        }
        let mut n = 0;
        all(&adj, 0, Curve::IDENTITY, &mut Vec::new(), &mut Vec::new(), &mut n);
        assert!(n > 50, "{n}");
        assert_eq!(search(&m, &states, &[0], 4, 0.0).len(), n);
    }

    /// Mainnet-sized market: `cargo test --release bench_ -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_search() {
        let mut seed = 11u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        let names: Vec<String> = (0..230).map(|i| format!("T{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (mut pools, mut states) = (Vec::new(), Vec::new());
        let mut add = |i: usize, j: usize, skew: f64, pools: &mut Vec<Pool>| {
            pools.push(pool(Kind::V2, 1, i, j));
            let depth = 1e19 * 10f64.powf(3.0 * next());
            states.push(state(f64_to_u256(depth), f64_to_u256(depth * skew * (1.0 + 0.004 * next())), 500));
        };
        for i in 0..48 {
            for j in i + 1..48 {
                let n = if i < 4 { 7 } else if (i + j) % 6 == 0 { 2 } else { 0 };
                (0..n).for_each(|_| add(i, j, 1.0, &mut pools));
            }
        }
        for t in 48..230 {
            (0..3).for_each(|h| add(h, t, 1.0, &mut pools));
        }
        // Three dead pools with absurd prices.
        [(1, 9), (12, 30), (2, 77)].iter().for_each(|&(i, j)| add(i, j, 50.0, &mut pools));
        let m = Market::for_test(&names, pools);
        let starts: Vec<Start> = (0..8).map(|token| Start { token, cap: 2e20 }).collect();
        for hops in [3, 4] {
            let t = Instant::now();
            let adj = edges(&m, &states, &HashMap::new());
            let (r, total) = rank(&m, &adj, &starts, hops, 1e8, 3e13, false);
            println!("pools={} hops={hops} found={total} kept={} {:?}", m.pools.len(), r.len(), t.elapsed());
        }
    }

    #[test]
    fn reads_the_failing_step_out_of_an_error() {
        let sel = alloy_primitives::hex::encode(&keccak256("StepFailed(uint256,bytes)")[..4]);
        let msg = format!("execution reverted: 0x{sel}{:064x}{:064x}", 3, 64);
        assert_eq!(failed_step(&msg), Some(3));
        assert_eq!(failed_step(&format!("0x{sel}{:064x}", 0)), Some(0));
        assert_eq!(failed_step("execution reverted"), None);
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
