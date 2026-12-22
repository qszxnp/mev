mod abi;
mod arb_bot;
mod bundle;
mod config;
mod cycle_bot;
mod cycle_venues;
mod hook_bot;
mod liquidation_bot;
mod liquidation_monitor;
mod live;
mod math;
mod mev_share;
mod pool_monitor;
mod rpc;

use alloy_primitives::{Address, U256};
use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use rpc::RpcClient;
use std::str::FromStr;

#[derive(Parser)]
#[command(name = "mev-bot", version, about = "Lightweight Rust MEV arbitrage & liquidation bot (DRY_RUN by default)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Read-only UniV2 vs SushiSwap spread & optimal arb profit monitor
    PoolMonitor {
        #[arg(long)]
        rpc: Option<String>,
        #[arg(long)]
        interval: Option<u64>,
        #[arg(long)]
        once: bool,
    },
    /// End-to-end UniV2/SushiSwap atomic arbitrage bot (simulate + bundle, DRY_RUN default)
    ArbBot {
        #[arg(long)]
        rpc: Option<String>,
        #[arg(long, default_value_t = 1)]
        interval: u64,
        #[arg(long, default_value_t = 450_000)]
        est_gas: u64,
        /// Minimum net profit kept after gas and builder bribe, in ETH/WETH
        #[arg(long, default_value_t = 0.0005)]
        min_profit_eth: f64,
        #[arg(long, default_value_t = 0.5)]
        bribe_ratio: f64,
        /// Address used as eth_call `from` for simulation (defaults to EXECUTOR_ADDRESS / derived from key)
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        once: bool,
        /// Print a summary line for every scanned block
        #[arg(long)]
        verbose: bool,
    },
    /// Multi-hop cycle arbitrage across Uniswap V2/V3/V4, Curve, Fluid, Metric and more (DRY_RUN default)
    CycleBot {
        #[arg(long)]
        rpc: Option<String>,
        /// Maximum legs per cycle (2-4)
        #[arg(long, default_value_t = 4)]
        max_hops: usize,
        /// Net profit kept after gas and bribe, in ETH
        #[arg(long, default_value_t = 0.00003)]
        min_profit_eth: f64,
        /// Share of the net surplus paid to the block builder
        #[arg(long, default_value_t = 0.5)]
        bribe_ratio: f64,
        /// Flash-loan size cap, in ETH or the same value of another token
        #[arg(long, default_value_t = 200.0)]
        max_loan_eth: f64,
        /// How many candidate cycles get an exact on-chain quote per block
        #[arg(long, default_value_t = 10)]
        top_k: usize,
        /// Address used as `from` for simulation (defaults to EXECUTOR_ADDRESS / the configured key)
        #[arg(long)]
        from: Option<String>,
        /// JSON token universe: [{"symbol": "...", "address": "0x..."}]; replaces the built-in list
        #[arg(long)]
        tokens_file: Option<String>,
        /// Leave out the ~490 smaller tokens of Uniswap's default list (fewer RPC requests)
        #[arg(long)]
        no_long_tail: bool,
        /// Ignore pools where a 1% price move absorbs less than this, in ETH
        #[arg(long, default_value_t = 0.01)]
        min_depth_eth: f64,
        /// Watch at most this many pools, deepest first
        #[arg(long, default_value_t = 1200)]
        max_pools: usize,
        /// Venues to leave out, comma separated, named as in the startup line (e.g. metric,bancor2)
        #[arg(long, value_delimiter = ',')]
        skip_venues: Vec<String>,
        /// Live mode stops after this many transactions reverted on chain
        #[arg(long, default_value_t = 3)]
        max_reverts: u32,
        #[arg(long)]
        once: bool,
    },
    /// Arbitrage between new Uniswap V4 pools with a hook and every other venue (DRY_RUN default)
    HookBot {
        #[arg(long)]
        rpc: Option<String>,
        /// Blocks of pool history to read at the first start (7200 = one day)
        #[arg(long, default_value_t = 21_600)]
        lookback: u64,
        /// Examine at most this many unlisted tokens, newest first
        #[arg(long, default_value_t = 1_500)]
        max_tokens: usize,
        /// Really trade. Needs DRY_RUN=false as well; without this flag everything is only simulated
        #[arg(long)]
        live: bool,
        /// Maximum legs per cycle (2-4)
        #[arg(long, default_value_t = 3)]
        max_hops: usize,
        /// Net profit kept after gas and bribe, in ETH
        #[arg(long, default_value_t = 0.0001)]
        min_profit_eth: f64,
        /// Share of the net surplus paid to the block builder
        #[arg(long, default_value_t = 0.5)]
        bribe_ratio: f64,
        /// Flash-loan size cap, in ETH or the same value of another token
        #[arg(long, default_value_t = 50.0)]
        max_loan_eth: f64,
        /// Ignore pools where a 1% price move absorbs less than this, in ETH
        #[arg(long, default_value_t = 0.002)]
        min_depth_eth: f64,
        /// Address used as `from` for simulation (defaults to EXECUTOR_ADDRESS / the configured key)
        #[arg(long)]
        from: Option<String>,
        /// JSON list of the main tokens; replaces the built-in one
        #[arg(long)]
        tokens_file: Option<String>,
        /// Live mode stops after this many transactions reverted on chain
        #[arg(long, default_value_t = 3)]
        max_reverts: u32,
        #[arg(long)]
        once: bool,
    },
    /// Read-only Flashbots MEV-Share SSE pending orderflow listener
    MevShare {
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 0)]
        duration: u64,
        #[arg(long, default_value_t = 0)]
        max_events: usize,
    },
    /// Read-only Aave V3 & Morpho Blue liquidation monitor
    LiqMonitor {
        #[arg(long)]
        rpc: Option<String>,
        #[arg(long, default_value_t = 3500)]
        lookback: u64,
        #[arg(long, default_value_t = 15)]
        interval: u64,
        #[arg(long, default_value_t = 1.10)]
        hf_threshold: f64,
        #[arg(long, default_value_t = 100.0)]
        min_debt_usd: f64,
        #[arg(long, default_value_t = 12)]
        top: usize,
        #[arg(long, default_value_t = 450_000)]
        est_gas: u64,
        #[arg(long)]
        once: bool,
    },
    /// End-to-end Morpho Blue liquidation bot (DRY_RUN by default)
    LiqBot {
        #[arg(long)]
        rpc: Option<String>,
        /// How many blocks of borrow logs to read back at startup (old blocks need an archive node)
        #[arg(long, default_value_t = 120)]
        lookback: u64,
        /// Also quote positions close to liquidation, without executing them
        #[arg(long)]
        check_near: bool,
        #[arg(long, default_value_t = 6)]
        max_quotes: usize,
        /// Share of the net surplus paid to the block builder
        #[arg(long, default_value_t = 0.5)]
        bribe_ratio: f64,
        /// Minimum net profit in USD required to send a liquidation bundle
        #[arg(long, default_value_t = 0.50)]
        min_net_usd: f64,
        /// Live mode stops after this many transactions reverted on chain
        #[arg(long, default_value_t = 3)]
        max_reverts: u32,
        #[arg(long)]
        once: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load();

    match cli.command {
        Commands::PoolMonitor { rpc, interval, once } => {
            let url = rpc.unwrap_or_else(|| cfg.rpc_http_url.clone());
            let client = RpcClient::new(url)?;
            pool_monitor::run_loop(
                &client,
                interval.unwrap_or(cfg.poll_interval_seconds),
                cfg.estimated_swap_gas,
                cfg.min_spread_bps,
                once,
            )
            .await
        }
        Commands::ArbBot {
            rpc,
            interval,
            est_gas,
            min_profit_eth,
            bribe_ratio,
            from,
            once,
            verbose,
        } => {
            let url = rpc.unwrap_or_else(|| cfg.rpc_http_url.clone());
            let client = RpcClient::new(url)?;
            let sim_from = match from {
                Some(s) => Some(Address::from_str(s.trim()).map_err(|e| anyhow::anyhow!("invalid --from: {e}"))?),
                None => None,
            };
            let min_keep_wei = eth_to_wei(min_profit_eth);
            arb_bot::run_loop(
                &client,
                &cfg,
                interval,
                est_gas,
                min_keep_wei,
                bribe_ratio,
                sim_from,
                once,
                verbose,
            )
            .await
        }
        Commands::CycleBot {
            rpc,
            max_hops,
            min_profit_eth,
            bribe_ratio,
            max_loan_eth,
            top_k,
            from,
            tokens_file,
            no_long_tail,
            min_depth_eth,
            max_pools,
            skip_venues,
            max_reverts,
            once,
        } => {
            let client = RpcClient::new(rpc.unwrap_or_else(|| cfg.rpc_http_url.clone()))?;
            let sim_from = from
                .map(|s| Address::from_str(s.trim()).map_err(|e| anyhow::anyhow!("invalid --from: {e}")))
                .transpose()?;
            let opts = cycle_bot::Options {
                max_hops: max_hops.clamp(2, cycle_bot::MAX_HOPS),
                min_keep_wei: eth_to_wei(min_profit_eth),
                bribe_ratio,
                max_loan: eth_to_wei(max_loan_eth),
                top_k: top_k.max(1),
                sim_from,
                tokens_file,
                long_tail: !no_long_tail,
                min_depth_eth,
                max_pools,
                skip_venues,
                max_reverts: max_reverts.max(1),
                once,
                hooks: None,
            };
            cycle_bot::run(&client, &cfg, &opts).await
        }
        Commands::HookBot {
            rpc,
            lookback,
            max_tokens,
            live,
            max_hops,
            min_profit_eth,
            bribe_ratio,
            max_loan_eth,
            min_depth_eth,
            from,
            tokens_file,
            max_reverts,
            once,
        } => {
            let client = RpcClient::new(rpc.unwrap_or_else(|| cfg.rpc_http_url.clone()))?;
            let sim_from = from
                .map(|s| Address::from_str(s.trim()).map_err(|e| anyhow::anyhow!("invalid --from: {e}")))
                .transpose()?;
            let opts = cycle_bot::Options {
                max_hops: max_hops.clamp(2, cycle_bot::MAX_HOPS),
                min_keep_wei: eth_to_wei(min_profit_eth),
                bribe_ratio,
                max_loan: eth_to_wei(max_loan_eth),
                top_k: 10,
                sim_from,
                tokens_file,
                long_tail: false,
                min_depth_eth,
                max_pools: 1_500,
                skip_venues: Vec::new(),
                max_reverts: max_reverts.max(1),
                once,
                hooks: Some(hook_bot::Options { lookback, max_tokens }),
            };
            let mut cfg = cfg;
            cfg.dry_run |= !live;
            cycle_bot::run(&client, &cfg, &opts).await
        }
        Commands::MevShare {
            url,
            all,
            duration,
            max_events,
        } => {
            let endpoint = url.unwrap_or_else(|| cfg.mev_share_sse_url.clone());
            mev_share::listen(&endpoint, all, duration, max_events).await
        }
        Commands::LiqMonitor {
            rpc,
            lookback,
            interval,
            hf_threshold,
            min_debt_usd,
            top,
            est_gas,
            once,
        } => {
            let url = rpc.unwrap_or_else(|| cfg.rpc_http_url.clone());
            let client = RpcClient::new(url)?;
            liquidation_monitor::run_loop(
                &client,
                &cfg,
                lookback,
                interval,
                hf_threshold,
                min_debt_usd,
                top,
                est_gas,
                once,
            )
            .await
        }
        Commands::LiqBot {
            rpc,
            lookback,
            check_near,
            max_quotes,
            bribe_ratio,
            min_net_usd,
            max_reverts,
            once,
        } => {
            let client = RpcClient::new(rpc.unwrap_or_else(|| cfg.rpc_http_url.clone()))?;
            let opts = liquidation_bot::Options {
                check_near,
                max_quotes: max_quotes.max(1),
                bribe_ratio,
                min_net_usd: min_net_usd.max(0.0),
                lookback,
                max_reverts: max_reverts.max(1),
                once,
            };
            liquidation_bot::run(&client, &cfg, &opts).await
        }
    }
}

/// Convert an ETH/WETH float amount (e.g. 0.0005) to wei with 18 decimals.
fn eth_to_wei(eth: f64) -> U256 {
    if !eth.is_finite() || eth <= 0.0 {
        return U256::ZERO;
    }
    let wei = (eth * 1e18).round();
    let s = format!("{wei:.0}");
    U256::from_str_radix(&s, 10).unwrap_or(U256::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_eth_to_wei() {
        assert_eq!(eth_to_wei(0.0005), U256::from(500_000_000_000_000u64));
        assert_eq!(eth_to_wei(-1.0), U256::ZERO);
    }
}
