"""Configuration loader for the lightweight MEV searcher scaffold.

Safety invariant: DRY_RUN defaults to True so no on-chain transaction or
bundle is ever broadcast unless explicitly disabled in a local .env file.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path
from dotenv import load_dotenv

BASE_DIR = Path(__file__).resolve().parent.parent
load_dotenv(BASE_DIR / ".env")


def _get_bool(key: str, default: bool) -> bool:
    raw = os.getenv(key)
    if raw is None:
        return default
    return raw.strip().lower() in ("1", "true", "yes", "on")


@dataclass(frozen=True)
class Config:
    dry_run: bool
    chain_id: int
    chain_name: str
    rpc_http_url: str
    rpc_wss_url: str
    mev_share_sse_url: str
    flashbots_relay_url: str
    poll_interval_seconds: int
    estimated_swap_gas: int
    min_spread_bps: float
    flashbots_auth_key: str
    executor_private_key: str
    executor_contract_address: str


def load_config() -> Config:
    return Config(
        dry_run=_get_bool("DRY_RUN", True),
        chain_id=int(os.getenv("CHAIN_ID", "1")),
        chain_name=os.getenv("CHAIN_NAME", "ethereum"),
        rpc_http_url=os.getenv("RPC_HTTP_URL", "https://ethereum-rpc.publicnode.com"),
        rpc_wss_url=os.getenv("RPC_WSS_URL", "wss://ethereum-rpc.publicnode.com"),
        mev_share_sse_url=os.getenv("MEV_SHARE_SSE_URL", "https://mev-share.flashbots.net"),
        flashbots_relay_url=os.getenv("FLASHBOTS_RELAY_URL", "https://relay.flashbots.net"),
        poll_interval_seconds=int(os.getenv("POLL_INTERVAL_SECONDS", "12")),
        estimated_swap_gas=int(os.getenv("ESTIMATED_SWAP_GAS", "220000")),
        min_spread_bps=float(os.getenv("MIN_SPREAD_BPS", "15")),
        flashbots_auth_key=os.getenv("FLASHBOTS_AUTH_KEY", "").strip(),
        executor_private_key=os.getenv("EXECUTOR_PRIVATE_KEY", "").strip(),
        executor_contract_address=os.getenv("EXECUTOR_CONTRACT_ADDRESS", "").strip(),
    )
