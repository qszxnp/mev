use alloy_primitives::{Address, Bytes, FixedBytes, U256};
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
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
        })
    }

    /// Client-side sliding-window throttle. QuickNode/paid tiers often count
    /// each JSON-RPC call inside a batch toward the per-second limit, so we
    /// budget every RPC item before sending.
    async fn acquire(&self, n: u32) {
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

    #[allow(dead_code)]
    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn call(&self, method: &'static str, params: Value) -> Result<Value> {
        let req = JsonRpcRequest::new(1, method, params);
        let mut last_err = None;
        for attempt in 0..3u64 {
            self.acquire(1).await;
            match self.http.post(&self.url).json(&req).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let body: JsonRpcResponse = match resp.json().await {
                        Ok(b) => b,
                        Err(err) => {
                            last_err = Some(anyhow!(
                                "RPC {method} invalid JSON (HTTP {status}): {err}"
                            ));
                            tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
                            continue;
                        }
                    };
                    if let Some(err) = body.error {
                        return Err(anyhow!("RPC {method} error: {err}"));
                    }
                    return body
                        .result
                        .ok_or_else(|| anyhow!("RPC {method} returned no result"));
                }
                Err(err) => {
                    last_err = Some(anyhow!("RPC {method} request failed: {err}"));
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("RPC {method} request failed")))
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
        use crate::abi::{Call3, IMulticall3, MULTICALL3};
        let mut out = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(chunk_size.max(1)) {
            let c3: Vec<Call3> = chunk
                .iter()
                .map(|(target, data)| Call3 {
                    target: *target,
                    allowFailure: true,
                    callData: Bytes::from(data.clone()),
                })
                .collect();
            let encoded = IMulticall3::aggregate3Call { calls: c3 }.abi_encode();
            let raw = self
                .eth_call_raw_at(None, MULTICALL3, &encoded, block_tag, None)
                .await?;
            let results = IMulticall3::aggregate3Call::abi_decode_returns(&raw)
                .context("failed to decode Multicall3 result")?;
            for r in results {
                if r.success {
                    out.push(Some(r.returnData.to_vec()));
                } else {
                    out.push(None);
                }
            }
        }
        Ok(out)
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
