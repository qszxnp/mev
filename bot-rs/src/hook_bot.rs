//! Finds new Uniswap V4 pools that carry a hook, for `cycle_bot` running in hook mode.
//!
//! The pool manager emits `Initialize` for every pool, with its complete key, so nothing depends
//! on a token list or an indexer. Most new pools hold a token nobody else trades yet, or have no
//! liquidity in their first blocks: a new pool is therefore looked at again a few times.
//! What was read is kept in a file, so a restart does not read days of blocks again.

use crate::cycle_venues::{v4_id, PoolKey};
use crate::rpc::{parse_hex_bytes, parse_hex_u64, RpcClient};
use alloy_primitives::{address, Address, B256};
use alloy_sol_types::{sol, SolEvent};
use anyhow::{anyhow, Context, Result};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

sol! {
    event Initialize(bytes32 indexed id, address indexed currency0, address indexed currency1, uint24 fee, int24 tickSpacing, address hooks, uint160 sqrtPriceX96, int24 tick);
}

/// Blocks after its creation at which a pool is examined. Liquidity often arrives later, and so
/// does the second pool of a new token.
const LOOK_AGAIN: [u64; 6] = [0, 3, 10, 40, 150, 600];
/// Blocks read again on every scan: a node can announce a block before its logs are searchable.
const OVERLAP: u64 = 4;
/// Alchemy's free plan answers at most ten blocks per request.
const MIN_SPAN: u64 = 10;
/// Every other token of a new pool counts as unknown; these are what everything trades against.
const HUBS: [Address; 4] = [
    Address::ZERO,
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
    address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
];

#[derive(Clone, Debug)]
pub struct Options {
    /// Blocks of history to read at the first start.
    pub lookback: u64,
    /// Unknown tokens examined at most, newest first.
    pub max_tokens: usize,
}

struct Waiting {
    id: B256,
    created: u64,
    stage: usize,
}

pub struct Tracker {
    /// Reads new blocks; also history when `history` cannot.
    rpc: RpcClient,
    history: Option<RpcClient>,
    manager: Address,
    file: PathBuf,
    /// Every pool created in the blocks read so far, without a hook too: a new token's second
    /// pool is often a plain one with an unusual fee.
    pools: HashMap<B256, (PoolKey, u64)>,
    /// Blocks `lo..hi` have been read.
    lo: u64,
    hi: u64,
    span: u64,
    waiting: Vec<Waiting>,
    saved: Instant,
}

impl Tracker {
    pub fn load(rpc: RpcClient, history: Option<(RpcClient, u64)>, manager: Address, file: PathBuf) -> Tracker {
        let span = history.as_ref().map_or(2_000, |h| h.1.max(MIN_SPAN));
        let mut t = Tracker {
            rpc, history: history.map(|h| h.0), manager, file, pools: HashMap::new(), lo: 0, hi: 0, span, waiting: Vec::new(), saved: Instant::now(),
        };
        let text = std::fs::read_to_string(&t.file).unwrap_or_default();
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return t };
        // Written for another deployment, e.g. a local test chain.
        if v["manager"].as_str() != Some(&format!("{manager:#x}")) {
            return t;
        }
        for p in v["pools"].as_array().into_iter().flatten() {
            if let Some((key, block)) = from_json(p) {
                t.pools.insert(v4_id(&key), (key, block));
            }
        }
        t.lo = v["lo"].as_u64().unwrap_or(0);
        t.hi = v["hi"].as_u64().unwrap_or(0);
        t
    }

    fn save(&mut self) {
        self.saved = Instant::now();
        let pools: Vec<Value> = self.pools.values().map(|(k, b)| to_json(k, *b)).collect();
        let body = json!({ "manager": format!("{:#x}", self.manager), "lo": self.lo, "hi": self.hi, "pools": pools });
        let tmp = self.file.with_extension("tmp");
        let written = self.file.parent().map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, body.to_string()))
            .and_then(|_| std::fs::rename(&tmp, &self.file));
        if let Err(e) = written {
            eprintln!("[warn] 保存 hook 池缓存失败: {e}");
        }
    }

    /// (all pools read, those with a hook)
    pub fn counts(&self) -> (usize, usize) {
        (self.pools.len(), self.pools.values().filter(|p| !p.0.hooks.is_zero()).count())
    }

    /// Reads history back to `lookback` blocks before `head`, newest first after catching up.
    pub async fn backfill(&mut self, head: u64, lookback: u64) -> Result<()> {
        let oldest = head.saturating_sub(lookback);
        if self.hi > head + 1 || self.hi <= oldest {
            (self.lo, self.hi) = (head + 1, head + 1);
        }
        let total = (head + 1 - self.hi) + self.lo.saturating_sub(oldest);
        let (mut done, mut failures, mut said) = (0, 0, Instant::now());
        loop {
            // A few requests at a time; the client keeps to the provider's rate.
            let up = self.hi <= head;
            if !up && self.lo <= oldest {
                break;
            }
            let mut ranges = Vec::new();
            for i in 0..6 {
                let (from, to) = if up {
                    let from = self.hi + i * self.span;
                    (from, (from + self.span - 1).min(head))
                } else {
                    let end = self.lo.saturating_sub(i * self.span);
                    (end.saturating_sub(self.span).max(oldest), end.saturating_sub(1))
                };
                if from > to || to < oldest {
                    break;
                }
                ranges.push((from, to));
            }
            let this = &*self;
            let node = this.history.as_ref().unwrap_or(&this.rpc);
            let res: Vec<_> = stream::iter(ranges)
                .map(|(from, to)| async move { (from, to, this.logs(node, from, to).await) })
                .buffered(6)
                .collect()
                .await;
            for (from, to, r) in res {
                match r {
                    Ok(found) => {
                        for (key, block) in found {
                            self.pools.entry(v4_id(&key)).or_insert((key, block));
                        }
                        done += to - from + 1;
                        failures = 0;
                        if up { self.hi = to + 1 } else { self.lo = from }
                    }
                    Err(e) => {
                        failures += 1;
                        if self.span > MIN_SPAN {
                            self.span = (self.span / 4).max(MIN_SPAN);
                        } else if failures >= 5 && self.history.is_some() {
                            eprintln!("[warn] LOG_RPC_URL 读不了历史记录，改用 RPC_HTTP_URL: {e:#}");
                            (self.history, self.span, failures) = (None, 2_000, 0);
                        } else if failures >= 5 {
                            self.save();
                            return Err(e.context("读取历史建池事件失败（已读的部分已保存，重新启动会接着读）"));
                        } else {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        break; // the later ranges would leave a hole
                    }
                }
            }
            if said.elapsed() > Duration::from_secs(5) {
                said = Instant::now();
                let (all, hooked) = self.counts();
                println!("  读取建池记录 {done}/{total} 个区块，每次 {} 个 | V4 池 {all}，带 hook {hooked}", self.span);
                if self.saved.elapsed() > Duration::from_secs(30) {
                    self.save();
                }
            }
        }
        self.save();
        Ok(())
    }

    async fn logs(&self, node: &RpcClient, from: u64, to: u64) -> Result<Vec<(PoolKey, u64)>> {
        let filter = json!([{
            "address": format!("{:#x}", self.manager),
            "topics": [format!("{:#x}", Initialize::SIGNATURE_HASH)],
            "fromBlock": format!("0x{from:x}"),
            "toBlock": format!("0x{to:x}"),
        }]);
        let v = node.call("eth_getLogs", filter).await?;
        let list = v.as_array().context("invalid eth_getLogs payload")?;
        list.iter().map(|l| decode(l).ok_or_else(|| anyhow!("invalid Initialize log: {l}"))).collect()
    }

    /// Reads the newest blocks. Returns the pools with a hook that were not known before.
    pub async fn follow(&mut self, head: u64) -> Result<Vec<PoolKey>> {
        let mut fresh = Vec::new();
        let mut from = self.hi.saturating_sub(OVERLAP).max(self.lo);
        while from <= head {
            let to = (from + MIN_SPAN - 1).min(head);
            for (key, block) in self.logs(&self.rpc, from, to).await? {
                let id = v4_id(&key);
                if self.pools.contains_key(&id) {
                    continue;
                }
                let hooked = !key.hooks.is_zero();
                // A plain pool matters when it gives a hooked token a second place to trade.
                if hooked || self.has_hooked_pool(&key) {
                    self.waiting.push(Waiting { id, created: block, stage: 0 });
                }
                if hooked {
                    fresh.push(key.clone());
                }
                self.pools.insert(id, (key, block));
            }
            self.hi = self.hi.max(to + 1);
            from = to + 1;
        }
        if self.saved.elapsed() > Duration::from_secs(600) {
            self.save();
        }
        Ok(fresh)
    }

    fn has_hooked_pool(&self, key: &PoolKey) -> bool {
        let unknown = |k: &PoolKey| [k.currency0, k.currency1].into_iter().filter(|c| !HUBS.contains(c)).collect::<Vec<_>>();
        let mine = unknown(key);
        self.pools.values().any(|(k, _)| !k.hooks.is_zero() && unknown(k).iter().any(|c| mine.contains(c)))
    }

    /// Pools whose turn it is, together with every other known pool of their tokens.
    pub fn due(&mut self, head: u64) -> Vec<PoolKey> {
        let mut ids = Vec::new();
        self.waiting.retain_mut(|w| {
            if head < w.created + LOOK_AGAIN[w.stage] {
                return true;
            }
            ids.push(w.id);
            while w.stage < LOOK_AGAIN.len() && head >= w.created + LOOK_AGAIN[w.stage] {
                w.stage += 1;
            }
            w.stage < LOOK_AGAIN.len()
        });
        let keys: Vec<PoolKey> = ids.iter().filter_map(|i| self.pools.get(i)).map(|p| p.0.clone()).collect();
        let tokens: HashSet<Address> =
            keys.iter().flat_map(|k| [k.currency0, k.currency1]).filter(|c| !HUBS.contains(c)).collect();
        let mut related: Vec<&(PoolKey, u64)> = self.pools.iter()
            .filter(|(id, (k, _))| !ids.contains(id) && (tokens.contains(&k.currency0) || tokens.contains(&k.currency1)))
            .map(|(_, p)| p)
            .collect();
        related.sort_by_key(|p| std::cmp::Reverse(p.1));
        related.truncate(200);
        keys.into_iter().chain(related.into_iter().map(|p| p.0.clone())).collect()
    }

    /// A pool that is in the market needs no further look.
    pub fn settled(&mut self, id: B256) {
        self.waiting.retain(|w| w.id != id);
    }

    /// Everything worth a full look: pools with a hook, newest first until they name `max_tokens`
    /// unknown tokens, and the plain pools between the same tokens.
    pub fn keys(&self, max_tokens: usize) -> Vec<PoolKey> {
        let mut all: Vec<&(PoolKey, u64)> = self.pools.values().collect();
        all.sort_by_key(|p| std::cmp::Reverse(p.1));
        let mut tokens: HashSet<Address> = HUBS.into_iter().collect();
        for (k, _) in all.iter().filter(|p| !p.0.hooks.is_zero()) {
            if tokens.len() < max_tokens + HUBS.len() {
                tokens.extend([k.currency0, k.currency1]);
            }
        }
        all.into_iter().filter(|(k, _)| tokens.contains(&k.currency0) && tokens.contains(&k.currency1)).map(|p| p.0.clone()).collect()
    }
}

fn decode(log: &Value) -> Option<(PoolKey, u64)> {
    let topics: Vec<B256> = log["topics"].as_array()?.iter().map(|t| B256::from_str(t.as_str()?).ok()).collect::<Option<_>>()?;
    let e = Initialize::decode_raw_log(topics, &parse_hex_bytes(&log["data"])?).ok()?;
    let key = PoolKey { currency0: e.currency0, currency1: e.currency1, fee: e.fee, tickSpacing: e.tickSpacing, hooks: e.hooks };
    (v4_id(&key) == e.id).then_some((key, parse_hex_u64(&log["blockNumber"])?))
}

fn to_json(k: &PoolKey, block: u64) -> Value {
    json!([format!("{:#x}", k.currency0), format!("{:#x}", k.currency1), k.fee.to::<u32>(), k.tickSpacing.as_i32(), format!("{:#x}", k.hooks), block])
}

fn from_json(v: &Value) -> Option<(PoolKey, u64)> {
    let a = |i: usize| Address::from_str(v[i].as_str()?).ok();
    let key = PoolKey {
        currency0: a(0)?, currency1: a(1)?, fee: v[2].as_u64()?.try_into().ok()?,
        tickSpacing: (v[3].as_i64()? as i32).try_into().ok()?, hooks: a(4)?,
    };
    Some((key, v[5].as_u64()?))
}

/// How long opportunities stay open: the figure that tells whether this is a race or not.
#[derive(Default)]
pub struct Windows {
    open: HashMap<String, Window>,
    closed: Vec<u64>,
}

struct Window {
    first: u64,
    last: u64,
    best_eth: f64,
}

impl Windows {
    pub fn seen(&mut self, path: String, block: u64, net_eth: f64) {
        let w = self.open.entry(path).or_insert(Window { first: block, last: block, best_eth: net_eth });
        w.last = block;
        w.best_eth = w.best_eth.max(net_eth);
    }

    /// Ends the windows not seen for a few blocks. Returns one record for each.
    pub fn close(&mut self, block: u64) -> Vec<Value> {
        let mut out = Vec::new();
        self.open.retain(|path, w| {
            if block <= w.last + 3 {
                return true;
            }
            let blocks = w.last - w.first + 1;
            self.closed.push(blocks);
            out.push(json!({ "path": path, "first_block": w.first, "last_block": w.last, "blocks": blocks, "best_net_eth": w.best_eth }));
            false
        });
        out
    }

    pub fn summary(&self) -> String {
        let mut b = self.closed.clone();
        b.sort_unstable();
        match (b.get(b.len() / 2), b.last()) {
            (Some(mid), Some(max)) => format!(
                "已结束的机会={} 持续区块数：中位 {mid}，最长 {max}；超过 5 个区块的有 {} 个",
                b.len(), b.iter().filter(|x| **x > 5).count()
            ),
            _ => "还没有已结束的机会".into(),
        }
    }
}

/// Name for a token that is on no list. Anyone can call a token "USDC", so part of the address
/// is always added.
pub fn unlisted_symbol(raw: &str, addr: Address) -> String {
    let s: String = raw.chars().filter(char::is_ascii_alphanumeric).take(10).collect();
    format!("{}~{}", if s.is_empty() { "?" } else { &s }, &alloy_primitives::hex::encode(addr)[..4])
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{aliases::{I24, U24}, keccak256};

    fn key(c0: u8, c1: u8, fee: u32, hook: u8) -> PoolKey {
        let a = |b: u8| if b == 0 { Address::ZERO } else { Address::repeat_byte(b) };
        PoolKey { currency0: a(c0), currency1: a(c1), fee: U24::from(fee), tickSpacing: I24::try_from(-7).unwrap(), hooks: a(hook) }
    }

    fn tracker(keys: &[(PoolKey, u64)]) -> Tracker {
        let mut t = Tracker::load(RpcClient::new("http://localhost".into()).unwrap(), None, Address::ZERO, PathBuf::from("/nonexistent/x"));
        for (k, b) in keys {
            t.pools.insert(v4_id(k), (k.clone(), *b));
        }
        t
    }

    #[test]
    fn event_and_cache_formats() {
        assert_eq!(Initialize::SIGNATURE_HASH, keccak256("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)"));
        let k = key(1, 2, 3000, 9);
        assert_eq!(from_json(&to_json(&k, 77)).unwrap(), (k, 77));
    }

    #[test]
    fn keeps_plain_pools_only_next_to_hooked_tokens() {
        let (hooked, plain, other) = (key(0, 5, 100, 9), key(0, 5, 100, 0), key(0, 6, 100, 0));
        let t = tracker(&[(hooked.clone(), 1), (plain.clone(), 2), (other.clone(), 3)]);
        assert_eq!(t.keys(10), vec![plain, hooked]);
        assert!(!t.has_hooked_pool(&other));
    }

    #[test]
    fn a_new_pool_is_looked_at_again_until_it_is_settled() {
        let k = key(0, 5, 100, 9);
        let mut t = tracker(&[(k.clone(), 100)]);
        t.waiting.push(Waiting { id: v4_id(&k), created: 100, stage: 0 });
        assert_eq!(t.due(100).len(), 1);
        assert!(t.due(101).is_empty());
        assert_eq!(t.due(112).len(), 1);
        assert!(t.due(113).is_empty());
        t.settled(v4_id(&k));
        assert!(t.due(10_000).is_empty());
    }

    #[test]
    fn windows_measure_how_long_an_opportunity_lasted() {
        let mut w = Windows::default();
        w.seen("a".into(), 10, 0.1);
        w.seen("a".into(), 12, 0.3);
        assert!(w.close(15).is_empty());
        let done = w.close(16);
        assert_eq!((done[0]["blocks"].as_u64(), done[0]["best_net_eth"].as_f64()), (Some(3), Some(0.3)));
    }

    #[test]
    fn unlisted_tokens_cannot_pose_as_listed_ones() {
        assert_eq!(unlisted_symbol("US\u{202e}DC", Address::repeat_byte(0xab)), "USDC~abab");
    }
}
