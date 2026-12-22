use crate::abi::{IUniswapV2Pair, WETH};
use crate::bundle::{sign_eip1559_tx, FlashbotsBundleClient};
use crate::config::Config;
use crate::math::{find_optimal_v2_arb, u256_to_f64, TwoPoolArbQuote};
use crate::pool_monitor::{encode_two_hop_flash_arb, PairConfig, PAIRS};
use crate::rpc::{parse_hex_bytes, parse_hex_u256, parse_hex_u64, JsonRpcRequest, RpcClient};
use alloy_primitives::{Address, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Result};
use chrono::Local;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Per-pool orientation resolved on-chain from `token0()`.
#[derive(Debug, Clone, Copy)]
pub struct PoolOrder {
    /// True when the pool's on-chain `token0` is the pair's configured `token0`.
    pub normal: bool,
}

#[derive(Debug, Clone)]
pub struct ArbOpportunity {
    #[allow(dead_code)]
    pub pair_idx: usize,
    pub pair_name: &'static str,
    pub direction: &'static str,
    pub pool_a: Address,
    pub pool_b: Address,
    pub pool_a_mid_is_token1: bool,
    pub pool_b_base_is_token1: bool,
    pub quote: TwoPoolArbQuote,
}

/// Resolve on-chain `token0()` for every configured pair to avoid relying on
/// hand-maintained token ordering.
pub async fn resolve_pool_orders(rpc: &RpcClient) -> Result<Vec<(PoolOrder, PoolOrder)>> {
    let data = IUniswapV2Pair::token0Call {}.abi_encode();
    let mut calls = Vec::with_capacity(PAIRS.len() * 2);
    for p in PAIRS {
        calls.push(JsonRpcRequest::eth_call(calls.len(), p.univ2_pair, &data));
        calls.push(JsonRpcRequest::eth_call(calls.len(), p.sushi_pair, &data));
    }
    let res = rpc.batch(&calls, 80).await?;
    let mut out = Vec::with_capacity(PAIRS.len());
    for (i, p) in PAIRS.iter().enumerate() {
        let u_t0 = res
            .get(&(i * 2))
            .and_then(|v| v.as_ref())
            .and_then(parse_hex_bytes)
            .and_then(|b| IUniswapV2Pair::token0Call::abi_decode_returns(&b).ok())
            .map(|r| r)
            .ok_or_else(|| anyhow!("failed to resolve token0() for {}", p.name))?;
        let s_t0 = res
            .get(&(i * 2 + 1))
            .and_then(|v| v.as_ref())
            .and_then(parse_hex_bytes)
            .and_then(|b| IUniswapV2Pair::token0Call::abi_decode_returns(&b).ok())
            .map(|r| r)
            .ok_or_else(|| anyhow!("failed to resolve token0() for {}", p.name))?;
        out.push((
            PoolOrder { normal: u_t0 == p.token0 },
            PoolOrder { normal: s_t0 == p.token0 },
        ));
    }
    Ok(out)
}

/// Evaluate both directions of a UniV2 <-> SushiSwap constant-product cycle.
pub fn evaluate_pair(
    pair_idx: usize,
    pair: &PairConfig,
    u_order: PoolOrder,
    s_order: PoolOrder,
    u_r0: U256,
    u_r1: U256,
    s_r0: U256,
    s_r1: U256,
) -> Option<ArbOpportunity> {
    let base_is_pair_token0 = pair.token0 == WETH;
    let u_token0_is_base = if u_order.normal {
        base_is_pair_token0
    } else {
        !base_is_pair_token0
    };
    let s_token0_is_base = if s_order.normal {
        base_is_pair_token0
    } else {
        !base_is_pair_token0
    };
    let (u_base, u_mid) = if u_token0_is_base { (u_r0, u_r1) } else { (u_r1, u_r0) };
    let (s_base, s_mid) = if s_token0_is_base { (s_r0, s_r1) } else { (s_r1, s_r0) };
    let fee = pair.fee_bps_each;

    let q_us = find_optimal_v2_arb(u_base, u_mid, fee, s_mid, s_base, fee);
    let q_su = find_optimal_v2_arb(s_base, s_mid, fee, u_mid, u_base, fee);

    let (direction, pool_a, pool_b, pool_a_token0_is_base, pool_b_token0_is_base, quote) =
        match (q_us, q_su) {
            (Some(a), Some(b)) => {
                if a.gross_profit >= b.gross_profit {
                    (
                        "UniV2->Sushi",
                        pair.univ2_pair,
                        pair.sushi_pair,
                        u_token0_is_base,
                        s_token0_is_base,
                        a,
                    )
                } else {
                    (
                        "Sushi->UniV2",
                        pair.sushi_pair,
                        pair.univ2_pair,
                        s_token0_is_base,
                        u_token0_is_base,
                        b,
                    )
                }
            }
            (Some(a), None) => (
                "UniV2->Sushi",
                pair.univ2_pair,
                pair.sushi_pair,
                u_token0_is_base,
                s_token0_is_base,
                a,
            ),
            (None, Some(b)) => (
                "Sushi->UniV2",
                pair.sushi_pair,
                pair.univ2_pair,
                s_token0_is_base,
                u_token0_is_base,
                b,
            ),
            (None, None) => return None,
        };

    if quote.gross_profit.is_zero() {
        return None;
    }

    // Output of pool A is the mid token. In pool A, mid is token1 iff token0 is base.
    let pool_a_mid_is_token1 = pool_a_token0_is_base;
    // Output of pool B is base. In pool B, base is token1 iff token0 is not base.
    let pool_b_base_is_token1 = !pool_b_token0_is_base;

    Some(ArbOpportunity {
        pair_idx,
        pair_name: pair.name,
        direction,
        pool_a,
        pool_b,
        pool_a_mid_is_token1,
        pool_b_base_is_token1,
        quote,
    })
}

fn parse_address(s: &str) -> Option<Address> {
    if s.trim().is_empty() {
        None
    } else {
        Address::from_str(s.trim()).ok()
    }
}

#[allow(clippy::too_many_arguments)]
async fn scan_and_maybe_execute(
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    orders: &[(PoolOrder, PoolOrder)],
    latest_block: u64,
    base_fee: U256,
    est_gas: u64,
    min_keep_wei: U256,
    bribe_ratio: f64,
    sim_from_override: Option<Address>,
    verbose: bool,
) -> Result<()> {
    let base_fee_gwei = u256_to_f64(base_fee, 9);
    if base_fee_gwei > cfg.max_gas_price_gwei {
        println!(
            "[warn] base fee {base_fee_gwei:.2} gwei exceeds MAX_GAS_PRICE_GWEI={:.2}; skipping block {latest_block}",
            cfg.max_gas_price_gwei
        );
        return Ok(());
    }

    let get_reserves = IUniswapV2Pair::getReservesCall {}.abi_encode();
    let mut calls = Vec::with_capacity(PAIRS.len() * 2);
    for p in PAIRS {
        calls.push(JsonRpcRequest::eth_call(calls.len(), p.univ2_pair, &get_reserves));
        calls.push(JsonRpcRequest::eth_call(calls.len(), p.sushi_pair, &get_reserves));
    }
    let res = rpc.batch(&calls, 80).await?;

    let mut best: Option<ArbOpportunity> = None;
    let mut rows = Vec::new();
    for (i, p) in PAIRS.iter().enumerate() {
        let Some(ub) = res.get(&(i * 2)).and_then(|v| v.as_ref()).and_then(parse_hex_bytes) else {
            continue;
        };
        let Some(sb) = res.get(&(i * 2 + 1)).and_then(|v| v.as_ref()).and_then(parse_hex_bytes) else {
            continue;
        };
        let Ok(ur) = IUniswapV2Pair::getReservesCall::abi_decode_returns(&ub) else {
            continue;
        };
        let Ok(sr) = IUniswapV2Pair::getReservesCall::abi_decode_returns(&sb) else {
            continue;
        };
        let (u_order, s_order) = orders[i];
        let opp = evaluate_pair(
            i,
            p,
            u_order,
            s_order,
            U256::from(ur.reserve0),
            U256::from(ur.reserve1),
            U256::from(sr.reserve0),
            U256::from(sr.reserve1),
        );
        if verbose {
            let profit_str = opp
                .as_ref()
                .map(|o| format!("+{:.6} WETH", u256_to_f64(o.quote.gross_profit, 18)))
                .unwrap_or_else(|| "0.000000".to_string());
            rows.push((p.name, profit_str, opp.as_ref().map(|o| o.direction)));
        }
        if let Some(o) = opp {
            let better = match &best {
                None => true,
                Some(b) => o.quote.gross_profit > b.quote.gross_profit,
            };
            if better {
                best = Some(o);
            }
        }
    }

    let ts = Local::now().format("%H:%M:%S");
    if verbose {
        println!(
            "[{ts}] block={latest_block} baseFee={base_fee_gwei:.4} gwei est_gas_cost={:.6} ETH (RUST / ARB-BOT)",
            u256_to_f64(base_fee * U256::from(est_gas), 18)
        );
        for (name, profit, dir) in &rows {
            println!(
                "  {:<12} gross={} {}",
                name,
                profit,
                dir.unwrap_or("-")
            );
        }
    }

    let Some(opp) = best else {
        if verbose {
            println!("  No gross arbitrage opportunity found.\n");
        }
        return Ok(());
    };

    let gas_cost_wei = base_fee * U256::from(est_gas);
    let gross = opp.quote.gross_profit;
    let min_total_cost = gas_cost_wei.saturating_add(min_keep_wei);
    if gross <= min_total_cost {
        if verbose {
            println!(
                "  Best gross={:.6} WETH <= gas({:.6}) + min_keep({:.6}); skip.\n",
                u256_to_f64(gross, 18),
                u256_to_f64(gas_cost_wei, 18),
                u256_to_f64(min_keep_wei, 18)
            );
        }
        return Ok(());
    }

    // net before bribe = gross - gas - keep; bribe is a fraction of that.
    let distributable = gross - min_total_cost;
    let ratio_bps = (bribe_ratio.clamp(0.0, 0.95) * 10_000.0).round() as u64;
    let bribe_wei = (distributable * U256::from(ratio_bps)) / U256::from(10_000u64);
    // Contract checks gross profit BEFORE paying bribe; require it to cover
    // gas + keep + bribe so that net after bribe is always >= min_keep.
    let min_profit_check = gas_cost_wei
        .saturating_add(min_keep_wei)
        .saturating_add(bribe_wei);

    let executor_contract = parse_address(&cfg.arb_executor_contract_address);
    let sim_from = sim_from_override
        .or_else(|| parse_address(&cfg.executor_address))
        .or_else(|| {
            if cfg.executor_private_key.is_empty() {
                None
            } else {
                cfg.executor_private_key
                    .parse::<PrivateKeySigner>()
                    .ok()
                    .map(|s| s.address())
            }
        });

    let target_block = latest_block + 1;
    let calldata = encode_two_hop_flash_arb(
        executor_contract.unwrap_or(Address::ZERO),
        WETH,
        opp.quote.optimal_amount_in,
        opp.pool_a,
        opp.pool_a_mid_is_token1,
        opp.quote.mid_amount_out,
        opp.pool_b,
        opp.pool_b_base_is_token1,
        opp.quote.final_amount_out,
        min_profit_check,
        bribe_wei,
        target_block,
        !bribe_wei.is_zero(),
    );

    println!(
        "[{ts}] ARB {:<12} {} gross={:.6} WETH in={:.4} WETH bribe={:.6} ETH minProfit={:.6} WETH targetBlock={target_block}",
        opp.pair_name,
        opp.direction,
        u256_to_f64(gross, 18),
        u256_to_f64(opp.quote.optimal_amount_in, 18),
        u256_to_f64(bribe_wei, 18),
        u256_to_f64(min_profit_check, 18),
    );

    let Some(contract) = executor_contract else {
        println!("  [SIM] skipped: ARB_EXECUTOR_CONTRACT_ADDRESS not configured (DRY-RUN safe).");
        return Ok(());
    };

    if let Some(from) = sim_from {
        let sim_gas = est_gas.saturating_mul(2);
        match rpc
            .eth_call_raw_at(Some(from), contract, &calldata, "latest", Some(sim_gas))
            .await
        {
            Ok(_) => println!("  [SIM] eth_call OK (from={from:#x})"),
            Err(err) => {
                println!("  [SIM] eth_call REVERTED, aborting: {err:#}");
                return Ok(());
            }
        }
    } else {
        println!(
            "  [SIM] skipped: no executor address (set EXECUTOR_ADDRESS or EXECUTOR_PRIVATE_KEY)."
        );
    }

    if cfg.dry_run {
        println!("  [DRY_RUN=true] bundle NOT signed/sent.\n");
        return Ok(());
    }

    let Some(from) = sim_from else {
        return Err(anyhow!(
            "DRY_RUN=false requires EXECUTOR_ADDRESS or EXECUTOR_PRIVATE_KEY"
        ));
    };
    if cfg.executor_private_key.is_empty() {
        return Err(anyhow!(
            "DRY_RUN=false requires EXECUTOR_PRIVATE_KEY to sign the bundle tx"
        ));
    }

    let nonce = rpc.tx_count_pending(from).await?;
    let max_fee = base_fee.saturating_mul(U256::from(2u64));
    let max_fee_u128: u128 = max_fee
        .try_into()
        .map_err(|_| anyhow!("max_fee exceeds u128"))?;
    // Pay builders primarily via block.coinbase bribe; keep priority fee tiny.
    let max_priority: u128 = if bribe_wei.is_zero() {
        1_000_000_000u128 // 1 gwei fallback
    } else {
        0u128
    };
    let raw_tx = sign_eip1559_tx(
        &cfg.executor_private_key,
        cfg.chain_id,
        nonce,
        contract,
        U256::ZERO,
        est_gas,
        max_fee_u128,
        max_priority,
        calldata.into(),
    )?;

    let results = bundle_client
        .send_bundle_to_relays(&cfg.relay_urls, &[raw_tx], target_block, None)
        .await;
    for (url, res) in results {
        match res {
            Ok(v) => println!("  -> bundle submitted to {url} for block {target_block}: {v}"),
            Err(e) => eprintln!("  -> bundle submit to {url} failed: {e:#}"),
        }
    }
    println!();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_wss_loop(
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    orders: &[(PoolOrder, PoolOrder)],
    interval_secs: u64,
    est_gas: u64,
    min_keep_wei: U256,
    bribe_ratio: f64,
    sim_from: Option<Address>,
    verbose: bool,
) -> Result<()> {
    let mut last_block: u64 = 0;
    let mut backoff = 2u64;

    loop {
        let connect = tokio::time::timeout(
            Duration::from_secs(10),
            connect_async(cfg.rpc_wss_url.as_str()),
        )
        .await;
        let ws = match connect {
            Ok(Ok((ws, _))) => {
                backoff = 2;
                ws
            }
            Ok(Err(e)) => {
                eprintln!(
                    "[warn] WSS connect failed ({e}); retry in {backoff}s (fallback HTTP poll meanwhile)"
                );
                if let Err(err) = try_poll_once(
                    rpc, cfg, bundle_client, orders, &mut last_block, est_gas, min_keep_wei,
                    bribe_ratio, sim_from, verbose,
                )
                .await
                {
                    eprintln!("[warn] fallback poll error: {err:#}");
                }
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
                continue;
            }
            Err(_) => {
                eprintln!("[warn] WSS connect timeout; retry in {backoff}s");
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
                continue;
            }
        };

        println!("[wss] subscribed newHeads via {}", cfg.rpc_wss_url);
        let (mut write, mut read) = ws.split();
        let sub = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_subscribe",
            "params": ["newHeads"],
        });
        if let Err(e) = write.send(Message::Text(sub.to_string().into())).await {
            eprintln!("[warn] WSS subscribe send failed: {e}");
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            continue;
        }

        loop {
            let msg = tokio::select! {
                m = tokio::time::timeout(Duration::from_secs(30), read.next()) => m,
                _ = tokio::signal::ctrl_c() => {
                    println!("\nStopped by user.");
                    return Ok(());
                }
            };
            match msg {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    if v.get("method").and_then(|x| x.as_str()) != Some("eth_subscription") {
                        continue;
                    }
                    let Some(head) = v.get("params").and_then(|p| p.get("result")) else {
                        continue;
                    };
                    let Some(number) = head.get("number").and_then(parse_hex_u64) else {
                        continue;
                    };
                    let base_fee = head
                        .get("baseFeePerGas")
                        .and_then(parse_hex_u256)
                        .unwrap_or(U256::ZERO);
                    if number <= last_block {
                        continue;
                    }
                    last_block = number;
                    if let Err(err) = scan_and_maybe_execute(
                        rpc,
                        cfg,
                        bundle_client,
                        orders,
                        number,
                        base_fee,
                        est_gas,
                        min_keep_wei,
                        bribe_ratio,
                        sim_from,
                        verbose,
                    )
                    .await
                    {
                        eprintln!("[warn] arb cycle error: {err:#}");
                    }
                }
                Ok(Some(Ok(Message::Ping(payload)))) => {
                    let _ = write.send(Message::Pong(payload)).await;
                }
                Ok(Some(Ok(Message::Close(_)))) => {
                    eprintln!("[warn] WSS closed by server; reconnecting...");
                    break;
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(e))) => {
                    eprintln!("[warn] WSS read error: {e}; reconnecting...");
                    break;
                }
                Ok(None) => {
                    eprintln!("[warn] WSS stream ended; reconnecting...");
                    break;
                }
                Err(_) => {
                    eprintln!("[warn] WSS no newHeads for 30s; reconnecting...");
                    break;
                }
            }
        }

        // One fallback poll after disconnect so we don't miss the block.
        if let Err(err) = try_poll_once(
            rpc, cfg, bundle_client, orders, &mut last_block, est_gas, min_keep_wei,
            bribe_ratio, sim_from, verbose,
        )
        .await
        {
            eprintln!("[warn] fallback poll error: {err:#}");
        }
        let _ = interval_secs;
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_poll_once(
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    orders: &[(PoolOrder, PoolOrder)],
    last_block: &mut u64,
    est_gas: u64,
    min_keep_wei: U256,
    bribe_ratio: f64,
    sim_from: Option<Address>,
    verbose: bool,
) -> Result<()> {
    let (block, base_fee) = rpc.latest_block_and_base_fee().await?;
    if block > *last_block {
        *last_block = block;
        scan_and_maybe_execute(
            rpc,
            cfg,
            bundle_client,
            orders,
            block,
            base_fee,
            est_gas,
            min_keep_wei,
            bribe_ratio,
            sim_from,
            verbose,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn run_loop(
    rpc: &RpcClient,
    cfg: &Config,
    interval_secs: u64,
    est_gas: u64,
    min_keep_wei: U256,
    bribe_ratio: f64,
    sim_from: Option<Address>,
    once: bool,
    verbose: bool,
) -> Result<()> {
    let orders = resolve_pool_orders(rpc).await?;
    let bundle_client = FlashbotsBundleClient::new(cfg)?;

    if !once && !cfg.rpc_wss_url.trim().is_empty() {
        return run_wss_loop(
            rpc,
            cfg,
            &bundle_client,
            &orders,
            interval_secs,
            est_gas,
            min_keep_wei,
            bribe_ratio,
            sim_from,
            verbose,
        )
        .await;
    }

    let mut last_block: u64 = 0;

    loop {
        // Poll latest block + base fee in ONE RPC call; only rescan when a new
        // block arrives (reserves change per block) unless --once is set.
        let (block, base_fee) = rpc.latest_block_and_base_fee().await.unwrap_or((0, U256::ZERO));
        if once || block != last_block {
            last_block = block;
            if let Err(err) = scan_and_maybe_execute(
                rpc,
                cfg,
                &bundle_client,
                &orders,
                block,
                base_fee,
                est_gas,
                min_keep_wei,
                bribe_ratio,
                sim_from,
                verbose || once,
            )
            .await
            {
                eprintln!("[warn] arb cycle error: {err:#}");
            }
        }
        if once {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval_secs.max(1))) => {}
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
    use alloy_primitives::address;

    fn synth_pair(token0: Address, token1: Address) -> PairConfig {
        PairConfig {
            name: "TEST/WETH",
            token0,
            token0_symbol: "T",
            token0_decimals: 18,
            token1,
            token1_symbol: "WETH",
            token1_decimals: 18,
            univ2_pair: address!("0000000000000000000000000000000000000001"),
            sushi_pair: address!("0000000000000000000000000000000000000002"),
            fee_bps_each: 30,
        }
    }

    #[test]
    fn test_evaluate_pair_orients_reserves_by_onchain_token0() {
        let tok = address!("1111111111111111111111111111111111111111");
        let pair = synth_pair(WETH, tok); // token0 = WETH, token1 = tok
        let normal = PoolOrder { normal: true };
        // Pool U: 1000 WETH / 3_200_000 tok; Pool S: 1000 WETH / 3_000_000 tok
        let e18 = U256::from(10u128.pow(18));
        let e18_tok = U256::from(10u128.pow(18));
        // Uni pool token0=WETH, token1=tok -> reserve0 base
        let opp = evaluate_pair(
            0,
            &pair,
            normal,
            normal,
            U256::from(1_000u64) * e18,
            U256::from(3_200_000u64) * e18_tok,
            U256::from(1_000u64) * e18,
            U256::from(3_000_000u64) * e18_tok,
        )
        .expect("arb exists");
        assert_eq!(opp.pool_a_mid_is_token1, true); // mid=tok is token1 in pool A
        assert_eq!(opp.pool_b_base_is_token1, false); // base=WETH is token0 in pool B
        assert_eq!(opp.direction, "UniV2->Sushi");
        assert!(!opp.quote.gross_profit.is_zero());
    }

    #[test]
    fn test_evaluate_pair_handles_flipped_pool_tokens() {
        let tok = address!("1111111111111111111111111111111111111111");
        let pair = synth_pair(WETH, tok);
        let normal = PoolOrder { normal: true };
        let flipped = PoolOrder { normal: false };
        // Onchain token0 is tok (flipped), so base WETH is reserve1.
        let e18 = U256::from(10u128.pow(18));
        let u_r0 = U256::from(3_200_000u64) * e18; // tok mid
        let u_r1 = U256::from(1_000u64) * e18; // WETH base
        let s_r0 = U256::from(3_000_000u64) * e18;
        let s_r1 = U256::from(1_000u64) * e18;
        let opp = evaluate_pair(0, &pair, flipped, normal, u_r0, u_r1, s_r0, s_r1)
            .expect("arb exists");
        // Pool A (Uni) token0=tok so mid is token0 -> mid_is_token1=false
        assert!(!opp.pool_a_mid_is_token1);
        // Pool B (Sushi) normal: token0=WETH base -> base_is_token1=false
        assert!(!opp.pool_b_base_is_token1);
    }
}
