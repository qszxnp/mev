use crate::abi::{
    AaveLiqPlan, IAaveOracle, IERC20Meta, ILiquidationExecutor, IUniswapV2Pair, IWETH9,
    MorphoLiqPlan, AAVE_ORACLE, KYBER_ROUTER_V2, WETH,
};
use crate::bundle::{sign_eip1559_tx, FlashbotsBundleClient};
use crate::config::Config;
use crate::liquidation_monitor::{
    collect_aave_candidates, collect_morpho_positions, discover_resilient, load_token_cache,
    load_watchlist, save_token_cache, save_watchlist, scan_aave_positions, short_addr,
    AaveCandidate, MorphoCandidate,
};
use crate::math::u256_to_f64;
use crate::rpc::{parse_hex_u256, RpcClient};
use alloy_primitives::{address, keccak256, Address, Bytes, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use anyhow::{anyhow, Result};
use chrono::Local;
use reqwest::Client;
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const KYBER_BASE_URL: &str = "https://aggregator-api.kyberswap.com/ethereum/api/v1";
/// Uniswap V2 USDC/WETH pair (token0=USDC 6d, token1=WETH 18d) for ETH/USD pricing.
const UNI_USDC_WETH: Address = address!("b4e16d0168e52d35cacd2c6185b44281ec28c9dc");

fn json_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| x.as_f64())
    })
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

fn bytes_to_u256(b: &[u8]) -> U256 {
    if b.len() >= 32 {
        U256::from_be_slice(&b[..32])
    } else {
        U256::ZERO
    }
}

/// Spot ETH price in USD from Uniswap V2 USDC/WETH reserves (no external API).
async fn eth_price_usd(rpc: &RpcClient) -> Option<f64> {
    let data = IUniswapV2Pair::getReservesCall {}.abi_encode();
    let bytes = rpc.eth_call_raw(None, UNI_USDC_WETH, &data).await.ok()?;
    let r = IUniswapV2Pair::getReservesCall::abi_decode_returns(&bytes).ok()?;
    let usdc = u256_to_f64(U256::from(r.reserve0), 6);
    let weth = u256_to_f64(U256::from(r.reserve1), 18);
    if weth <= 0.0 || usdc <= 0.0 {
        None
    } else {
        Some(usdc / weth)
    }
}

async fn token_price_usd(rpc: &RpcClient, token: Address, eth_usd: f64) -> f64 {
    if token == WETH {
        return eth_usd;
    }
    if let Ok(raw) = rpc
        .eth_call_raw(
            None,
            AAVE_ORACLE,
            &IAaveOracle::getAssetPriceCall { asset: token }.abi_encode(),
        )
        .await
    {
        if raw.len() >= 32 {
            let p = u256_to_f64(bytes_to_u256(&raw), 8);
            if p > 0.0 {
                return p;
            }
        }
    }
    0.0
}

async fn kyber_get_route(
    http: &Client,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Option<Value> {
    let url = format!(
        "{KYBER_BASE_URL}/routes?tokenIn={token_in:#x}&tokenOut={token_out:#x}&amountIn={amount_in}"
    );
    for _ in 0..3 {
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
        tokio::time::sleep(Duration::from_millis(900)).await;
    }
    None
}

async fn kyber_build_calldata(
    http: &Client,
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
    for _ in 0..3 {
        let resp = match http
            .post(format!("{KYBER_BASE_URL}/route/build"))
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
        tokio::time::sleep(Duration::from_millis(900)).await;
    }
    None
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

fn receipt_field_u256(rc: &Value, key: &str) -> U256 {
    rc.get(key).and_then(parse_hex_u256).unwrap_or(U256::ZERO)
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

async fn sweep_token(
    rpc: &RpcClient,
    cfg: &Config,
    signer: &PrivateKeySigner,
    executor_addr: Address,
    token: Address,
    symbol: &str,
    decimals: u8,
) {
    let bal_bytes = match rpc
        .eth_call_raw(
            None,
            token,
            &IERC20Meta::balanceOfCall {
                account: executor_addr,
            }
            .abi_encode(),
        )
        .await
    {
        Ok(b) => b,
        Err(_) => return,
    };
    let bal = IERC20Meta::balanceOfCall::abi_decode_returns(&bal_bytes).unwrap_or(U256::ZERO);
    if bal.is_zero() {
        return;
    }
    let data = ILiquidationExecutor::withdrawERC20Call {
        token,
        to: signer.address(),
        amount: bal,
    }
    .abi_encode();
    match send_owner_tx(rpc, cfg, signer, executor_addr, data, 150_000).await {
        Ok(h) => println!(
            "    [利润提取] {} {} 从执行合约提到钱包 tx={}",
            u256_to_f64(bal, decimals),
            symbol,
            h
        ),
        Err(e) => {
            println!("    [利润提取] 提取失败(资金仍在执行合约): {e:#}");
            return;
        }
    }
    if token == WETH {
        let wdata = IWETH9::withdrawCall { wad: bal }.abi_encode();
        match send_owner_tx(rpc, cfg, signer, WETH, wdata, 100_000).await {
            Ok(h) => println!("    [利润提取] WETH 解包为 ETH tx={h}"),
            Err(e) => println!("    [利润提取] WETH 解包失败: {e:#}"),
        }
    }
}

async fn submit_and_wait(
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    signer: &PrivateKeySigner,
    executor_addr: Address,
    tx_data: Vec<u8>,
    gas_limit: u64,
    max_fee: U256,
    bribe_wei: U256,
    target_block: u64,
    loan_tok: Address,
    loan_symbol: &str,
    loan_dec: u8,
    coll_tok: Address,
    coll_symbol: &str,
    coll_dec: u8,
    profit_token: U256,
    eth_usd: f64,
) -> Result<()> {
    let nonce = rpc.tx_count_pending(signer.address()).await?;
    let max_fee_u128: u128 = max_fee.try_into().unwrap_or(1_000_000_000);
    let max_priority = if bribe_wei.is_zero() {
        50_000_000u128 // 0.05 gwei
    } else {
        0u128
    };
    let raw_tx = sign_eip1559_tx(
        &cfg.executor_private_key,
        cfg.chain_id,
        nonce,
        executor_addr,
        U256::ZERO,
        gas_limit,
        max_fee_u128,
        max_priority,
        Bytes::from(tx_data),
    )?;
    let raw_bytes = alloy_primitives::hex::decode(raw_tx.trim_start_matches("0x")).unwrap_or_default();
    let tx_hash = format!("{:#x}", keccak256(&raw_bytes));
    println!(
        "    [套利执行] 提交私有Bundle tx={} targetBlock={} nonce={} bribeWei={}",
        tx_hash, target_block, nonce, bribe_wei
    );
    let results = bundle_client
        .send_bundle_to_relays(&cfg.relay_urls, &[raw_tx], target_block, None)
        .await;
    for (url, res) in results {
        match res {
            Ok(v) => println!("    [Relay] {url}: {v}"),
            Err(e) => println!("    [Relay] {url} 提交失败: {e:#}"),
        }
    }
    if let Some(rc) = wait_receipt(rpc, &tx_hash, 32).await {
        let status = receipt_field_u256(&rc, "status");
        let gas_used = receipt_field_u256(&rc, "gasUsed");
        let eff_price = receipt_field_u256(&rc, "effectiveGasPrice");
        let gas_fee_eth = u256_to_f64(gas_used * eff_price, 18);
        if status == U256::from(1u64) {
            let profit_human = u256_to_f64(profit_token, loan_dec);
            let price = token_price_usd(rpc, loan_tok, eth_usd).await;
            let price = if price > 0.0 { price } else { 0.0 };
            println!(
                "    [套利结果] ✅ 清算成功! tx={} block={} gasUsed={} gasFee={:.8} ETH 预计利润={:.6} {} (~${:.2})",
                tx_hash,
                receipt_field_u256(&rc, "blockNumber"),
                gas_used,
                gas_fee_eth,
                profit_human,
                loan_symbol,
                profit_human * price
            );
            sweep_token(rpc, cfg, signer, executor_addr, loan_tok, loan_symbol, loan_dec).await;
            if coll_tok != loan_tok {
                sweep_token(rpc, cfg, signer, executor_addr, coll_tok, coll_symbol, coll_dec).await;
            }
        } else {
            println!(
                "    [套利结果] ❌ 交易上链但回滚 tx={} gasUsed={} 损失Gas={:.8} ETH",
                tx_hash, gas_used, gas_fee_eth
            );
        }
    } else {
        println!("    [套利结果] ⏳ Bundle 未在目标区块被打包（未消耗Gas），继续监控");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_morpho(
    http: &Client,
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    cand: &MorphoCandidate,
    latest_block: u64,
    base_fee: U256,
    eth_usd: f64,
    check_only_mode: bool,
    bribe_ratio: f64,
    min_net_usd: f64,
    est_gas_units: u64,
) -> Result<()> {
    let pair = format!("{}/{}", cand.col_symbol, cand.loan_symbol);
    let Some(route) =
        kyber_get_route(http, cand.col_tok, cand.loan_tok, cand.est_seized_col).await
    else {
        println!(
            "  [跳过] {pair:<18} {} HF={:.4} | 无 KyberSwap 兑换路由",
            short_addr(&cand.borrower_str),
            cand.hf
        );
        return Ok(());
    };
    let quote_out = route
        .get("amountOut")
        .and_then(|v| v.as_str())
        .and_then(|s| U256::from_str_radix(s, 10).ok())
        .unwrap_or(U256::ZERO);
    let out_human = u256_to_f64(quote_out, cand.loan_dec);
    let seized_human = u256_to_f64(cand.est_seized_col, cand.col_dec);
    let debt_human = u256_to_f64(cand.est_repaid_loan, cand.loan_dec);
    let mut loan_price = token_price_usd(rpc, cand.loan_tok, eth_usd).await;
    if loan_price <= 0.0 {
        let out_usd = json_f64(&route, "amountOutUsd").unwrap_or(0.0);
        if out_human > 0.0 && out_usd > 0.0 {
            loan_price = out_usd / out_human;
        }
    }
    if loan_price <= 0.0 {
        loan_price = 1.0;
    }
    let quote_pnl_usd = (out_human - debt_human) * loan_price;
    let tag = if cand.hf < 1.0 { "发现清算机会" } else { "接近清算报价" };
    println!(
        "  [{tag}] {pair:<18} 借款人={} HF={:.4} | 没收={:.4} {} 预计换得={:.4} {} 需偿还≈{:.4} {} | 报价毛利≈{:+.4} {} (~${:+.2})",
        short_addr(&cand.borrower_str),
        cand.hf,
        seized_human,
        cand.col_symbol,
        out_human,
        cand.loan_symbol,
        debt_human,
        cand.loan_symbol,
        out_human - debt_human,
        cand.loan_symbol,
        quote_pnl_usd
    );
    if check_only_mode || cand.hf >= 1.0 {
        return Ok(());
    }
    if quote_pnl_usd <= 0.0 {
        println!("    [跳过] 聚合器报价毛利为负，无法覆盖偿还，放弃（未消耗Gas）");
        return Ok(());
    }
    if cfg.executor_contract_address.is_empty() {
        return Err(anyhow!("缺少 EXECUTOR_CONTRACT_ADDRESS (LiquidationExecutor 地址)"));
    }
    let executor_addr = Address::from_str(&cfg.executor_contract_address)?;
    let signer: PrivateKeySigner = cfg.executor_private_key.parse()?;
    let from_addr = signer.address();
    let Some((router_addr, swap_calldata)) =
        kyber_build_calldata(http, &route, executor_addr, 30).await
    else {
        println!("    [跳过] 构建 KyberSwap calldata 失败");
        return Ok(());
    };
    if router_addr != KYBER_ROUTER_V2 {
        println!("    [跳过] 非预期路由合约 {router_addr:#x}");
        return Ok(());
    }
    let (seized_assets, repaid_shares) = if cand.use_repaid_shares {
        (U256::ZERO, cand.borrow_shares)
    } else {
        (cand.est_seized_col, U256::ZERO)
    };
    let make_plan = |min_profit: U256, bribe_wei: U256, unwrap: bool| MorphoLiqPlan {
        params: cand.market_params.clone(),
        borrower: cand.borrower,
        seizedAssets: seized_assets,
        repaidShares: repaid_shares,
        swapRouter: router_addr,
        swapCalldata: swap_calldata.clone(),
        minProfit: min_profit,
        bribeWei: bribe_wei,
        deadline: U256::from(latest_block + 2),
        unwrapWethForBribe: unwrap,
    };

    // 1) Zero-profit eth_call probe: measures exact on-chain profit / catches any revert before spending gas.
    let prelim = make_plan(U256::ZERO, U256::ZERO, false);
    let prelim_data = ILiquidationExecutor::liquidateMorphoCall { plan: prelim }.abi_encode();
    let sim_bytes = match rpc
        .eth_call_raw_at(Some(from_addr), executor_addr, &prelim_data, "latest", None)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            println!("    [清算模拟] 不可行（仅 eth_call 模拟，未上链不消耗Gas）: {e:#}");
            return Ok(());
        }
    };
    let actual_profit = bytes_to_u256(&sim_bytes);
    let profit_human = u256_to_f64(actual_profit, cand.loan_dec);
    let profit_usd = profit_human * loan_price;
    let est = rpc
        .estimate_gas(Some(from_addr), executor_addr, &prelim_data)
        .await
        .unwrap_or(est_gas_units);
    let gas_limit = (est * 125 / 100) + 50_000;
    let max_fee = (base_fee * U256::from(2u64)).max(U256::from(1_000_000u64)) + U256::from(1_000_000u64);
    let gas_cost_usd = u256_to_f64(U256::from(gas_limit) * max_fee, 18) * eth_usd;
    println!(
        "    [清算模拟] 链上实测利润={:.6} {} (~${:.2}) | gas≈{} (${:.3})",
        profit_human, cand.loan_symbol, profit_usd, gas_limit, gas_cost_usd
    );
    if profit_usd <= gas_cost_usd {
        println!("    [跳过] 实测利润不足以覆盖 Gas");
        return Ok(());
    }
    let net_usd = profit_usd - gas_cost_usd;
    if net_usd < min_net_usd {
        println!(
            "    [跳过] 实测净利 ${:.2} 低于阈值 ${:.2}",
            net_usd, min_net_usd
        );
        return Ok(());
    }
    let threshold_usd = gas_cost_usd + min_net_usd;
    let min_profit_token = usd_to_token_raw(threshold_usd, loan_price, cand.loan_dec);
    if min_profit_token > actual_profit {
        println!("    [跳过] minProfit 超过实测利润");
        return Ok(());
    }
    let surplus_usd = (net_usd - min_net_usd).max(0.0);
    let bribe_usd = surplus_usd * bribe_ratio.clamp(0.0, 0.95);
    let is_weth = cand.loan_tok == WETH;
    let (bribe_wei, unwrap_weth, min_profit_final) = if is_weth {
        let max_bribe = actual_profit.saturating_sub(min_profit_token);
        let desired = U256::min(f64_to_wei(bribe_usd / eth_usd.max(1.0)), max_bribe);
        (desired, !desired.is_zero(), min_profit_token + desired)
    } else {
        let eth_bal = rpc.balance(executor_addr).await.unwrap_or(U256::ZERO);
        let desired = U256::min(f64_to_wei(bribe_usd / eth_usd.max(1.0)), eth_bal);
        (desired, false, min_profit_token)
    };
    if min_profit_final > actual_profit {
        println!("    [跳过] minProfit + bribe 超过实测利润");
        return Ok(());
    }

    // 2) Final plan simulation
    let final_plan = make_plan(min_profit_final, bribe_wei, unwrap_weth);
    let tx_data = ILiquidationExecutor::liquidateMorphoCall {
        plan: final_plan,
    }
    .abi_encode();
    match rpc
        .eth_call_raw_at(Some(from_addr), executor_addr, &tx_data, "latest", None)
        .await
    {
        Ok(b) => {
            println!(
                "    [清算执行] 二次模拟通过: profit={} minProfit={} bribe={} -> 开始提交",
                bytes_to_u256(&b),
                min_profit_final,
                bribe_wei
            );
        }
        Err(e) => {
            println!("    [清算执行] 二次模拟失败，放弃: {e:#}");
            return Ok(());
        }
    }
    if cfg.liq_dry_run {
        println!("    [DRY_RUN] LIQ_DRY_RUN=true，只模拟不发送。设置 LIQ_DRY_RUN=false 开启实盘。");
        return Ok(());
    }
    submit_and_wait(
        rpc,
        cfg,
        bundle_client,
        &signer,
        executor_addr,
        tx_data,
        gas_limit,
        max_fee,
        bribe_wei,
        latest_block + 1,
        cand.loan_tok,
        &cand.loan_symbol,
        cand.loan_dec,
        cand.col_tok,
        &cand.col_symbol,
        cand.col_dec,
        actual_profit,
        eth_usd,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_aave(
    http: &Client,
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    cand: &AaveCandidate,
    latest_block: u64,
    base_fee: U256,
    eth_usd: f64,
    check_only_mode: bool,
    bribe_ratio: f64,
    min_net_usd: f64,
    est_gas_units: u64,
) -> Result<()> {
    let pair = format!("{}/{}", cand.coll_symbol, cand.debt_symbol);
    let Some(route) =
        kyber_get_route(http, cand.collateral_asset, cand.debt_asset, cand.expected_collateral)
            .await
    else {
        println!(
            "  [跳过] Aave {pair:<18} {} HF={:.4} | 无 KyberSwap 兑换路由",
            short_addr(&cand.user),
            cand.hf
        );
        return Ok(());
    };
    let quote_out = route
        .get("amountOut")
        .and_then(|v| v.as_str())
        .and_then(|s| U256::from_str_radix(s, 10).ok())
        .unwrap_or(U256::ZERO);
    let out_human = u256_to_f64(quote_out, cand.debt_dec);
    let cover_human = u256_to_f64(cand.debt_to_cover, cand.debt_dec);
    let coll_human = u256_to_f64(cand.expected_collateral, cand.coll_dec);
    let mut debt_price = token_price_usd(rpc, cand.debt_asset, eth_usd).await;
    if debt_price <= 0.0 {
        let out_usd = json_f64(&route, "amountOutUsd").unwrap_or(0.0);
        if out_human > 0.0 && out_usd > 0.0 {
            debt_price = out_usd / out_human;
        }
    }
    if debt_price <= 0.0 {
        debt_price = 1.0;
    }
    let quote_pnl_usd = (out_human - cover_human) * debt_price;
    let tag = if cand.hf < 1.0 { "发现清算机会" } else { "接近清算报价" };
    println!(
        "  [{tag}] Aave {pair:<18} 借款人={} HF={:.4} | 偿还={:.4} {} 没收≈{:.4} {} 预计换得={:.4} {} | 报价毛利≈{:+.4} {} (~${:+.2})",
        short_addr(&cand.user),
        cand.hf,
        cover_human,
        cand.debt_symbol,
        coll_human,
        cand.coll_symbol,
        out_human,
        cand.debt_symbol,
        out_human - cover_human,
        cand.debt_symbol,
        (out_human - cover_human) * debt_price
    );
    if check_only_mode || cand.hf >= 1.0 {
        return Ok(());
    }
    if quote_pnl_usd <= 0.0 {
        println!("    [跳过] 聚合器报价毛利为负，无法覆盖偿还，放弃（未消耗Gas）");
        return Ok(());
    }
    if cfg.executor_contract_address.is_empty() {
        return Err(anyhow!("缺少 EXECUTOR_CONTRACT_ADDRESS (LiquidationExecutor 地址)"));
    }
    let executor_addr = Address::from_str(&cfg.executor_contract_address)?;
    let signer: PrivateKeySigner = cfg.executor_private_key.parse()?;
    let from_addr = signer.address();
    let Some((router_addr, swap_calldata)) =
        kyber_build_calldata(http, &route, executor_addr, 50).await
    else {
        println!("    [跳过] 构建 KyberSwap calldata 失败");
        return Ok(());
    };
    if router_addr != KYBER_ROUTER_V2 {
        println!("    [跳过] 非预期路由合约 {router_addr:#x}");
        return Ok(());
    }
    let make_plan = |min_profit: U256, bribe_wei: U256, unwrap: bool| AaveLiqPlan {
        collateralAsset: cand.collateral_asset,
        debtAsset: cand.debt_asset,
        borrower: cand.borrower,
        debtToCover: cand.debt_to_cover,
        swapRouter: router_addr,
        swapCalldata: swap_calldata.clone(),
        minProfit: min_profit,
        bribeWei: bribe_wei,
        deadline: U256::from(latest_block + 2),
        unwrapWethForBribe: unwrap,
    };

    let prelim = make_plan(U256::ZERO, U256::ZERO, false);
    let prelim_data = ILiquidationExecutor::liquidateAaveCall { plan: prelim }.abi_encode();
    let sim_bytes = match rpc
        .eth_call_raw_at(Some(from_addr), executor_addr, &prelim_data, "latest", None)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            println!("    [清算模拟] 不可行（仅 eth_call 模拟，未上链不消耗Gas）: {e:#}");
            return Ok(());
        }
    };
    let actual_profit = bytes_to_u256(&sim_bytes);
    let profit_human = u256_to_f64(actual_profit, cand.debt_dec);
    let profit_usd = profit_human * debt_price;
    let est = rpc
        .estimate_gas(Some(from_addr), executor_addr, &prelim_data)
        .await
        .unwrap_or(est_gas_units);
    let gas_limit = (est * 125 / 100) + 50_000;
    let max_fee = (base_fee * U256::from(2u64)).max(U256::from(1_000_000u64)) + U256::from(1_000_000u64);
    let gas_cost_usd = u256_to_f64(U256::from(gas_limit) * max_fee, 18) * eth_usd;
    println!(
        "    [清算模拟] 链上实测利润={:.6} {} (~${:.2}) | gas≈{} (${:.3})",
        profit_human, cand.debt_symbol, profit_usd, gas_limit, gas_cost_usd
    );
    if profit_usd <= gas_cost_usd {
        println!("    [跳过] 实测利润不足以覆盖 Gas");
        return Ok(());
    }
    let net_usd = profit_usd - gas_cost_usd;
    if net_usd < min_net_usd {
        println!(
            "    [跳过] 实测净利 ${:.2} 低于阈值 ${:.2}",
            net_usd, min_net_usd
        );
        return Ok(());
    }
    let threshold_usd = gas_cost_usd + min_net_usd;
    let min_profit_token = usd_to_token_raw(threshold_usd, debt_price, cand.debt_dec);
    if min_profit_token > actual_profit {
        println!("    [跳过] minProfit 超过实测利润");
        return Ok(());
    }
    let surplus_usd = (net_usd - min_net_usd).max(0.0);
    let bribe_usd = surplus_usd * bribe_ratio.clamp(0.0, 0.95);
    let is_weth = cand.debt_asset == WETH;
    let (bribe_wei, unwrap_weth, min_profit_final) = if is_weth {
        let max_bribe = actual_profit.saturating_sub(min_profit_token);
        let desired = U256::min(f64_to_wei(bribe_usd / eth_usd.max(1.0)), max_bribe);
        (desired, !desired.is_zero(), min_profit_token + desired)
    } else {
        let eth_bal = rpc.balance(executor_addr).await.unwrap_or(U256::ZERO);
        let desired = U256::min(f64_to_wei(bribe_usd / eth_usd.max(1.0)), eth_bal);
        (desired, false, min_profit_token)
    };
    if min_profit_final > actual_profit {
        println!("    [跳过] minProfit + bribe 超过实测利润");
        return Ok(());
    }
    let final_plan = make_plan(min_profit_final, bribe_wei, unwrap_weth);
    let tx_data = ILiquidationExecutor::liquidateAaveCall {
        plan: final_plan,
    }
    .abi_encode();
    match rpc
        .eth_call_raw_at(Some(from_addr), executor_addr, &tx_data, "latest", None)
        .await
    {
        Ok(b) => println!(
            "    [清算执行] 二次模拟通过: profit={} minProfit={} bribe={} -> 开始提交",
            bytes_to_u256(&b),
            min_profit_final,
            bribe_wei
        ),
        Err(e) => {
            println!("    [清算执行] 二次模拟失败，放弃: {e:#}");
            return Ok(());
        }
    }
    if cfg.liq_dry_run {
        println!("    [DRY_RUN] LIQ_DRY_RUN=true，只模拟不发送。设置 LIQ_DRY_RUN=false 开启实盘。");
        return Ok(());
    }
    submit_and_wait(
        rpc,
        cfg,
        bundle_client,
        &signer,
        executor_addr,
        tx_data,
        gas_limit,
        max_fee,
        bribe_wei,
        latest_block + 1,
        cand.debt_asset,
        &cand.debt_symbol,
        cand.debt_dec,
        cand.collateral_asset,
        &cand.coll_symbol,
        cand.coll_dec,
        actual_profit,
        eth_usd,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_cycle(
    http: &Client,
    rpc: &RpcClient,
    cfg: &Config,
    bundle_client: &FlashbotsBundleClient,
    lookback: u64,
    check_near: bool,
    max_quotes: usize,
    bribe_ratio: f64,
    min_net_usd: f64,
    est_gas_units: u64,
) -> Result<()> {
    let wl_path = cfg.watchlist_path();
    let tc_path = cfg.token_cache_path();
    let mut watchlist = load_watchlist(&wl_path);
    let mut token_cache = load_token_cache(&tc_path);

    let (latest_block, base_fee) = rpc.latest_block_and_base_fee().await?;
    let eth_usd = eth_price_usd(rpc).await.unwrap_or(0.0);
    // publicnode 对落后 head 较远的 eth_getLogs 会要求 archive token；
    // 增量优先扫描上次位置，落后过多时只回看最近 120 个区块，watchlist 已有历史仓位。
    let gap = latest_block.saturating_sub(watchlist.last_scanned_block);
    let from_block = if watchlist.last_scanned_block > 0
        && latest_block > watchlist.last_scanned_block
        && gap <= 120
    {
        watchlist.last_scanned_block + 1
    } else {
        latest_block.saturating_sub(lookback.min(120))
    };

    let log_rpc = RpcClient::new(cfg.log_rpc_url.clone())?;
    let (aave_liqs, morpho_liqs) = discover_resilient(
        &log_rpc,
        from_block,
        latest_block,
        cfg.log_chunk_blocks,
        &mut watchlist,
    )
    .await;

    let morpho_cands =
        collect_morpho_positions(rpc, &watchlist.morpho_positions, 1.04, &mut token_cache).await?;
    let aave_threshold = if check_near { 1.05 } else { 1.0 };
    let aave_max_users = if check_near { max_quotes.max(3) } else { 0 };
    let aave_cands = collect_aave_candidates(
        rpc,
        &watchlist.aave_users,
        aave_threshold,
        100.0,
        aave_max_users,
        &mut token_cache,
    )
    .await?;

    let aave_summary = scan_aave_positions(rpc, &watchlist.aave_users, 1.10, 100.0)
        .await
        .unwrap_or_default();
    save_watchlist(&wl_path, &watchlist)?;
    save_token_cache(&tc_path, &token_cache)?;

    let morpho_live: Vec<&MorphoCandidate> = morpho_cands.iter().filter(|c| c.hf < 1.0).collect();
    let morpho_near: Vec<&MorphoCandidate> = morpho_cands
        .iter()
        .filter(|c| c.hf < 1.04)
        .take(max_quotes)
        .collect();
    let aave_live: Vec<&AaveCandidate> = aave_cands.iter().filter(|c| c.hf < 1.0).collect();
    let aave_near: Vec<&AaveCandidate> = aave_cands
        .iter()
        .filter(|c| c.hf < 1.05)
        .take(max_quotes)
        .collect();

    let ts = Local::now().format("%H:%M:%S");
    let mode = if cfg.liq_dry_run { "DRY_RUN(仅模拟)" } else { "LIVE(实盘)" };
    println!(
        "[{ts}] [清算扫描] mode={mode} block={latest_block} baseFee={:.4}gwei | Morpho: 活跃={} 可清算={} 接近={} | Aave: 可清算={} 接近={} | 最近清算日志: Aave={} Morpho={} | ETH=${:.2}",
        u256_to_f64(base_fee, 9),
        morpho_cands.len(),
        morpho_live.len(),
        morpho_cands.iter().filter(|c| c.hf < 1.04).count(),
        aave_summary.iter().filter(|p| p.hf < 1.0).count(),
        aave_summary.iter().filter(|p| p.hf < 1.10).count(),
        aave_liqs,
        morpho_liqs,
        eth_usd
    );

    // Print near-liquidation watch list (top few)
    if !morpho_live.is_empty() {
        for c in morpho_live.iter().take(5) {
            println!(
                "  [发现清算机会] Morpho {}/{} 借款人={} HF={:.4} 债务≈{:.4} {} 预估计入抵押={:.4} {}",
                c.col_symbol,
                c.loan_symbol,
                short_addr(&c.borrower_str),
                c.hf,
                c.debt_human,
                c.loan_symbol,
                u256_to_f64(c.est_seized_col, c.col_dec),
                c.col_symbol
            );
        }
    } else if !morpho_near.is_empty() {
        let s: Vec<String> = morpho_near
            .iter()
            .take(3)
            .map(|c| {
                format!(
                    "{}/{} {} HF={:.4}",
                    c.col_symbol,
                    c.loan_symbol,
                    short_addr(&c.borrower_str),
                    c.hf
                )
            })
            .collect();
        println!("  [监控] Morpho 接近清算: {}", s.join(" | "));
    }
    if aave_live.is_empty() && !aave_summary.is_empty() {
        let s: Vec<String> = aave_summary
            .iter()
            .take(3)
            .map(|p| format!("{} HF={:.4} debt=${:.0}", short_addr(&p.user), p.hf, p.debt_usd))
            .collect();
        println!("  [监控] Aave 接近清算: {}", s.join(" | "));
    }
    if !aave_live.is_empty() {
        for c in aave_live.iter().take(5) {
            println!(
                "  [发现清算机会] Aave {}/{} 借款人={} HF={:.4} 债务≈{:.2} USD 抵押≈{:.2} USD",
                c.coll_symbol,
                c.debt_symbol,
                short_addr(&c.user),
                c.hf,
                c.debt_usd,
                c.coll_usd
            );
        }
    } else if !aave_near.is_empty() {
        let s: Vec<String> = aave_near
            .iter()
            .take(3)
            .map(|c| {
                format!(
                    "{}/{} {} HF={:.4}",
                    c.coll_symbol,
                    c.debt_symbol,
                    short_addr(&c.user),
                    c.hf
                )
            })
            .collect();
        println!("  [监控] Aave 接近清算: {}", s.join(" | "));
    }

    // Execute live opportunities first; otherwise (if --check-near) quote near ones
    if !morpho_live.is_empty() {
        for c in morpho_live {
            evaluate_morpho(
                http,
                rpc,
                cfg,
                bundle_client,
                c,
                latest_block,
                base_fee,
                eth_usd,
                false,
                bribe_ratio,
                min_net_usd,
                est_gas_units,
            )
            .await?;
        }
    } else if check_near {
        for c in morpho_near {
            evaluate_morpho(
                http,
                rpc,
                cfg,
                bundle_client,
                c,
                latest_block,
                base_fee,
                eth_usd,
                true,
                bribe_ratio,
                min_net_usd,
                est_gas_units,
            )
            .await?;
        }
    }

    if !aave_live.is_empty() {
        for c in aave_live {
            evaluate_aave(
                http,
                rpc,
                cfg,
                bundle_client,
                c,
                latest_block,
                base_fee,
                eth_usd,
                false,
                bribe_ratio,
                min_net_usd,
                est_gas_units,
            )
            .await?;
        }
    } else if check_near {
        for c in aave_near {
            evaluate_aave(
                http,
                rpc,
                cfg,
                bundle_client,
                c,
                latest_block,
                base_fee,
                eth_usd,
                true,
                bribe_ratio,
                min_net_usd,
                est_gas_units,
            )
            .await?;
        }
    }
    println!();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn run_loop(
    rpc: &RpcClient,
    cfg: &Config,
    lookback: u64,
    interval_secs: u64,
    check_near: bool,
    max_quotes: usize,
    bribe_ratio: f64,
    min_net_usd: f64,
    est_gas_units: u64,
    once: bool,
) -> Result<()> {
    let http = Client::builder()
        .user_agent("mev-bot-rs-liq/0.2")
        .timeout(Duration::from_secs(12))
        .build()?;
    let bundle_client = FlashbotsBundleClient::new(cfg)?;
    let mode = if cfg.liq_dry_run { "DRY_RUN(仅模拟)" } else { "LIVE(实盘)" };
    let signer_addr = cfg
        .executor_private_key
        .parse::<PrivateKeySigner>()
        .map(|s| format!("{:#x}", s.address()))
        .unwrap_or_else(|_| "?".to_string());
    println!("======================================================================");
    println!("清算套利程序启动 (Rust)");
    println!("模式: {mode} | 签名钱包: {signer_addr} | 执行合约: {}", cfg.executor_contract_address);
    println!(
        "轮询间隔: {interval_secs}s | 回看区块: {lookback} | 日志RPC: {} (chunk={})",
        cfg.log_rpc_url, cfg.log_chunk_blocks
    );
    println!("Flashbots Relays: {}", cfg.relay_urls.join(", "));
    println!("======================================================================");
    loop {
        if let Err(err) = run_cycle(
            &http,
            rpc,
            cfg,
            &bundle_client,
            lookback,
            check_near,
            max_quotes,
            bribe_ratio,
            min_net_usd,
            est_gas_units,
        )
        .await
        {
            eprintln!("[warn] liquidation cycle error: {err:#}");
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
