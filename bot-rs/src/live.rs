//! Guards and plumbing shared by the bots that can trade with real funds.

use crate::config::Config;
use crate::rpc::{parse_hex_u256, parse_hex_u64, RpcClient};
use alloy_primitives::{Address, U256};
use alloy_signer_local::PrivateKeySigner;
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Exit status for problems a restart cannot fix (bad config, repeated reverts). The systemd
/// unit is told not to restart on it.
pub const EXIT_NEEDS_ATTENTION: i32 = 78;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Head {
    pub number: u64,
    pub base_fee: U256,
}

/// Publishes the newest head only, so a slow scan never works through a backlog of old blocks.
/// Falls back to HTTP polling while the websocket is down.
pub async fn follow_heads(rpc: RpcClient, wss_url: String, tx: watch::Sender<Head>) {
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

/// Two live bots on one wallet would fight over its nonce, so the lock is per wallet and shared
/// by every bot. It is released when the process ends.
pub fn single_instance(cfg: &Config, wallet: Option<Address>) -> Result<std::fs::File> {
    let dir = cfg.base_dir.join("logs");
    std::fs::create_dir_all(&dir)?;
    let name = format!("live-{:#x}.lock", wallet.unwrap_or_default());
    let f = std::fs::File::create(dir.join(name))?;
    f.try_lock().map_err(|_| anyhow!("这个钱包已经有一个程序在实盘运行"))?;
    Ok(f)
}

/// Key and address mistakes that would otherwise make live trading fail silently.
pub fn wallet_problems(cfg: &Config, from: Option<Address>) -> Vec<String> {
    let mut bad = Vec::new();
    match cfg.executor_private_key.parse::<PrivateKeySigner>() {
        Err(_) if cfg.executor_private_key.is_empty() => {
            bad.push(".env 里的 wallet_private_key 是空的".into())
        }
        Err(_) => bad.push("wallet_private_key 格式不对（应为 64 位十六进制）".into()),
        Ok(s) => {
            let own = s.address();
            if from.is_some_and(|f| f != own) {
                bad.push(format!("EXECUTOR_ADDRESS / --from 与私钥对应的钱包 {own:#x} 不一致"));
            }
            if let Ok(w) = std::env::var("wallet_address") {
                match Address::from_str(w.trim()) {
                    Ok(a) if a == own => {}
                    Ok(_) => bad.push(format!("wallet_address 与私钥对应的钱包 {own:#x} 不一致")),
                    Err(_) => bad.push(format!(
                        "wallet_address 不是完整地址（应为 0x 加 40 位），私钥对应的是 {own:#x}"
                    )),
                }
            }
        }
    }
    if cfg.flashbots_auth_key.parse::<PrivateKeySigner>().is_err() {
        bad.push("FLASHBOTS_AUTH_KEY 为空或格式不对，无法提交 Bundle".into());
    }
    bad
}
