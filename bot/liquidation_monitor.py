"""Read-only Aave V3 & Morpho Blue Liquidation Monitor (Shadow Mode).

Lightweight architecture designed for 4C / 8G servers with NO local full node:
  1. Discovers active borrowers via recent `Borrow` events (no archive node needed)
     and persists them in `data/watchlist.json` so coverage grows over time.
  2. Batch-queries live on-chain account state via JSON-RPC `eth_call`.
  3. Computes Health Factor (HF), debt/collateral value, and estimated gross
     liquidation reward (using Morpho Blue's exact virtual-share & LIF math).
  4. Summarizes recent on-chain `LiquidationCall` / `Liquidate` events so you can
     observe real market activity.

Strictly READ-ONLY: never signs or sends transactions, requires no private key.

Usage:
    python -m bot.liquidation_monitor --once
    python -m bot.liquidation_monitor --once --lookback 4000
    python -m bot.liquidation_monitor --interval 12 --hf-threshold 1.15
"""

from __future__ import annotations

import argparse
import asyncio
import json
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import aiohttp

from bot.config import BASE_DIR, load_config

# Canonical Ethereum Mainnet contract addresses
AAVE_V3_POOL = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"
MORPHO_BLUE = "0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"

# Verified selectors (via `cast sig`)
SEL_AAVE_ACCOUNT_DATA = "0xbf92857c"  # getUserAccountData(address)
SEL_MORPHO_MARKET_PARAMS = "0x2c3c9157"  # idToMarketParams(bytes32)
SEL_MORPHO_MARKET = "0x5c60e39a"  # market(bytes32)
SEL_MORPHO_POSITION = "0x93c52062"  # position(bytes32,address)
SEL_ORACLE_PRICE = "0xa035b1fe"  # price()
SEL_ERC20_SYMBOL = "0x95d89b41"  # symbol()
SEL_ERC20_DECIMALS = "0x313ce567"  # decimals()

# Verified event topic0 hashes (via `cast keccak`)
TOPIC_AAVE_BORROW = "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0"
TOPIC_AAVE_LIQ = "0xe413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286"
TOPIC_MORPHO_BORROW = "0x570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43"
TOPIC_MORPHO_LIQ = "0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41"

# Morpho Blue math constants
WAD = 10**18
ORACLE_PRICE_SCALE = 10**36
VIRTUAL_ASSETS = 1
VIRTUAL_SHARES = 10**6
LIQ_CURSOR = int(0.3e18)
MAX_LIF = int(1.15e18)

DATA_DIR = BASE_DIR / "data"
WATCHLIST_PATH = DATA_DIR / "watchlist.json"
TOKEN_CACHE_PATH = DATA_DIR / "token_cache.json"


# -----------------------------------------------------------------------------
# ABI / Math Helpers
# -----------------------------------------------------------------------------
def _pad_address(addr: str) -> str:
    return addr.lower().replace("0x", "").rjust(64, "0")


def _pad_bytes32(val: str) -> str:
    return val.lower().replace("0x", "").rjust(64, "0")


def _words(hex_str: str) -> list[int]:
    raw = hex_str[2:] if hex_str.startswith("0x") else hex_str
    return [int(raw[i : i + 64], 16) for i in range(0, len(raw) - (len(raw) % 64), 64)]


def _word_to_addr(w: int) -> str:
    return "0x" + f"{w:064x}"[-40:]


def _decode_string(hex_str: str) -> str:
    raw = bytes.fromhex(hex_str[2:] if hex_str.startswith("0x") else hex_str)
    if len(raw) == 32:
        # bytes32 symbol (e.g. MKR)
        return raw.rstrip(b"\x00").decode("utf-8", errors="ignore").strip()
    if len(raw) >= 64:
        offset = int.from_bytes(raw[0:32], "big")
        if offset + 32 <= len(raw):
            length = int.from_bytes(raw[offset : offset + 32], "big")
            return raw[offset + 32 : offset + 32 + length].decode("utf-8", errors="ignore").strip()
    return "?"


def morpho_lif(lltv: int) -> int:
    """Compute Morpho Blue Liquidation Incentive Factor (WAD-scaled)."""
    denom = WAD - (LIQ_CURSOR * (WAD - lltv)) // WAD
    if denom <= 0:
        return MAX_LIF
    val = (WAD * WAD) // denom
    return min(MAX_LIF, val)


def morpho_to_assets_up(shares: int, total_assets: int, total_shares: int) -> int:
    num = shares * (total_assets + VIRTUAL_ASSETS)
    den = total_shares + VIRTUAL_SHARES
    return (num + den - 1) // den


# -----------------------------------------------------------------------------
# Persistence Helpers
# -----------------------------------------------------------------------------
def load_json(path: Path, default: Any) -> Any:
    if path.exists():
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            return default
    return default


def save_json(path: Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2, sort_keys=True), encoding="utf-8")


# -----------------------------------------------------------------------------
# JSON-RPC Helpers
# -----------------------------------------------------------------------------
async def rpc_call(
    session: aiohttp.ClientSession, rpc_url: str, method: str, params: list[Any]
) -> Any:
    payload = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    async with session.post(rpc_url, json=payload, timeout=aiohttp.ClientTimeout(total=20)) as resp:
        resp.raise_for_status()
        data = await resp.json()
    if "error" in data:
        raise RuntimeError(f"RPC {method} error: {data['error']}")
    return data["result"]


async def rpc_batch(
    session: aiohttp.ClientSession, rpc_url: str, calls: list[dict[str, Any]], chunk_size: int = 80
) -> dict[int, Any]:
    out: dict[int, Any] = {}
    for i in range(0, len(calls), chunk_size):
        chunk = calls[i : i + chunk_size]
        async with session.post(rpc_url, json=chunk, timeout=aiohttp.ClientTimeout(total=25)) as resp:
            resp.raise_for_status()
            data = await resp.json()
        for item in data:
            if "result" in item:
                out[item["id"]] = item["result"]
            else:
                out[item["id"]] = None
    return out


async def resolve_token_meta(
    session: aiohttp.ClientSession, rpc_url: str, addrs: list[str], cache: dict[str, dict[str, Any]]
) -> None:
    missing = [a.lower() for a in set(addrs) if a.lower() not in cache]
    if not missing:
        return
    calls: list[dict[str, Any]] = []
    cid = 0
    mapping: list[tuple[str, int, int]] = []
    for addr in missing:
        calls.append(
            {"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": addr, "data": SEL_ERC20_SYMBOL}, "latest"]}
        )
        sid = cid
        cid += 1
        calls.append(
            {"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": addr, "data": SEL_ERC20_DECIMALS}, "latest"]}
        )
        did = cid
        cid += 1
        mapping.append((addr, sid, did))
    res = await rpc_batch(session, rpc_url, calls)
    for addr, sid, did in mapping:
        sym = "?"
        dec = 18
        if res.get(sid) and res[sid] != "0x":
            try:
                sym = _decode_string(res[sid]) or addr[:8]
            except Exception:
                sym = addr[:8]
        if res.get(did) and res[did] != "0x":
            try:
                dec = int(res[did], 16)
            except Exception:
                dec = 18
        cache[addr] = {"symbol": sym, "decimals": dec}


# -----------------------------------------------------------------------------
# Discovery & Evaluation
# -----------------------------------------------------------------------------
@dataclass
class AavePosition:
    user: str
    collateral_usd: float
    debt_usd: float
    hf: float
    liq_threshold_pct: float
    est_bonus_usd_low: float
    est_bonus_usd_high: float
    status: str


@dataclass
class MorphoPosition:
    market_id: str
    pair_label: str
    user: str
    debt_raw: float
    collateral_raw: float
    max_borrow_raw: float
    loan_symbol: str
    col_symbol: str
    lltv_pct: float
    lif_bonus_pct: float
    hf: float
    est_bonus_loan: float
    status: str


def classify_hf(hf: float, threshold: float) -> str:
    if hf < 1.0:
        return "LIQUIDATABLE"
    if hf < 1.03:
        return "CRITICAL"
    if hf < threshold:
        return "WATCH"
    return "SAFE"


async def discover_from_logs(
    session: aiohttp.ClientSession,
    rpc_url: str,
    from_block: int,
    to_block: int,
    watchlist: dict[str, Any],
) -> tuple[int, int]:
    aave_users: set[str] = set(watchlist.get("aave_users", []))
    # morpho_positions stored as "market_id:user"
    morpho_pos: set[str] = set(watchlist.get("morpho_positions", []))

    fb_hex, tb_hex = hex(from_block), hex(to_block)

    aave_logs = await rpc_call(
        session,
        rpc_url,
        "eth_getLogs",
        [{"address": AAVE_V3_POOL, "topics": [TOPIC_AAVE_BORROW], "fromBlock": fb_hex, "toBlock": tb_hex}],
    )
    for lg in aave_logs:
        topics = lg.get("topics") or []
        if len(topics) >= 3:
            borrower = "0x" + topics[2][-40:].lower()
            aave_users.add(borrower)

    morpho_logs = await rpc_call(
        session,
        rpc_url,
        "eth_getLogs",
        [{"address": MORPHO_BLUE, "topics": [TOPIC_MORPHO_BORROW], "fromBlock": fb_hex, "toBlock": tb_hex}],
    )
    for lg in morpho_logs:
        topics = lg.get("topics") or []
        if len(topics) >= 3:
            mkt_id = topics[1].lower()
            borrower = "0x" + topics[2][-40:].lower()
            morpho_pos.add(f"{mkt_id}:{borrower}")

    # Recent real liquidations (for market telemetry)
    aave_liq_logs = await rpc_call(
        session,
        rpc_url,
        "eth_getLogs",
        [{"address": AAVE_V3_POOL, "topics": [TOPIC_AAVE_LIQ], "fromBlock": fb_hex, "toBlock": tb_hex}],
    )
    morpho_liq_logs = await rpc_call(
        session,
        rpc_url,
        "eth_getLogs",
        [{"address": MORPHO_BLUE, "topics": [TOPIC_MORPHO_LIQ], "fromBlock": fb_hex, "toBlock": tb_hex}],
    )

    # Cap watchlist size to keep lightweight RPC scanning fast
    watchlist["aave_users"] = sorted(aave_users)[-600:]
    watchlist["morpho_positions"] = sorted(morpho_pos)[-600:]
    watchlist["last_scanned_block"] = to_block

    return len(aave_liq_logs), len(morpho_liq_logs)


async def scan_aave_positions(
    session: aiohttp.ClientSession,
    rpc_url: str,
    users: list[str],
    hf_threshold: float,
    min_debt_usd: float,
) -> list[AavePosition]:
    calls = [
        {
            "jsonrpc": "2.0",
            "id": i,
            "method": "eth_call",
            "params": [{"to": AAVE_V3_POOL, "data": SEL_AAVE_ACCOUNT_DATA + _pad_address(u)}, "latest"],
        }
        for i, u in enumerate(users)
    ]
    res = await rpc_batch(session, rpc_url, calls)
    out: list[AavePosition] = []
    for i, u in enumerate(users):
        raw = res.get(i)
        if not raw or raw == "0x":
            continue
        w = _words(raw)
        if len(w) < 6:
            continue
        col_usd = w[0] / 1e8
        debt_usd = w[1] / 1e8
        liq_th_pct = w[3] / 100.0
        hf = w[5] / 1e18
        if debt_usd < min_debt_usd:
            continue
        # Close factor: 100% if HF < 0.95 or small debt (<= $2000), else 50%
        close_factor = 1.0 if (hf < 0.95 or debt_usd <= 2000.0) else 0.5
        # Conservative bonus range: typical Aave V3 assets range 4.5% - 10%
        bonus_low = debt_usd * close_factor * 0.045
        bonus_high = debt_usd * close_factor * 0.10
        out.append(
            AavePosition(
                user=u,
                collateral_usd=col_usd,
                debt_usd=debt_usd,
                hf=hf,
                liq_threshold_pct=liq_th_pct,
                est_bonus_usd_low=bonus_low,
                est_bonus_usd_high=bonus_high,
                status=classify_hf(hf, hf_threshold),
            )
        )
    out.sort(key=lambda x: x.hf)
    return out


async def scan_morpho_positions(
    session: aiohttp.ClientSession,
    rpc_url: str,
    entries: list[str],
    hf_threshold: float,
    token_cache: dict[str, dict[str, Any]],
) -> list[MorphoPosition]:
    parsed: list[tuple[str, str]] = []
    market_ids: set[str] = set()
    for e in entries:
        if ":" not in e:
            continue
        mkt_id, user = e.split(":", 1)
        parsed.append((mkt_id, user))
        market_ids.add(mkt_id)

    mkt_list = sorted(market_ids)
    # 1. Fetch market params & market totals
    calls: list[dict[str, Any]] = []
    cid = 0
    mkt_id_map: dict[str, tuple[int, int]] = {}
    for mid in mkt_list:
        calls.append(
            {"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_MARKET_PARAMS + _pad_bytes32(mid)}, "latest"]}
        )
        pid = cid
        cid += 1
        calls.append(
            {"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_MARKET + _pad_bytes32(mid)}, "latest"]}
        )
        tid = cid
        cid += 1
        mkt_id_map[mid] = (pid, tid)

    mkt_res = await rpc_batch(session, rpc_url, calls)
    markets: dict[str, dict[str, Any]] = {}
    oracle_calls: list[dict[str, Any]] = []
    oracle_map: dict[str, int] = {}
    token_addrs: list[str] = []

    ocid = 0
    for mid in mkt_list:
        pid, tid = mkt_id_map[mid]
        p_raw, t_raw = mkt_res.get(pid), mkt_res.get(tid)
        if not p_raw or not t_raw or p_raw == "0x" or t_raw == "0x":
            continue
        pw, tw = _words(p_raw), _words(t_raw)
        if len(pw) < 5 or len(tw) < 6:
            continue
        loan_tok = _word_to_addr(pw[0])
        col_tok = _word_to_addr(pw[1])
        oracle = _word_to_addr(pw[2])
        lltv = pw[4]
        total_borrow_assets = tw[2]
        total_borrow_shares = tw[3]
        markets[mid] = {
            "loan_tok": loan_tok,
            "col_tok": col_tok,
            "oracle": oracle,
            "lltv": lltv,
            "total_borrow_assets": total_borrow_assets,
            "total_borrow_shares": total_borrow_shares,
            "price": 0,
        }
        token_addrs.extend([loan_tok, col_tok])
        if oracle != "0x" + "0" * 40:
            oracle_calls.append(
                {"jsonrpc": "2.0", "id": ocid, "method": "eth_call", "params": [{"to": oracle, "data": SEL_ORACLE_PRICE}, "latest"]}
            )
            oracle_map[mid] = ocid
            ocid += 1

    # 2. Fetch oracle prices & token metadata in parallel
    oracle_res, _ = await asyncio.gather(
        rpc_batch(session, rpc_url, oracle_calls) if oracle_calls else asyncio.sleep(0, result={}),
        resolve_token_meta(session, rpc_url, token_addrs, token_cache),
    )
    for mid, oid in oracle_map.items():
        val = oracle_res.get(oid)
        if val and val != "0x":
            try:
                markets[mid]["price"] = int(val, 16)
            except Exception:
                markets[mid]["price"] = 0

    # 3. Fetch all borrower positions
    pos_calls = [
        {
            "jsonrpc": "2.0",
            "id": i,
            "method": "eth_call",
            "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_POSITION + _pad_bytes32(mid) + _pad_address(user)}, "latest"],
        }
        for i, (mid, user) in enumerate(parsed)
    ]
    pos_res = await rpc_batch(session, rpc_url, pos_calls)

    out: list[MorphoPosition] = []
    for i, (mid, user) in enumerate(parsed):
        m = markets.get(mid)
        raw = pos_res.get(i)
        if not m or not raw or raw == "0x" or m["price"] == 0:
            continue
        pw = _words(raw)
        if len(pw) < 3:
            continue
        borrow_shares = pw[1]
        collateral = pw[2]
        if borrow_shares == 0:
            continue

        borrowed = morpho_to_assets_up(borrow_shares, m["total_borrow_assets"], m["total_borrow_shares"])
        if borrowed == 0:
            continue
        col_value_in_loan = (collateral * m["price"]) // ORACLE_PRICE_SCALE
        max_borrow = (col_value_in_loan * m["lltv"]) // WAD
        hf = max_borrow / borrowed

        loan_meta = token_cache.get(m["loan_tok"], {"symbol": "?", "decimals": 18})
        col_meta = token_cache.get(m["col_tok"], {"symbol": "?", "decimals": 18})
        loan_dec = loan_meta["decimals"]
        col_dec = col_meta["decimals"]

        lif = morpho_lif(m["lltv"])
        lif_bonus_pct = (lif / WAD - 1.0) * 100.0
        # Gross liquidation bonus in loan token (assuming 100% repay & enough collateral)
        ideal_seized_in_loan = (borrowed * lif) // WAD
        actual_seized_in_loan = min(ideal_seized_in_loan, col_value_in_loan)
        est_bonus_loan = max(0, actual_seized_in_loan - borrowed) / (10**loan_dec)

        out.append(
            MorphoPosition(
                market_id=mid,
                pair_label=f"{col_meta['symbol']}/{loan_meta['symbol']}",
                user=user,
                debt_raw=borrowed / (10**loan_dec),
                collateral_raw=collateral / (10**col_dec),
                max_borrow_raw=max_borrow / (10**loan_dec),
                loan_symbol=loan_meta["symbol"],
                col_symbol=col_meta["symbol"],
                lltv_pct=(m["lltv"] / WAD) * 100.0,
                lif_bonus_pct=lif_bonus_pct,
                hf=hf,
                est_bonus_loan=est_bonus_loan,
                status=classify_hf(hf, hf_threshold),
            )
        )
    out.sort(key=lambda x: x.hf)
    return out


# -----------------------------------------------------------------------------
# Main Runner
# -----------------------------------------------------------------------------
async def run_scan(
    session: aiohttp.ClientSession,
    rpc_url: str,
    lookback: int,
    hf_threshold: float,
    min_debt_usd: float,
    top_n: int,
    est_gas_units: int,
) -> None:
    watchlist = load_json(WATCHLIST_PATH, {"aave_users": [], "morpho_positions": [], "last_scanned_block": 0})
    token_cache = load_json(TOKEN_CACHE_PATH, {})

    latest_block = int(await rpc_call(session, rpc_url, "eth_blockNumber", []), 16)
    gas_price_wei = int(await rpc_call(session, rpc_url, "eth_gasPrice", []), 16)

    last_scanned = int(watchlist.get("last_scanned_block", 0))
    if last_scanned > 0 and latest_block > last_scanned and (latest_block - last_scanned) < lookback:
        from_block = last_scanned + 1
    else:
        from_block = max(0, latest_block - lookback)

    aave_liqs, morpho_liqs = await discover_from_logs(session, rpc_url, from_block, latest_block, watchlist)

    aave_res, morpho_res = await asyncio.gather(
        scan_aave_positions(session, rpc_url, watchlist["aave_users"], hf_threshold, min_debt_usd),
        scan_morpho_positions(session, rpc_url, watchlist["morpho_positions"], hf_threshold, token_cache),
    )

    save_json(WATCHLIST_PATH, watchlist)
    save_json(TOKEN_CACHE_PATH, token_cache)

    est_gas_eth = (gas_price_wei * est_gas_units) / 1e18
    ts = time.strftime("%H:%M:%S")
    print("=" * 92)
    print(
        f"[{ts}] block={latest_block} scanned={from_block}->{latest_block} "
        f"gas={gas_price_wei/1e9:.4f} gwei est_liq_gas={est_gas_eth:.6f} ETH (READ-ONLY)"
    )
    print(
        f"Watchlist: Aave={len(watchlist['aave_users'])} users | Morpho={len(watchlist['morpho_positions'])} pos | "
        f"Recent liquidations: Aave={aave_liqs}, Morpho={morpho_liqs}"
    )

    # Print Aave V3 results
    print("\n--- Aave V3 (Mainnet) Riskiest Positions ---")
    aave_liq_ready = [p for p in aave_res if p.hf < 1.0]
    aave_watch = [p for p in aave_res if p.hf < hf_threshold]
    print(f"  Active >= ${min_debt_usd:,.0f}: {len(aave_res)} | LIQUIDATABLE (HF<1.0): {len(aave_liq_ready)} | HF<{hf_threshold:.2f}: {len(aave_watch)}")
    print(f"  {'Status':<13} {'Borrower':<14} {'HF':>7} {'Debt($)':>12} {'Collat($)':>12} {'Est.Bonus($)':>18}")
    for p in aave_res[:top_n]:
        bonus_str = f"${p.est_bonus_usd_low:,.0f}-{p.est_bonus_usd_high:,.0f}"
        print(
            f"  {p.status:<13} {p.user[:8]}..{p.user[-4:]:<4} {p.hf:>7.4f} "
            f"{p.debt_usd:>12,.2f} {p.collateral_usd:>12,.2f} {bonus_str:>18}"
        )

    # Print Morpho Blue results
    print("\n--- Morpho Blue (Mainnet) Riskiest Positions ---")
    morpho_liq_ready = [p for p in morpho_res if p.hf < 1.0]
    morpho_watch = [p for p in morpho_res if p.hf < hf_threshold]
    print(f"  Active borrow pos: {len(morpho_res)} | LIQUIDATABLE (HF<1.0): {len(morpho_liq_ready)} | HF<{hf_threshold:.2f}: {len(morpho_watch)}")
    print(f"  {'Status':<13} {'Market':<15} {'Borrower':<14} {'HF':>7} {'Debt':>14} {'LLTV':>6} {'LIF%':>6} {'Est.Bonus':>14}")
    for p in morpho_res[:top_n]:
        debt_str = f"{p.debt_raw:.4g} {p.loan_symbol}"
        bonus_str = f"{p.est_bonus_loan:.4g} {p.loan_symbol}"
        print(
            f"  {p.status:<13} {p.pair_label[:14]:<15} {p.user[:8]}..{p.user[-4:]:<4} "
            f"{p.hf:>7.4f} {debt_str:>14} {p.lltv_pct:>5.1f}% {p.lif_bonus_pct:>5.2f}% {bonus_str:>14}"
        )
    print()


async def main_async(args: argparse.Namespace) -> None:
    cfg = load_config()
    rpc_url = args.rpc or cfg.rpc_http_url
    async with aiohttp.ClientSession(headers={"User-Agent": "mev-liquidation-monitor/1.0"}) as session:
        while True:
            try:
                await run_scan(
                    session,
                    rpc_url,
                    args.lookback,
                    args.hf_threshold,
                    args.min_debt_usd,
                    args.top,
                    args.est_gas,
                )
            except Exception as exc:
                print(f"[warn] liquidation scan error: {exc}")
            if args.once:
                break
            await asyncio.sleep(args.interval)


def main() -> None:
    parser = argparse.ArgumentParser(description="Read-only Aave V3 & Morpho Blue liquidation monitor")
    parser.add_argument("--rpc", default="", help="Override HTTP JSON-RPC URL")
    parser.add_argument("--lookback", type=int, default=3500, help="Initial block lookback for Borrow logs")
    parser.add_argument("--interval", type=int, default=15, help="Poll interval in seconds")
    parser.add_argument("--hf-threshold", type=float, default=1.10, help="Watch threshold for HF")
    parser.add_argument("--min-debt-usd", type=float, default=100.0, help="Min Aave debt (USD) to show")
    parser.add_argument("--top", type=int, default=12, help="Show top N riskiest positions per protocol")
    parser.add_argument("--est-gas", type=int, default=450000, help="Estimated flash-liquidation gas units")
    parser.add_argument("--once", action="store_true", help="Run one scan and exit")
    args = parser.parse_args()

    try:
        asyncio.run(main_async(args))
    except KeyboardInterrupt:
        print("\nStopped by user.")


if __name__ == "__main__":
    main()
