use crate::abi::{
    ArbPlan, CallStep, IAtomicArbExecutor, IUniswapV2Pair, WETH,
};
use crate::math::{find_optimal_v2_arb, spot_price, u256_to_f64};
use crate::rpc::{parse_hex_bytes, JsonRpcRequest, RpcClient};
use alloy_primitives::{address, Address, Bytes, U256};
use alloy_sol_types::SolCall;
use anyhow::Result;
use chrono::Local;
use std::time::Duration;

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct PairConfig {
    pub name: &'static str,
    pub token0: Address,
    pub token0_symbol: &'static str,
    pub token0_decimals: u8,
    pub token1: Address,
    pub token1_symbol: &'static str,
    pub token1_decimals: u8,
    pub univ2_pair: Address,
    pub sushi_pair: Address,
    pub fee_bps_each: u64,
}

/// Default Ethereum mainnet pairs (easily editable for long-tail pairs!).
pub const PAIRS: &[PairConfig] = &[
    PairConfig {
        name: "USDC/WETH",
        token0: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
        token0_symbol: "USDC",
        token0_decimals: 6,
        token1: WETH,
        token1_symbol: "WETH",
        token1_decimals: 18,
        univ2_pair: address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc"),
        sushi_pair: address!("397ff1542f962076d0bfe58ea045ffa2d347aca0"),
        fee_bps_each: 30,
    },
    PairConfig {
        name: "WETH/USDT",
        token0: WETH,
        token0_symbol: "WETH",
        token0_decimals: 18,
        token1: address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
        token1_symbol: "USDT",
        token1_decimals: 6,
        univ2_pair: address!("0d4a11d5eeaac28ec3f61d100daf4d40471f1852"),
        sushi_pair: address!("06da0fd433c1a5d7a4faa01111c044910a184553"),
        fee_bps_each: 30,
    },
    PairConfig {
        name: "DAI/WETH",
        token0: address!("6B175474E89094C44Da98b954EedeAC495271d0F"),
        token0_symbol: "DAI",
        token0_decimals: 18,
        token1: WETH,
        token1_symbol: "WETH",
        token1_decimals: 18,
        univ2_pair: address!("a478c2975ab1ea89e8196811f51a7b7ade33eb11"),
        sushi_pair: address!("c3d03e4f041fd4cd388c549ee2a29a9e5075882f"),
        fee_bps_each: 30,
    },
    PairConfig {
        name: "WBTC/WETH",
        token0: address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"),
        token0_symbol: "WBTC",
        token0_decimals: 8,
        token1: WETH,
        token1_symbol: "WETH",
        token1_decimals: 18,
        univ2_pair: address!("bb2b8038a1640196fbe3e38816f3e67cba72d940"),
        sushi_pair: address!("ceff51756c56ceffca006cd410b03ffc46dd3a58"),
        fee_bps_each: 30,
    },
    PairConfig {
        name: "LINK/WETH",
        token0: address!("514910771AF9Ca656af840dff83E8264EcF986CA"),
        token0_symbol: "LINK",
        token0_decimals: 18,
        token1: WETH,
        token1_symbol: "WETH",
        token1_decimals: 18,
        univ2_pair: address!("a2107fa5b38d9bbd2c461d6edf11b11a50f6b974"),
        sushi_pair: address!("c40d16476380e4037e6b1a2594caf6a6cc8da967"),
        fee_bps_each: 30,
    },
];

/// Build calldata for `AtomicArbExecutor.executeMorphoFlashArb` for a 2-hop
/// constant-product cycle (UniV2 <-> SushiSwap) using Morpho Blue's 0% flash loan.
#[allow(dead_code)]
pub fn encode_two_hop_flash_arb(
    executor: Address,
    loan_token: Address,
    loan_amount: U256,
    pool_a: Address,
    pool_a_mid_is_token1: bool,
    mid_amount_out: U256,
    pool_b: Address,
    pool_b_base_is_token1: bool,
    final_amount_out: U256,
    min_profit: U256,
    bribe_wei: U256,
    deadline: u64,
    unwrap_weth: bool,
) -> Vec<u8> {
    let transfer_data = crate::abi::IERC20Meta::transferCall {
        to: pool_a,
        amount: loan_amount,
    }
    .abi_encode();

    let (a_out0, a_out1) = if pool_a_mid_is_token1 {
        (U256::ZERO, mid_amount_out)
    } else {
        (mid_amount_out, U256::ZERO)
    };
    let swap_a_data = IUniswapV2Pair::swapCall {
        amount0Out: a_out0,
        amount1Out: a_out1,
        to: pool_b,
        data: Bytes::new(),
    }
    .abi_encode();

    let (b_out0, b_out1) = if pool_b_base_is_token1 {
        (U256::ZERO, final_amount_out)
    } else {
        (final_amount_out, U256::ZERO)
    };
    let swap_b_data = IUniswapV2Pair::swapCall {
        amount0Out: b_out0,
        amount1Out: b_out1,
        to: executor,
        data: Bytes::new(),
    }
    .abi_encode();

    let plan = ArbPlan {
        profitToken: loan_token,
        minProfit: min_profit,
        bribeWei: bribe_wei,
        deadline: U256::from(deadline),
        unwrapWethForBribe: unwrap_weth,
        steps: vec![
            CallStep {
                target: loan_token,
                value: U256::ZERO,
                data: Bytes::from(transfer_data),
            },
            CallStep {
                target: pool_a,
                value: U256::ZERO,
                data: Bytes::from(swap_a_data),
            },
            CallStep {
                target: pool_b,
                value: U256::ZERO,
                data: Bytes::from(swap_b_data),
            },
        ],
    };

    IAtomicArbExecutor::executeMorphoFlashArbCall {
        loanToken: loan_token,
        loanAmount: loan_amount,
        plan,
    }
    .abi_encode()
}

pub async fn scan_once(rpc: &RpcClient, est_gas: u64, min_net_bps: f64) -> Result<()> {
    let get_reserves_data = IUniswapV2Pair::getReservesCall {}.abi_encode();
    let mut calls = Vec::with_capacity(2 + PAIRS.len() * 2);
    calls.push(JsonRpcRequest::new(0, "eth_blockNumber", serde_json::json!([])));
    calls.push(JsonRpcRequest::new(1, "eth_gasPrice", serde_json::json!([])));

    let mut cid = 2usize;
    let mut ids = Vec::with_capacity(PAIRS.len());
    for p in PAIRS {
        calls.push(JsonRpcRequest::eth_call(cid, p.univ2_pair, &get_reserves_data));
        let u_id = cid;
        cid += 1;
        calls.push(JsonRpcRequest::eth_call(cid, p.sushi_pair, &get_reserves_data));
        let s_id = cid;
        cid += 1;
        ids.push((p, u_id, s_id));
    }

    let res = rpc.batch(&calls, 40).await?;
    let block_num = res
        .get(&0)
        .and_then(|v| v.as_ref())
        .and_then(crate::rpc::parse_hex_u64)
        .unwrap_or(0);
    let gas_price_wei = res
        .get(&1)
        .and_then(|v| v.as_ref())
        .and_then(crate::rpc::parse_hex_u256)
        .unwrap_or(U256::ZERO);
    let gas_gwei = u256_to_f64(gas_price_wei, 9);
    let est_gas_cost_wei = gas_price_wei * U256::from(est_gas);
    let est_gas_eth = u256_to_f64(est_gas_cost_wei, 18);

    let ts = Local::now().format("%H:%M:%S");
    println!(
        "[{ts}] block={block_num} gas={gas_gwei:.4} gwei est_2hop_gas={est_gas_eth:.6} ETH (RUST / SHADOW / READ-ONLY)"
    );
    println!(
        "  {:<12} {:>14} {:>14} {:>11} {:>13} {:>16} {}",
        "Pair", "UniV2", "Sushi", "Gross(bps)", "Net-Fee(bps)", "OptProfit(WETH)", "Status"
    );
    println!("  {}", "-".repeat(98));

    for (p, u_id, s_id) in ids {
        let u_bytes = res.get(&u_id).and_then(|v| v.as_ref()).and_then(parse_hex_bytes);
        let s_bytes = res.get(&s_id).and_then(|v| v.as_ref()).and_then(parse_hex_bytes);
        let (Some(ub), Some(sb)) = (u_bytes, s_bytes) else {
            continue;
        };
        let Ok(ur) = IUniswapV2Pair::getReservesCall::abi_decode_returns(&ub) else {
            continue;
        };
        let Ok(sr) = IUniswapV2Pair::getReservesCall::abi_decode_returns(&sb) else {
            continue;
        };

        let u_r0 = U256::from(ur.reserve0);
        let u_r1 = U256::from(ur.reserve1);
        let s_r0 = U256::from(sr.reserve0);
        let s_r1 = U256::from(sr.reserve1);
        let p_u = spot_price(u_r0, u_r1, p.token0_decimals, p.token1_decimals);
        let p_s = spot_price(s_r0, s_r1, p.token0_decimals, p.token1_decimals);
        if p_u == 0.0 || p_s == 0.0 {
            continue;
        }

        let (low, high, direction) = if p_u < p_s {
            (p_u, p_s, "UniV2->Sushi")
        } else {
            (p_s, p_u, "Sushi->UniV2")
        };
        let gross_bps = ((high - low) / low) * 10_000.0;
        let net_after_fees_bps = gross_bps - (p.fee_bps_each as f64 * 2.0);

        // Compute exact integer optimal WETH-based round-trip arbitrage profit
        let (u_base, u_mid, s_base, s_mid) = if p.token0 == WETH {
            (u_r0, u_r1, s_r0, s_r1)
        } else {
            (u_r1, u_r0, s_r1, s_r0)
        };
        let opt_a = find_optimal_v2_arb(u_base, u_mid, p.fee_bps_each, s_mid, s_base, p.fee_bps_each);
        let opt_b = find_optimal_v2_arb(s_base, s_mid, p.fee_bps_each, u_mid, u_base, p.fee_bps_each);
        let best_opt = match (opt_a, opt_b) {
            (Some(a), Some(b)) => Some(if a.gross_profit >= b.gross_profit { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let (opt_str, status) = match best_opt {
            Some(q) if q.gross_profit > est_gas_cost_wei && net_after_fees_bps >= min_net_bps => (
                format!("{:+.6}", u256_to_f64(q.gross_profit, 18)),
                format!("ARB! ({direction}, in={:.4} WETH)", u256_to_f64(q.optimal_amount_in, 18)),
            ),
            Some(q) => (
                format!("{:+.6}", u256_to_f64(q.gross_profit, 18)),
                "gas>profit".to_string(),
            ),
            None => (
                "0.000000".to_string(),
                if net_after_fees_bps >= min_net_bps {
                    format!("SIGNAL ({direction})")
                } else {
                    "no-arb".to_string()
                },
            ),
        };

        let fmt_u = if p_u < 1.0 { format!("{p_u:.8}") } else { format!("{p_u:.4}") };
        let fmt_s = if p_s < 1.0 { format!("{p_s:.8}") } else { format!("{p_s:.4}") };
        println!(
            "  {:<12} {:>14} {:>14} {:>11.2} {:>13.2} {:>16} {}",
            p.name, fmt_u, fmt_s, gross_bps, net_after_fees_bps, opt_str, status
        );
    }
    println!();
    Ok(())
}

pub async fn run_loop(rpc: &RpcClient, interval_secs: u64, est_gas: u64, min_net_bps: f64, once: bool) -> Result<()> {
    loop {
        if let Err(err) = scan_once(rpc, est_gas, min_net_bps).await {
            eprintln!("[warn] pool scan error: {err:#}");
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
