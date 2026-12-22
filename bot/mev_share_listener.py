"""Read-only Flashbots MEV-Share SSE listener.

Connects to the MEV-Share event stream (no API key or private key required),
parses real-time pending transaction hints, and highlights events touching
major DEX routers, pool managers, or lending protocols.

Usage:
    python -m bot.mev_share_listener
    python -m bot.mev_share_listener --duration 20 --max-events 10
    python -m bot.mev_share_listener --all
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
import time
from typing import Any

import aiohttp

from bot.config import load_config

# Well-known Ethereum mainnet venues (lowercased)
KNOWN_VENUES: dict[str, str] = {
    "0x7a250d5630b4cf539739df2c5dacb4c659f2488d": "UniswapV2Router02",
    "0xd9e1ce17f2641f24ae83637ab66a2cca9c378b9f": "SushiSwapRouter",
    "0x68b3465833fb72a70ecdf485e0e4c7bd8665fc45": "UniswapSwapRouter02",
    "0x3fc91a3afd70395cd496c647d5a6cc9d4b2b7fad": "UniswapUniversalRouter",
    "0x66a9893cc07d91d95644aedd05d03f95e1dba8af": "UniswapUniversalRouterV2",
    "0x000000000004444c5dc75cb358380d2e3de08a90": "UniswapV4PoolManager",
    "0x111111125421ca6dc452d289314280a0f8842a65": "1inchV6Router",
    "0xdef1c0ded9bec7f1a1670819833240f027b25eff": "0xExchangeProxy",
    "0x87870bca3f3fd6335c3f4ce8392d69350b4fa4e2": "AaveV3Pool",
    "0xbbbbbbbbbb9cc5e90e3b3af64bdaf62c37eeffcb": "MorphoBlue",
    "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2": "WETH",
}

# Common swap/liquidation event topic0 hashes
KNOWN_TOPICS: dict[str, str] = {
    "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822": "UniV2.Swap",
    "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67": "UniV3.Swap",
    "0x40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f": "UniV4.Swap",
    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef": "ERC20.Transfer",
    "0xe413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286": "AaveV3.LiquidationCall",
    "0xc76f1b4fe4396ac07a9fa55a415d4ca430e72651d37d3401f3bed7cb13fc4f12": "Morpho.FlashLoan",
}


def classify_hint(event: dict[str, Any]) -> list[str]:
    matches: list[str] = []
    to_addr = (event.get("to") or "").lower()
    if to_addr in KNOWN_VENUES:
        matches.append(f"to:{KNOWN_VENUES[to_addr]}")

    for log in event.get("logs") or []:
        addr = (log.get("address") or "").lower()
        if addr in KNOWN_VENUES:
            tag = f"log:{KNOWN_VENUES[addr]}"
            if tag not in matches:
                matches.append(tag)
        topics = log.get("topics") or []
        if topics:
            t0 = topics[0].lower()
            if t0 in KNOWN_TOPICS:
                tag = f"evt:{KNOWN_TOPICS[t0]}"
                if tag not in matches:
                    matches.append(tag)
    return matches


def format_event(event: dict[str, Any], tags: list[str]) -> str:
    tx_hash = event.get("hash", "?")
    to_addr = event.get("to") or "-"
    selector = event.get("functionSelector") or "-"
    logs_count = len(event.get("logs") or [])
    ts = time.strftime("%H:%M:%S")
    tag_str = ", ".join(tags) if tags else "generic"
    return (
        f"[{ts}] hash={tx_hash[:14]}.. to={to_addr[:10]}.. "
        f"sel={selector} logs={logs_count} tags=[{tag_str}]"
    )


async def listen(url: str, show_all: bool, duration: int, max_events: int) -> None:
    print(f"Connecting to MEV-Share SSE: {url}")
    print(f"Filter mode: {'ALL hints' if show_all else 'DEX/Lending matches only'} (read-only)\n")

    start = time.monotonic()
    total_seen = 0
    matched_seen = 0

    timeout = aiohttp.ClientTimeout(total=None, sock_connect=15, sock_read=60)
    backoff = 2

    while True:
        if duration > 0 and (time.monotonic() - start) >= duration:
            break
        if max_events > 0 and (total_seen if show_all else matched_seen) >= max_events:
            break

        try:
            async with aiohttp.ClientSession(timeout=timeout) as session:
                async with session.get(
                    url,
                    headers={
                        "Accept": "text/event-stream",
                        "User-Agent": "mev-lite-watcher/1.0",
                    },
                ) as resp:
                    if resp.status != 200:
                        raise RuntimeError(f"HTTP {resp.status}")
                    print("Connected! Waiting for pending tx hints...")
                    backoff = 2

                    async for raw_line in resp.content:
                        if duration > 0 and (time.monotonic() - start) >= duration:
                            break
                        line = raw_line.decode("utf-8", errors="ignore").strip()
                        if not line.startswith("data:"):
                            continue
                        payload = line[5:].strip()
                        if not payload or payload == ":ping":
                            continue
                        try:
                            event = json.loads(payload)
                        except json.JSONDecodeError:
                            continue

                        total_seen += 1
                        tags = classify_hint(event)
                        if tags:
                            matched_seen += 1
                        if show_all or tags:
                            print(format_event(event, tags), flush=True)

                        if max_events > 0 and (total_seen if show_all else matched_seen) >= max_events:
                            break
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            print(f"[warn] SSE stream error: {exc}. Reconnecting in {backoff}s...", file=sys.stderr)
            await asyncio.sleep(backoff)
            backoff = min(backoff * 2, 30)

    elapsed = time.monotonic() - start
    print(
        f"\nSummary: elapsed={elapsed:.1f}s total_hints={total_seen} "
        f"dex_or_lending_matches={matched_seen}"
    )


def main() -> None:
    cfg = load_config()
    parser = argparse.ArgumentParser(description="Read-only Flashbots MEV-Share SSE listener")
    parser.add_argument("--url", default=cfg.mev_share_sse_url, help="MEV-Share SSE endpoint")
    parser.add_argument("--all", action="store_true", help="Print all hints, not just DEX matches")
    parser.add_argument("--duration", type=int, default=0, help="Stop after N seconds (0=forever)")
    parser.add_argument("--max-events", type=int, default=0, help="Stop after N printed events")
    args = parser.parse_args()

    try:
        asyncio.run(listen(args.url, args.all, args.duration, args.max_events))
    except KeyboardInterrupt:
        print("\nStopped by user.")


if __name__ == "__main__":
    main()
