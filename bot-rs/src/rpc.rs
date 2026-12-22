use alloy_primitives::{Address, Bytes, FixedBytes, U256};
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: &'static str,
    pub id: usize,
    pub method: &'static str,
    pub params: Value,
}

impl JsonRpcRequest {
    pub fn new(id: usize, method: &'static str, params: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            method,
            params,
        }
    }

    pub fn eth_call(id: usize, to: Address, data: &[u8]) -> Self {
        Self::new(
            id,
            "eth_call",
            json!([{ "to": format!("{to:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(data)) }, "latest"]),
        )
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    id: Option<usize>,
    result: Option<Value>,
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct RpcLog {
    #[serde(default)]
    pub topics: Vec<String>,
}

const MIN_MULTICALL: usize = 10;
const MULTICALL_RETRY: Duration = Duration::from_secs(600);

fn size_independent(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    ["header not found", "unknown block", "block not found", "could not find block", "http 401", "http 403", "request failed"]
        .iter()
        .any(|p| msg.contains(p))
        || is_rate_limit(&Value::String(msg))
}

struct RateState {
    window_start: Instant,
    count: u32,
}

#[derive(Clone)]
pub struct RpcClient {
    http: Client,
    url: String,
    rate: Arc<Mutex<RateState>>,
    max_rps: u32,
    /// Requests sent so far, retries included: this is what a provider's quota counts.
    sent: Arc<AtomicU64>,
    /// Largest multicall this node has been willing to answer; lowered when one is refused and
    /// lifted again after `MULTICALL_RETRY`, so a passing fault does not slow the bot for good.
    max_multicall: Arc<Mutex<(usize, Instant)>>,
}

impl RpcClient {
    pub fn new(url: String) -> Result<Self> {
        let http = Client::builder()
            .user_agent("mev-bot-rs/0.1")
            .timeout(Duration::from_secs(25))
            .build()
            .context("failed to build HTTP client")?;
        let max_rps = std::env::var("RPC_MAX_RPS")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(12);
        Ok(Self {
            http,
            url,
            rate: Arc::new(Mutex::new(RateState {
                window_start: Instant::now(),
                count: 0,
            })),
            max_rps,
            sent: Arc::new(AtomicU64::new(0)),
            max_multicall: Arc::new(Mutex::new((usize::MAX, Instant::now()))),
        })
    }

    /// Client-side sliding-window throttle. QuickNode/paid tiers often count
    /// each JSON-RPC call inside a batch toward the per-second limit, so we
    /// budget every RPC item before sending.
    async fn acquire(&self, n: u32) {
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        let n = n.min(self.max_rps).max(1);
        loop {
            let wait = {
                let mut st = self.rate.lock().unwrap();
                let now = Instant::now();
                if now.duration_since(st.window_start) >= Duration::from_secs(1) {
                    st.window_start = now;
                    st.count = 0;
                }
                if st.count + n <= self.max_rps {
                    st.count += n;
                    None
                } else {
                    Some(
                        (st.window_start + Duration::from_secs(1))
                            .saturating_duration_since(now),
                    )
                }
            };
            match wait {
                None => break,
                Some(d) => tokio::time::sleep(d + Duration::from_millis(5)).await,
            }
        }
    }

    pub fn requests_sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// A `null` result is passed through as `Value::Null` (e.g. the receipt of an unmined tx).
    /// Replies without a result, server errors and rate limits are retried, and the error says
    /// what the node actually answered.
    pub async fn call(&self, method: &'static str, params: Value) -> Result<Value> {
        let req = JsonRpcRequest::new(1, method, params);
        let mut last_err = anyhow!("RPC {method} request failed");
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(300 * attempt)).await;
            }
            self.acquire(1).await;
            let resp = match self.http.post(&self.url).json(&req).send().await {
                Ok(r) => r,
                Err(err) => {
                    // The URL often contains an API key, so it must not reach the logs.
                    last_err = anyhow!("RPC {method} request failed: {}", err.without_url());
                    continue;
                }
            };
            let status = resp.status();
            let text = match resp.text().await {
                Ok(t) => t,
                Err(err) => {
                    last_err = anyhow!("RPC {method} read failed (HTTP {status}): {}", err.without_url());
                    continue;
                }
            };
            match parse_reply(&text) {
                Reply::Result(v) => return Ok(v),
                Reply::Error(e) => {
                    last_err = anyhow!("RPC {method} error: {e}");
                    if !is_rate_limit(&e) {
                        return Err(last_err);
                    }
                }
                Reply::Unusable => {
                    let snippet: String = text.chars().take(200).collect();
                    last_err = anyhow!("RPC {method} returned no result (HTTP {status}): {snippet}");
                }
            }
        }
        Err(last_err)
    }

    pub async fn batch(
        &self,
        calls: &[JsonRpcRequest],
        chunk_size: usize,
    ) -> Result<HashMap<usize, Option<Value>>> {
        let mut out = HashMap::with_capacity(calls.len());
        if calls.is_empty() {
            return Ok(out);
        }
        let effective_chunk = chunk_size.min(self.max_rps as usize).max(1);
        for chunk in calls.chunks(effective_chunk) {
            self.acquire(chunk.len() as u32).await;
            let resp = self
                .http
                .post(&self.url)
                .json(chunk)
                .send()
                .await
                .context("RPC batch request failed")?;
            let status = resp.status();
            let items: Vec<JsonRpcResponse> = resp
                .json()
                .await
                .with_context(|| format!("RPC batch invalid JSON (HTTP {status})"))?;
            for item in items {
                if let Some(id) = item.id {
                    if let Some(err) = item.error {
                        eprintln!("[warn] RPC batch item id={id} error: {err}");
                    }
                    out.insert(id, item.result);
                }
            }
        }
        Ok(out)
    }

    pub async fn block_number(&self) -> Result<u64> {
        let val = self.call("eth_blockNumber", json!([])).await?;
        parse_hex_u64(&val).ok_or_else(|| anyhow!("invalid blockNumber: {val}"))
    }

    pub async fn gas_price(&self) -> Result<U256> {
        let val = self.call("eth_gasPrice", json!([])).await?;
        parse_hex_u256(&val).ok_or_else(|| anyhow!("invalid gasPrice: {val}"))
    }

    pub async fn tx_count_pending(&self, addr: Address) -> Result<u64> {
        let val = self
            .call("eth_getTransactionCount", json!([format!("{addr:#x}"), "pending"]))
            .await?;
        parse_hex_u64(&val).ok_or_else(|| anyhow!("invalid nonce: {val}"))
    }

    pub async fn eth_call_raw(&self, from: Option<Address>, to: Address, data: &[u8]) -> Result<Bytes> {
        self.eth_call_raw_at(from, to, data, "latest", None).await
    }

    pub async fn eth_call_raw_at(
        &self,
        from: Option<Address>,
        to: Address,
        data: &[u8],
        block_tag: &str,
        gas: Option<u64>,
    ) -> Result<Bytes> {
        let mut tx_obj = json!({
            "to": format!("{to:#x}"),
            "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        });
        if let Some(f) = from {
            tx_obj["from"] = json!(format!("{f:#x}"));
        }
        if let Some(g) = gas {
            tx_obj["gas"] = json!(format!("0x{g:x}"));
        }
        let val = self.call("eth_call", json!([tx_obj, block_tag])).await?;
        let s = val
            .as_str()
            .ok_or_else(|| anyhow!("invalid eth_call result: {val}"))?;
        let raw = alloy_primitives::hex::decode(s).context("failed to decode eth_call hex")?;
        Ok(Bytes::from(raw))
    }

    pub async fn balance(&self, addr: Address) -> Result<U256> {
        let val = self
            .call("eth_getBalance", json!([format!("{addr:#x}"), "latest"]))
            .await?;
        parse_hex_u256(&val).ok_or_else(|| anyhow!("invalid balance: {val}"))
    }

    /// Batch many read-only calls through Multicall3.aggregate3 (1 RPC item per ~150 calls).
    pub async fn multicall3(&self, calls: &[(Address, Vec<u8>)]) -> Result<Vec<Option<Vec<u8>>>> {
        self.multicall3_at(calls, "latest", 150).await
    }

    /// Same as `multicall3`, pinned to `block_tag` so every chunk reads one consistent state.
    pub async fn multicall3_at(
        &self,
        calls: &[(Address, Vec<u8>)],
        block_tag: &str,
        chunk_size: usize,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let mut out = Vec::with_capacity(calls.len());
        while out.len() < calls.len() {
            let size = chunk_size.min(self.multicall_limit()).max(1);
            let end = (out.len() + size).min(calls.len());
            let chunk = &calls[out.len()..end];
            match self.multicall3_once(chunk, block_tag).await {
                Ok(r) => out.extend(r),
                // The node may refuse large requests or replies: halve, and remember what works.
                // A missing block or a rate limit would fail at any size.
                Err(e) if chunk.len() > MIN_MULTICALL && !size_independent(&e) => {
                    let smaller = (chunk.len() / 2).max(MIN_MULTICALL);
                    *self.max_multicall.lock().unwrap() = (smaller, Instant::now());
                    eprintln!("[warn] Multicall({}) 失败，改用每批 {smaller}: {e:#}", chunk.len());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn multicall_limit(&self) -> usize {
        let mut limit = self.max_multicall.lock().unwrap();
        if limit.1.elapsed() > MULTICALL_RETRY {
            limit.0 = usize::MAX;
        }
        limit.0
    }

    async fn multicall3_once(
        &self,
        chunk: &[(Address, Vec<u8>)],
        block_tag: &str,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        use crate::abi::{Call3, IMulticall3, MULTICALL3};
        let calls: Vec<Call3> = chunk
            .iter()
            .map(|(target, data)| Call3 {
                target: *target,
                allowFailure: true,
                callData: Bytes::from(data.clone()),
            })
            .collect();
        let encoded = IMulticall3::aggregate3Call { calls }.abi_encode();
        let raw = self
            .eth_call_raw_at(None, MULTICALL3, &encoded, block_tag, None)
            .await?;
        let results = IMulticall3::aggregate3Call::abi_decode_returns(&raw)
            .context("failed to decode Multicall3 result")?;
        if results.len() != chunk.len() {
            return Err(anyhow!("Multicall3 returned {} of {} results", results.len(), chunk.len()));
        }
        Ok(results
            .into_iter()
            .map(|r| r.success.then(|| r.returnData.to_vec()))
            .collect())
    }

    pub async fn estimate_gas(&self, from: Option<Address>, to: Address, data: &[u8]) -> Result<u64> {
        let mut tx = json!({
            "to": format!("{to:#x}"),
            "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        });
        if let Some(f) = from {
            tx["from"] = json!(format!("{f:#x}"));
        }
        let val = self.call("eth_estimateGas", json!([tx])).await?;
        parse_hex_u64(&val).ok_or_else(|| anyhow!("invalid estimateGas: {val}"))
    }

    pub async fn send_raw_transaction(&self, raw_hex: &str) -> Result<String> {
        let val = self.call("eth_sendRawTransaction", json!([raw_hex])).await?;
        val.as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("invalid sendRawTransaction result: {val}"))
    }

    pub async fn transaction_receipt(&self, tx_hash: &str) -> Result<Option<Value>> {
        let val = self
            .call("eth_getTransactionReceipt", json!([tx_hash]))
            .await?;
        if val.is_null() {
            Ok(None)
        } else {
            Ok(Some(val))
        }
    }

    #[allow(dead_code)]
    pub async fn base_fee_per_gas(&self) -> Result<U256> {
        Ok(self.latest_block_and_base_fee().await?.1)
    }

    /// Fetch latest block number + base fee in a single RPC call.
    pub async fn latest_block_and_base_fee(&self) -> Result<(u64, U256)> {
        let val = self
            .call("eth_getBlockByNumber", json!(["latest", false]))
            .await?;
        let block = val
            .get("number")
            .and_then(parse_hex_u64)
            .ok_or_else(|| anyhow!("missing block number: {val}"))?;
        let fee = match val.get("baseFeePerGas").and_then(parse_hex_u256) {
            Some(f) => f,
            None => self.gas_price().await?,
        };
        Ok((block, fee))
    }

    pub async fn get_logs(
        &self,
        address: Address,
        topic0: FixedBytes<32>,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<RpcLog>> {
        let filter = json!([{
            "address": format!("{address:#x}"),
            "topics": [format!("{topic0:#x}")],
            "fromBlock": format!("0x{from_block:x}"),
            "toBlock": format!("0x{to_block:x}"),
        }]);
        let val = self.call("eth_getLogs", filter).await?;
        let logs: Vec<RpcLog> = serde_json::from_value(val).context("invalid eth_getLogs payload")?;
        Ok(logs)
    }
}

enum Reply {
    Result(Value),
    Error(Value),
    Unusable,
}

fn parse_reply(text: &str) -> Reply {
    let Ok(Value::Object(mut body)) = serde_json::from_str::<Value>(text) else {
        return Reply::Unusable;
    };
    if let Some(e) = body.remove("error").filter(|e| !e.is_null()) {
        return Reply::Error(e);
    }
    body.remove("result").map_or(Reply::Unusable, Reply::Result)
}

fn is_rate_limit(error: &Value) -> bool {
    let msg = error.to_string().to_ascii_lowercase();
    ["rate limit", "request limit", "too many requests", "/second", "compute units per second"]
        .iter()
        .any(|p| msg.contains(p))
}

pub fn parse_hex_u64(val: &Value) -> Option<u64> {
    let s = val.as_str()?;
    let trimmed = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if trimmed.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(trimmed, 16).ok()
}

pub fn parse_hex_u256(val: &Value) -> Option<U256> {
    let s = val.as_str()?;
    let trimmed = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if trimmed.is_empty() {
        return Some(U256::ZERO);
    }
    U256::from_str_radix(trimmed, 16).ok()
}

pub fn parse_hex_bytes(val: &Value) -> Option<Vec<u8>> {
    let s = val.as_str()?;
    alloy_primitives::hex::decode(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_result_is_a_result_but_a_missing_one_is_not() {
        assert!(matches!(parse_reply(r#"{"id":1,"result":null}"#), Reply::Result(Value::Null)));
        assert!(matches!(parse_reply(r#"{"id":1,"result":"0x","error":null}"#), Reply::Result(_)));
        assert!(matches!(parse_reply(r#"{"error":{"code":3},"result":null}"#), Reply::Error(_)));
        assert!(matches!(parse_reply(r#"{"message":"payload too large"}"#), Reply::Unusable));
        assert!(matches!(parse_reply("<html>"), Reply::Unusable));
    }
}
