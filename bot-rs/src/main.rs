mod abi;
mod arb_bot;
mod bundle;
mod config;
mod liquidation_bot;
mod liquidation_monitor;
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
        #[arg(long, default_value_t = 3500)]
        lookback: u64,
        #[arg(long, default_value_t = 12)]
        interval: u64,
        #[arg(long)]
        check_near: bool,
        #[arg(long, default_value_t = 6)]
        max_quotes: usize,
        #[arg(long, default_value_t = 0.5)]
        bribe_ratio: f64,
        /// Minimum net profit in USD required to send a liquidation bundle
        #[arg(long, default_value_t = 0.50)]
        min_net_usd: f64,
        #[arg(long, default_value_t = 550_000)]
        est_gas: u64,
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
            interval,
            check_near,
            max_quotes,
            bribe_ratio,
            min_net_usd,
            est_gas,
            once,
        } => {
            let url = rpc.unwrap_or_else(|| cfg.rpc_http_url.clone());
            let client = RpcClient::new(url)?;
            liquidation_bot::run_loop(
                &client,
                &cfg,
                lookback,
                interval,
                check_near,
                max_quotes,
                bribe_ratio,
                min_net_usd,
                est_gas,
                once,
            )
            .await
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
