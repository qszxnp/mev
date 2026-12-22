use std::env;
use std::path::PathBuf;

/// Runtime configuration loaded from `.env` (with safe defaults).
///
/// Safety invariant: `dry_run` defaults to `true` so no transaction or Flashbots
/// bundle is ever signed or transmitted unless explicitly disabled locally.
#[derive(Debug, Clone)]
pub struct Config {
    pub base_dir: PathBuf,
    pub dry_run: bool,
    pub liq_dry_run: bool,
    pub log_rpc_url: String,
    pub log_chunk_blocks: u64,
    pub chain_id: u64,
    #[allow(dead_code)]
    pub chain_name: String,
    pub rpc_http_url: String,
    pub rpc_wss_url: String,
    pub mev_share_sse_url: String,
    pub flashbots_relay_url: String,
    pub poll_interval_seconds: u64,
    pub estimated_swap_gas: u64,
    pub min_spread_bps: f64,
    pub flashbots_auth_key: String,
    pub executor_private_key: String,
    pub executor_contract_address: String,
    pub arb_executor_contract_address: String,
    pub executor_address: String,
    pub relay_urls: Vec<String>,
    pub max_gas_price_gwei: f64,
}

fn get_bool(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(val) => matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn get_string(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn get_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn get_f64(key: &str, default: f64) -> f64 {
    env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

impl Config {
    pub fn load() -> Self {
        let base_dir = find_base_dir();
        let env_path = base_dir.join(".env");
        if env_path.exists() {
            let _ = dotenvy::from_path(&env_path);
        } else {
            let _ = dotenvy::dotenv();
        }

        let rpc_http_url = get_string("RPC_HTTP_URL", "https://ethereum-rpc.publicnode.com");
        let wallet_pk = env::var("wallet_private_key")
            .or_else(|_| env::var("WALLET_PRIVATE_KEY"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let executor_pk = env::var("EXECUTOR_PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| wallet_pk.clone());
        let relay_urls = {
            let mut urls: Vec<String> = env::var("RELAY_URLS")
                .unwrap_or_else(|_| {
                    "https://relay.flashbots.net,https://rpc.titanbuilder.xyz,https://rpc.buildernet.org".to_string()
                })
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let primary = get_string("FLASHBOTS_RELAY_URL", "https://relay.flashbots.net");
            if !urls.iter().any(|u| u == &primary) {
                urls.insert(0, primary);
            }
            urls
        };
        let log_rpc_url = get_string("LOG_RPC_URL", "https://ethereum-rpc.publicnode.com");
        Self {
            base_dir,
            dry_run: get_bool("DRY_RUN", true),
            liq_dry_run: get_bool("LIQ_DRY_RUN", true),
            log_rpc_url,
            log_chunk_blocks: get_u64("LOG_CHUNK_BLOCKS", 1000),
            chain_id: get_u64("CHAIN_ID", 1),
            chain_name: get_string("CHAIN_NAME", "ethereum"),
            rpc_http_url,
            rpc_wss_url: get_string("RPC_WSS_URL", "wss://ethereum-rpc.publicnode.com"),
            mev_share_sse_url: get_string("MEV_SHARE_SSE_URL", "https://mev-share.flashbots.net"),
            flashbots_relay_url: get_string("FLASHBOTS_RELAY_URL", "https://relay.flashbots.net"),
            poll_interval_seconds: get_u64("POLL_INTERVAL_SECONDS", 12),
            estimated_swap_gas: get_u64("ESTIMATED_SWAP_GAS", 220_000),
            min_spread_bps: get_f64("MIN_SPREAD_BPS", 15.0),
            flashbots_auth_key: env::var("FLASHBOTS_AUTH_KEY")
                .unwrap_or_default()
                .trim()
                .to_string(),
            executor_private_key: executor_pk,
            executor_contract_address: env::var("EXECUTOR_CONTRACT_ADDRESS")
                .unwrap_or_default()
                .trim()
                .to_string(),
            arb_executor_contract_address: env::var("ARB_EXECUTOR_CONTRACT_ADDRESS")
                .unwrap_or_default()
                .trim()
                .to_string(),
            executor_address: env::var("EXECUTOR_ADDRESS")
                .unwrap_or_default()
                .trim()
                .to_string(),
            relay_urls,
            max_gas_price_gwei: get_f64("MAX_GAS_PRICE_GWEI", 150.0),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.base_dir.join("data")
    }

    pub fn watchlist_path(&self) -> PathBuf {
        self.data_dir().join("watchlist.json")
    }

    pub fn token_cache_path(&self) -> PathBuf {
        self.data_dir().join("token_cache.json")
    }
}

fn find_base_dir() -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join(".env").exists() || cwd.join("contracts").exists() {
        return cwd;
    }
    if let Some(parent) = cwd.parent() {
        if parent.join(".env").exists() || parent.join("contracts").exists() {
            return parent.to_path_buf();
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or(cwd)
}
