"""Read-only multi-DEX spot price & spread monitor (Uniswap V2 vs SushiSwap).

Lightweight design: batches JSON-RPC `eth_call` reads with zero local node
storage required. Calculates round-trip swap fees (0.30% x 2 = 60 bps) and
live gas cost so you can observe real spreads in shadow mode without risking
any funds.

Usage:
    python -m bot.pool_monitor --once
    python -m bot.pool_monitor --interval 12
"""

from __future__ import annotations

import argparse
import asyncio
import time
from dataclasses import dataclass
from typing import Any

import aiohttp

from bot.config import load_config

GET_RESERVES_SELECTOR = "0x0902f1ac"  # getReserves()


@dataclass(frozen=True)
class PairConfig:
    name: str
    token0_symbol: str
    token0_decimals: int
    token1_symbol: str
    token1_decimals: int
    univ2_pair: str
    sushi_pair: str
    fee_bps_each: float = 30.0  # Uniswap V2 / SushiSwap standard 0.30%


# Default Ethereum mainnet pairs (easily editable for long-tail pairs!)
PAIRS: list[PairConfig] = [
    PairConfig(
        name="USDC/WETH",
        token0_symbol="USDC",
        token0_decimals=6,
        token1_symbol="WETH",
        token1_decimals=18,
        univ2_pair="0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc",
        sushi_pair="0x397ff1542f962076d0bfe58ea045ffa2d347aca0",
    ),
    PairConfig(
        name="WETH/USDT",
        token0_symbol="WETH",
        token0_decimals=18,
        token1_symbol="USDT",
        token1_decimals=6,
        univ2_pair="0x0d4a11d5eeaac28ec3f61d100daf4d40471f1852",
        sushi_pair="0x06da0fd433c1a5d7a4faa01111c044910a184553",
    ),
    PairConfig(
        name="DAI/WETH",
        token0_symbol="DAI",
        token0_decimals=18,
        token1_symbol="WETH",
        token1_decimals=18,
        univ2_pair="0xa478c2975ab1ea89e8196811f51a7b7ade33eb11",
        sushi_pair="0xc3d03e4f041fd4cd388c549ee2a29a9e5075882f",
    ),
    PairConfig(
        name="WBTC/WETH",
        token0_symbol="WBTC",
        token0_decimals=8,
        token1_symbol="WETH",
        token1_decimals=18,
        univ2_pair="0xbb2b8038a1640196fbe3e38816f3e67cba72d940",
        sushi_pair="0xceff51756c56ceffca006cd410b03ffc46dd3a58",
    ),
    PairConfig(
        name="LINK/WETH",
        token0_symbol="LINK",
        token0_decimals=18,
        token1_symbol="WETH",
        token1_decimals=18,
        univ2_pair="0xa2107fa5b38d9bbd2c461d6edf11b11a50f6b974",
        sushi_pair="0xc40d16476380e4037e6b1a2594caf6a6cc8da967",
    ),
]


def decode_reserves(hex_result: str) -> tuple[int, int]:
    raw = hex_result[2:] if hex_result.startswith("0x") else hex_result
    if len(raw) < 128:
        raise ValueError(f"Unexpected getReserves return length: {len(raw)}")
    r0 = int(raw[0:64], 16)
    r1 = int(raw[64:128], 16)
    return r0, r1


def spot_price(r0: int, r1: int, dec0: int, dec1: int) -> float:
    """Price of 1 token0 expressed in token1 units."""
    if r0 == 0 or r1 == 0:
        return 0.0
    norm0 = r0 / (10**dec0)
    norm1 = r1 / (10**dec1)
    return norm1 / norm0


async def batch_rpc(
    session: aiohttp.ClientSession, rpc_url: str, payload: list[dict[str, Any]]
) -> dict[int, Any]:
    async with session.post(rpc_url, json=payload, timeout=aiohttp.ClientTimeout(total=15)) as resp:
        resp.raise_for_status()
        data = await resp.json()
    out: dict[int, Any] = {}
    for item in data:
        if "result" in item:
            out[item["id"]] = item["result"]
        else:
            raise RuntimeError(f"RPC error on id={item.get('id')}: {item.get('error')}")
    return out


async def scan_once(
    session: aiohttp.ClientSession, rpc_url: str, est_gas: int, min_net_bps: float
) -> None:
    calls: list[dict[str, Any]] = [
        {"jsonrpc": "2.0", "id": 0, "method": "eth_blockNumber", "params": []},
        {"jsonrpc": "2.0", "id": 1, "method": "eth_gasPrice", "params": []},
    ]
    call_id = 2
    pair_ids: list[tuple[PairConfig, int, int]] = []
    for p in PAIRS:
        calls.append(
            {
                "jsonrpc": "2.0",
                "id": call_id,
                "method": "eth_call",
                "params": [{"to": p.univ2_pair, "data": GET_RESERVES_SELECTOR}, "latest"],
            }
        )
        u_id = call_id
        call_id += 1
        calls.append(
            {
                "jsonrpc": "2.0",
                "id": call_id,
                "method": "eth_call",
                "params": [{"to": p.sushi_pair, "data": GET_RESERVES_SELECTOR}, "latest"],
            }
        )
        s_id = call_id
        call_id += 1
        pair_ids.append((p, u_id, s_id))

    res = await batch_rpc(session, rpc_url, calls)
    block_num = int(res[0], 16)
    gas_price_wei = int(res[1], 16)
    gas_gwei = gas_price_wei / 1e9
    est_gas_eth = (gas_price_wei * est_gas) / 1e18

    ts = time.strftime("%H:%M:%S")
    print(
        f"[{ts}] block={block_num} gas={gas_gwei:.4f} gwei "
        f"est_2hop_gas={est_gas_eth:.6f} ETH (SHADOW / READ-ONLY)"
    )
    print(
        f"  {'Pair':<12} {'UniV2':>14} {'Sushi':>14} {'Gross(bps)':>11} {'Net-Fee(bps)':>13} {'Status'}"
    )
    print("  " + "-" * 78)

    for p, u_id, s_id in pair_ids:
        u_r0, u_r1 = decode_reserves(res[u_id])
        s_r0, s_r1 = decode_reserves(res[s_id])
        p_u = spot_price(u_r0, u_r1, p.token0_decimals, p.token1_decimals)
        p_s = spot_price(s_r0, s_r1, p.token0_decimals, p.token1_decimals)
        if p_u == 0 or p_s == 0:
            continue

        # Gross spread relative to lower price
        low, high = (p_u, p_s) if p_u < p_s else (p_s, p_u)
        direction = "UniV2->Sushi" if p_u < p_s else "Sushi->UniV2"
        gross_bps = ((high - low) / low) * 10_000.0
        net_after_fees_bps = gross_bps - (p.fee_bps_each * 2.0)
        status = (
            f"SIGNAL ({direction})"
            if net_after_fees_bps >= min_net_bps
            else "no-arb"
        )
        # Format price nicely for both USDC/WETH (~0.0003) and WETH/USDT (~3000)
        fmt_u = f"{p_u:.8f}" if p_u < 1 else f"{p_u:.4f}"
        fmt_s = f"{p_s:.8f}" if p_s < 1 else f"{p_s:.4f}"
        print(
            f"  {p.name:<12} {fmt_u:>14} {fmt_s:>14} {gross_bps:>11.2f} "
            f"{net_after_fees_bps:>13.2f} {status}"
        )
    print()


async def run_loop(rpc_url: str, interval: int, est_gas: int, min_net_bps: float, once: bool) -> None:
    async with aiohttp.ClientSession(headers={"User-Agent": "mev-lite-monitor/1.0"}) as session:
        while True:
            try:
                await scan_once(session, rpc_url, est_gas, min_net_bps)
            except Exception as exc:
                print(f"[warn] scan error: {exc}")
            if once:
                break
            await asyncio.sleep(interval)


def main() -> None:
    cfg = load_config()
    parser = argparse.ArgumentParser(description="Read-only UniV2 vs SushiSwap spread monitor")
    parser.add_argument("--rpc", default=cfg.rpc_http_url, help="HTTP JSON-RPC URL")
    parser.add_argument("--interval", type=int, default=cfg.poll_interval_seconds, help="Seconds between scans")
    parser.add_argument("--once", action="store_true", help="Run a single scan and exit")
    args = parser.parse_args()

    try:
        asyncio.run(run_loop(args.rpc, args.interval, cfg.estimated_swap_gas, cfg.min_spread_bps, args.once))
    except KeyboardInterrupt:
        print("\nStopped by user.")


if __name__ == "__main__":
    main()
