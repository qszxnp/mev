use anyhow::Result;
use chrono::Local;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::Value;
use std::time::{Duration, Instant};

const KNOWN_VENUES: &[(&str, &str)] = &[
    ("0x7a250d5630b4cf539739df2c5dacb4c659f2488d", "UniswapV2Router02"),
    ("0xd9e1ce17f2641f24ae83637ab66a2cca9c378b9f", "SushiSwapRouter"),
    ("0x68b3465833fb72a70ecdf485e0e4c7bd8665fc45", "UniswapSwapRouter02"),
    ("0x3fc91a3afd70395cd496c647d5a6cc9d4b2b7fad", "UniswapUniversalRouter"),
    ("0x66a9893cc07d91d95644aedd05d03f95e1dba8af", "UniswapUniversalRouterV2"),
    ("0x000000000004444c5dc75cb358380d2e3de08a90", "UniswapV4PoolManager"),
    ("0x111111125421ca6dc452d289314280a0f8842a65", "1inchV6Router"),
    ("0xdef1c0ded9bec7f1a1670819833240f027b25eff", "0xExchangeProxy"),
    ("0x87870bca3f3fd6335c3f4ce8392d69350b4fa4e2", "AaveV3Pool"),
    ("0xbbbbbbbbbb9cc5e90e3b3af64bdaf62c37eeffcb", "MorphoBlue"),
    ("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "WETH"),
];

const KNOWN_TOPICS: &[(&str, &str)] = &[
    ("0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822", "UniV2.Swap"),
    ("0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67", "UniV3.Swap"),
    ("0x40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f", "UniV4.Swap"),
    ("0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef", "ERC20.Transfer"),
    ("0xe413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286", "AaveV3.LiquidationCall"),
    ("0xc76f1b4fe4396ac07a9fa55a415d4ca430e72651d37d3401f3bed7cb13fc4f12", "Morpho.FlashLoan"),
];

fn lookup<'a>(table: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    let lower = key.to_ascii_lowercase();
    table.iter().find(|(k, _)| *k == lower).map(|(_, v)| *v)
}

fn classify_hint(event: &Value) -> Vec<String> {
    let mut matches = Vec::new();
    if let Some(to_addr) = event.get("to").and_then(|v| v.as_str()) {
        if let Some(name) = lookup(KNOWN_VENUES, to_addr) {
            matches.push(format!("to:{name}"));
        }
    }
    if let Some(logs) = event.get("logs").and_then(|v| v.as_array()) {
        for log in logs {
            if let Some(addr) = log.get("address").and_then(|v| v.as_str()) {
                if let Some(name) = lookup(KNOWN_VENUES, addr) {
                    let tag = format!("log:{name}");
                    if !matches.contains(&tag) {
                        matches.push(tag);
                    }
                }
            }
            if let Some(topics) = log.get("topics").and_then(|v| v.as_array()) {
                if let Some(t0) = topics.first().and_then(|v| v.as_str()) {
                    if let Some(name) = lookup(KNOWN_TOPICS, t0) {
                        let tag = format!("evt:{name}");
                        if !matches.contains(&tag) {
                            matches.push(tag);
                        }
                    }
                }
            }
        }
    }
    matches
}

fn format_event(event: &Value, tags: &[String]) -> String {
    let tx_hash = event.get("hash").and_then(|v| v.as_str()).unwrap_or("?");
    let to_addr = event.get("to").and_then(|v| v.as_str()).unwrap_or("-");
    let selector = event
        .get("functionSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let logs_count = event
        .get("logs")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let ts = Local::now().format("%H:%M:%S");
    let tag_str = if tags.is_empty() {
        "generic".to_string()
    } else {
        tags.join(", ")
    };
    let h_short: String = tx_hash.chars().take(14).collect();
    let t_short: String = to_addr.chars().take(10).collect();
    format!("[{ts}] hash={h_short}.. to={t_short}.. sel={selector} logs={logs_count} tags=[{tag_str}]")
}

pub async fn listen(url: &str, show_all: bool, duration_secs: u64, max_events: usize) -> Result<()> {
    println!("Connecting to MEV-Share SSE: {url}");
    println!(
        "Filter mode: {} (RUST / READ-ONLY)\n",
        if show_all {
            "ALL hints"
        } else {
            "DEX/Lending matches only"
        }
    );

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent("mev-bot-rs-watcher/0.1")
        .build()?;

    let start = Instant::now();
    let mut total_seen = 0usize;
    let mut matched_seen = 0usize;
    let mut backoff = 2u64;

    loop {
        if duration_secs > 0 && start.elapsed().as_secs() >= duration_secs {
            break;
        }
        let printed = if show_all { total_seen } else { matched_seen };
        if max_events > 0 && printed >= max_events {
            break;
        }

        let resp_res = client
            .get(url)
            .header("Accept", "text/event-stream")
            .send()
            .await;

        match resp_res {
            Ok(resp) if resp.status().is_success() => {
                println!("Connected! Waiting for pending tx hints...");
                backoff = 2;
                let mut stream = resp.bytes_stream();
                let mut buf = String::new();

                loop {
                    if duration_secs > 0 && start.elapsed().as_secs() >= duration_secs {
                        break;
                    }
                    let remaining = if duration_secs > 0 {
                        Duration::from_secs(duration_secs.saturating_sub(start.elapsed().as_secs()))
                    } else {
                        Duration::from_secs(60)
                    };

                    let next = tokio::select! {
                        item = tokio::time::timeout(remaining.min(Duration::from_secs(60)), stream.next()) => item,
                        _ = tokio::signal::ctrl_c() => {
                            println!("\nSummary: elapsed={:.1}s total_hints={total_seen} dex_or_lending_matches={matched_seen}", start.elapsed().as_secs_f64());
                            return Ok(());
                        }
                    };

                    let chunk = match next {
                        Ok(Some(Ok(bytes))) => bytes,
                        Ok(Some(Err(e))) => {
                            eprintln!("[warn] SSE read error: {e}");
                            break;
                        }
                        Ok(None) => break,
                        Err(_) => {
                            if duration_secs > 0 && start.elapsed().as_secs() >= duration_secs {
                                break;
                            }
                            continue;
                        }
                    };

                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(pos) = buf.find('\n') {
                        let line = buf[..pos].trim().to_string();
                        buf.drain(..=pos);
                        if !line.starts_with("data:") {
                            continue;
                        }
                        let payload = line[5..].trim();
                        if payload.is_empty() || payload == ":ping" {
                            continue;
                        }
                        let Ok(event) = serde_json::from_str::<Value>(payload) else {
                            continue;
                        };
                        total_seen += 1;
                        let tags = classify_hint(&event);
                        if !tags.is_empty() {
                            matched_seen += 1;
                        }
                        if show_all || !tags.is_empty() {
                            println!("{}", format_event(&event, &tags));
                        }
                        let printed = if show_all { total_seen } else { matched_seen };
                        if max_events > 0 && printed >= max_events {
                            break;
                        }
                    }

                    let printed = if show_all { total_seen } else { matched_seen };
                    if max_events > 0 && printed >= max_events {
                        break;
                    }
                }
            }
            Ok(resp) => {
                eprintln!("[warn] SSE HTTP {}. Reconnecting in {backoff}s...", resp.status());
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
            }
            Err(err) => {
                eprintln!("[warn] SSE stream error: {err}. Reconnecting in {backoff}s...");
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
            }
        }
    }

    println!(
        "\nSummary: elapsed={:.1}s total_hints={total_seen} dex_or_lending_matches={matched_seen}",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
