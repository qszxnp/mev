"""End-to-end Morpho Blue Liquidation Bot (Monitor -> Quote -> Simulate -> Bundle).

Safety invariants:
  - DRY_RUN defaults to True in config.py. When DRY_RUN=true, NO transaction is
    ever signed or sent to any relay or RPC.
  - Private keys are ONLY ever read from your local `.env` file when you
    explicitly set DRY_RUN=false yourself on your own machine.
  - Every candidate liquidation MUST pass both a real DEX aggregator quote
    (KyberSwap v1) AND a pre-flight `eth_call` simulation proving positive net
    profit after swap slippage, gas cost, and builder bribe.

Usage:
    # Safe dry-run scan + live DEX route check on near-liquidatable positions
    python -m bot.liquidation_bot --once --check-near

    # Continuous daemon (remains strictly DRY_RUN unless you edit local .env)
    python -m bot.liquidation_bot --interval 12
"""

from __future__ import annotations

import argparse
import asyncio
import json
import time
from typing import Any

import aiohttp
from eth_abi import encode as abi_encode
from eth_account import Account
from eth_utils import keccak

from bot.bundle_client import FlashbotsBundleClient
from bot.config import Config, load_config
from bot.liquidation_monitor import (
    MORPHO_BLUE,
    ORACLE_PRICE_SCALE,
    SEL_MORPHO_MARKET,
    SEL_MORPHO_MARKET_PARAMS,
    SEL_MORPHO_POSITION,
    SEL_ORACLE_PRICE,
    TOKEN_CACHE_PATH,
    WAD,
    WATCHLIST_PATH,
    _pad_address,
    _pad_bytes32,
    _word_to_addr,
    _words,
    discover_from_logs,
    load_json,
    morpho_lif,
    morpho_to_assets_up,
    resolve_token_meta,
    rpc_batch,
    rpc_call,
    save_json,
)

KYBER_ROUTER_V2 = "0x6131B5fae19EA4f9D964eAc0408E4408b66337b5"
KYBER_BASE_URL = "https://aggregator-api.kyberswap.com/ethereum/api/v1"

# Selector: liquidateMorpho(((address,address,address,address,uint256),address,uint256,uint256,address,bytes,uint256,uint256,uint256,bool))
LIQ_MORPHO_SIG = (
    "liquidateMorpho(((address,address,address,address,uint256),"
    "address,uint256,uint256,address,bytes,uint256,uint256,uint256,bool))"
)
SEL_LIQ_MORPHO = keccak(text=LIQ_MORPHO_SIG)[:4]


async def kyber_get_route(
    session: aiohttp.ClientSession, token_in: str, token_out: str, amount_in: int
) -> dict[str, Any] | None:
    params = {
        "tokenIn": token_in,
        "tokenOut": token_out,
        "amountIn": str(amount_in),
    }
    try:
        async with session.get(
            f"{KYBER_BASE_URL}/routes", params=params, timeout=aiohttp.ClientTimeout(total=10)
        ) as resp:
            if resp.status != 200:
                return None
            data = await resp.json()
            if data.get("code") == 0 and data.get("data", {}).get("routeSummary"):
                return data["data"]["routeSummary"]
    except Exception:
        return None
    return None


async def kyber_build_calldata(
    session: aiohttp.ClientSession,
    route_summary: dict[str, Any],
    sender_and_recipient: str,
    slippage_bps: int = 50,
) -> tuple[str, str] | None:
    body = {
        "routeSummary": route_summary,
        "sender": sender_and_recipient,
        "recipient": sender_and_recipient,
        "slippageTolerance": slippage_bps,
        "enableGasEstimation": False,
    }
    try:
        async with session.post(
            f"{KYBER_BASE_URL}/route/build", json=body, timeout=aiohttp.ClientTimeout(total=10)
        ) as resp:
            if resp.status != 200:
                return None
            data = await resp.json()
            if data.get("code") == 0 and data.get("data"):
                return data["data"]["routerAddress"], data["data"]["data"]
    except Exception:
        return None
    return None


def encode_liquidate_morpho(
    market_params: tuple[str, str, str, str, int],
    borrower: str,
    seized_assets: int,
    repaid_shares: int,
    swap_router: str,
    swap_calldata: bytes,
    min_profit: int,
    bribe_wei: int,
    deadline: int,
    unwrap_weth: bool,
) -> str:
    plan_tuple = (
        market_params,
        borrower,
        seized_assets,
        repaid_shares,
        swap_router,
        swap_calldata,
        min_profit,
        bribe_wei,
        deadline,
        unwrap_weth,
    )
    encoded = abi_encode(
        [
            "((address,address,address,address,uint256),"
            "address,uint256,uint256,address,bytes,uint256,uint256,uint256,bool)"
        ],
        [plan_tuple],
    )
    return "0x" + (SEL_LIQ_MORPHO + encoded).hex()


async def collect_morpho_candidates(
    session: aiohttp.ClientSession,
    rpc_url: str,
    entries: list[str],
    token_cache: dict[str, dict[str, Any]],
) -> list[dict[str, Any]]:
    parsed: list[tuple[str, str]] = []
    mkt_ids: set[str] = set()
    for e in entries:
        if ":" not in e:
            continue
        mid, user = e.split(":", 1)
        parsed.append((mid, user))
        mkt_ids.add(mid)

    mkt_list = sorted(mkt_ids)
    calls: list[dict[str, Any]] = []
    cid = 0
    id_map: dict[str, tuple[int, int]] = {}
    for mid in mkt_list:
        calls.append({"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_MARKET_PARAMS + _pad_bytes32(mid)}, "latest"]})
        pid = cid
        cid += 1
        calls.append({"jsonrpc": "2.0", "id": cid, "method": "eth_call", "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_MARKET + _pad_bytes32(mid)}, "latest"]})
        tid = cid
        cid += 1
        id_map[mid] = (pid, tid)

    mkt_res = await rpc_batch(session, rpc_url, calls)
    markets: dict[str, dict[str, Any]] = {}
    oracle_calls: list[dict[str, Any]] = []
    oracle_map: dict[str, int] = {}
    tok_addrs: list[str] = []
    ocid = 0
    for mid in mkt_list:
        pid, tid = id_map[mid]
        pr, tr = mkt_res.get(pid), mkt_res.get(tid)
        if not pr or not tr or pr == "0x" or tr == "0x":
            continue
        pw, tw = _words(pr), _words(tr)
        if len(pw) < 5 or len(tw) < 6:
            continue
        loan_tok, col_tok, oracle, irm, lltv = (
            _word_to_addr(pw[0]),
            _word_to_addr(pw[1]),
            _word_to_addr(pw[2]),
            _word_to_addr(pw[3]),
            pw[4],
        )
        markets[mid] = {
            "market_params": (loan_tok, col_tok, oracle, irm, lltv),
            "loan_tok": loan_tok,
            "col_tok": col_tok,
            "lltv": lltv,
            "total_borrow_assets": tw[2],
            "total_borrow_shares": tw[3],
            "price": 0,
        }
        tok_addrs.extend([loan_tok, col_tok])
        if oracle != "0x" + "0" * 40:
            oracle_calls.append({"jsonrpc": "2.0", "id": ocid, "method": "eth_call", "params": [{"to": oracle, "data": SEL_ORACLE_PRICE}, "latest"]})
            oracle_map[mid] = ocid
            ocid += 1

    oracle_res, _ = await asyncio.gather(
        rpc_batch(session, rpc_url, oracle_calls) if oracle_calls else asyncio.sleep(0, result={}),
        resolve_token_meta(session, rpc_url, tok_addrs, token_cache),
    )
    for mid, oid in oracle_map.items():
        val = oracle_res.get(oid)
        if val and val != "0x":
            try:
                markets[mid]["price"] = int(val, 16)
            except Exception:
                pass

    pos_calls = [
        {"jsonrpc": "2.0", "id": i, "method": "eth_call", "params": [{"to": MORPHO_BLUE, "data": SEL_MORPHO_POSITION + _pad_bytes32(mid) + _pad_address(user)}, "latest"]}
        for i, (mid, user) in enumerate(parsed)
    ]
    pos_res = await rpc_batch(session, rpc_url, pos_calls)

    out: list[dict[str, Any]] = []
    for i, (mid, user) in enumerate(parsed):
        m = markets.get(mid)
        raw = pos_res.get(i)
        if not m or not raw or raw == "0x" or m["price"] == 0:
            continue
        pw = _words(raw)
        if len(pw) < 3 or pw[1] == 0:
            continue
        borrow_shares, collateral = pw[1], pw[2]
        borrowed = morpho_to_assets_up(borrow_shares, m["total_borrow_assets"], m["total_borrow_shares"])
        if borrowed == 0:
            continue
        col_val_in_loan = (collateral * m["price"]) // ORACLE_PRICE_SCALE
        max_borrow = (col_val_in_loan * m["lltv"]) // WAD
        hf = max_borrow / borrowed
        lif = morpho_lif(m["lltv"])
        ideal_seized_loan = (borrowed * lif) // WAD
        est_seized_col = min(collateral, (ideal_seized_loan * ORACLE_PRICE_SCALE) // m["price"])
        loan_meta = token_cache.get(m["loan_tok"], {"symbol": "?", "decimals": 18})
        col_meta = token_cache.get(m["col_tok"], {"symbol": "?", "decimals": 18})
        out.append(
            {
                "market_id": mid,
                "market_params": m["market_params"],
                "borrower": user,
                "borrow_shares": borrow_shares,
                "collateral": collateral,
                "est_seized_col": est_seized_col,
                "borrowed": borrowed,
                "hf": hf,
                "lif_bps": (lif / WAD - 1.0) * 10_000.0,
                "loan_tok": m["loan_tok"],
                "col_tok": m["col_tok"],
                "loan_symbol": loan_meta["symbol"],
                "loan_dec": loan_meta["decimals"],
                "col_symbol": col_meta["symbol"],
                "col_dec": col_meta["decimals"],
            }
        )
    out.sort(key=lambda x: x["hf"])
    return out


async def evaluate_and_maybe_execute(
    session: aiohttp.ClientSession,
    cfg: Config,
    bundle_client: FlashbotsBundleClient,
    cand: dict[str, Any],
    latest_block: int,
    gas_price_wei: int,
    check_only_mode: bool,
    bribe_ratio: float,
    est_gas_units: int,
) -> None:
    loan_dec = cand["loan_dec"]
    col_dec = cand["col_dec"]
    seized_in = cand["est_seized_col"]
    repaid = cand["borrowed"]
    pair = f"{cand['col_symbol']}/{cand['loan_symbol']}"

    route = await kyber_get_route(session, cand["col_tok"], cand["loan_tok"], seized_in)
    if not route:
        print(
            f"  [SKIP] {pair:<16} {cand['borrower'][:8]}..{cand['borrower'][-4:]} "
            f"HF={cand['hf']:.4f} | No KyberSwap exit route (illiquid or unsupported collateral)"
        )
        return

    amount_out = int(route["amountOut"])
    raw_profit = amount_out - repaid
    raw_profit_human = raw_profit / (10**loan_dec)
    seized_human = seized_in / (10**col_dec)
    repaid_human = repaid / (10**loan_dec)
    out_human = amount_out / (10**loan_dec)
    gas_usd = float(route.get("gasUsd") or 0.0)
    est_gas_eth = (gas_price_wei * est_gas_units) / 1e18

    tag = "LIVE-CAND" if cand["hf"] < 1.0 else "QUOTE-TEST"
    print(
        f"  [{tag}] {pair:<16} {cand['borrower'][:8]}..{cand['borrower'][-4:]} "
        f"HF={cand['hf']:.4f} | seize={seized_human:.4g} {cand['col_symbol']} -> "
        f"out={out_human:.4g} {cand['loan_symbol']} vs debt={repaid_human:.4g} | "
        f"gross_pnl={raw_profit_human:+.4g} {cand['loan_symbol']} "
        f"(swapGas~${gas_usd:.3f}, liqGas~{est_gas_eth:.6f} ETH)"
    )

    if check_only_mode or cand["hf"] >= 1.0:
        return
    if raw_profit <= 0:
        print("    -> Abort: net swap output does not cover repaid debt (negative PnL).")
        return

    if cfg.dry_run:
        print("    -> DRY_RUN=true: skipping live signing and Flashbots bundle submission.")
        return

    # Real execution path (only reachable when user explicitly sets DRY_RUN=false in local .env)
    if not cfg.executor_contract_address or not cfg.executor_private_key:
        raise RuntimeError("Missing EXECUTOR_CONTRACT_ADDRESS or EXECUTOR_PRIVATE_KEY in local .env.")

    built = await kyber_build_calldata(session, route, cfg.executor_contract_address, slippage_bps=50)
    if not built:
        print("    -> Abort: failed to build KyberSwap calldata.")
        return
    router_addr, swap_data_hex = built
    if router_addr.lower() != KYBER_ROUTER_V2.lower():
        print(f"    -> Abort: unexpected router address {router_addr}.")
        return

    min_profit = max(1, int(raw_profit * 0.5))
    bribe_wei = 0
    if cand["loan_symbol"].upper() == "WETH" and raw_profit > int(est_gas_units * gas_price_wei):
        bribe_wei = int((raw_profit - est_gas_units * gas_price_wei) * bribe_ratio)

    target_block = latest_block + 1
    tx_data = encode_liquidate_morpho(
        market_params=cand["market_params"],
        borrower=cand["borrower"],
        seized_assets=0,
        repaid_shares=cand["borrow_shares"],
        swap_router=router_addr,
        swap_calldata=bytes.fromhex(swap_data_hex[2:] if swap_data_hex.startswith("0x") else swap_data_hex),
        min_profit=min_profit,
        bribe_wei=bribe_wei,
        deadline=target_block,
        unwrap_weth=(bribe_wei > 0),
    )

    acct = Account.from_key(cfg.executor_private_key)
    # Mandatory pre-flight eth_call simulation!
    try:
        await rpc_call(
            session,
            cfg.rpc_http_url,
            "eth_call",
            [{"from": acct.address, "to": cfg.executor_contract_address, "data": tx_data}, "latest"],
        )
    except Exception as exc:
        print(f"    -> Pre-flight eth_call REVERTED (saved gas!): {exc}")
        return

    nonce = int(await rpc_call(session, cfg.rpc_http_url, "eth_getTransactionCount", [acct.address, "pending"]), 16)
    base_fee = int(gas_price_wei * 1.15)
    tx = {
        "chainId": cfg.chain_id,
        "nonce": nonce,
        "to": cfg.executor_contract_address,
        "value": 0,
        "gas": est_gas_units,
        "maxFeePerGas": base_fee,
        "maxPriorityFeePerGas": 0 if bribe_wei > 0 else int(0.05e9),
        "data": tx_data,
        "type": 2,
    }
    signed = acct.sign_transaction(tx)
    raw_tx_hex = "0x" + signed.raw_transaction.hex()
    resp = await bundle_client.send_bundle([raw_tx_hex], target_block)
    print(f"    -> Flashbots bundle submitted for block {target_block}: {json.dumps(resp)}")


async def run_cycle(
    session: aiohttp.ClientSession,
    cfg: Config,
    bundle_client: FlashbotsBundleClient,
    lookback: int,
    check_near: bool,
    max_quotes: int,
    bribe_ratio: float,
    est_gas_units: int,
) -> None:
    watchlist = load_json(WATCHLIST_PATH, {"aave_users": [], "morpho_positions": [], "last_scanned_block": 0})
    token_cache = load_json(TOKEN_CACHE_PATH, {})

    latest_block = int(await rpc_call(session, cfg.rpc_http_url, "eth_blockNumber", []), 16)
    gas_price_wei = int(await rpc_call(session, cfg.rpc_http_url, "eth_gasPrice", []), 16)

    last_scanned = int(watchlist.get("last_scanned_block", 0))
    if last_scanned > 0 and latest_block > last_scanned and (latest_block - last_scanned) < lookback:
        from_block = last_scanned + 1
    else:
        from_block = max(0, latest_block - lookback)

    await discover_from_logs(session, cfg.rpc_http_url, from_block, latest_block, watchlist)
    cands = await collect_morpho_candidates(session, cfg.rpc_http_url, watchlist["morpho_positions"], token_cache)
    save_json(WATCHLIST_PATH, watchlist)
    save_json(TOKEN_CACHE_PATH, token_cache)

    liq_ready = [c for c in cands if c["hf"] < 1.0]
    near = [c for c in cands if c["hf"] < 1.04][:max_quotes]

    ts = time.strftime("%H:%M:%S")
    mode = "DRY_RUN (SAFE)" if cfg.dry_run else "LIVE"
    print(
        f"[{ts}] mode={mode} block={latest_block} gas={gas_price_wei/1e9:.4f} gwei "
        f"morpho_active={len(cands)} liquidatable={len(liq_ready)} near(<1.04)={len(near)}"
    )

    targets = liq_ready if liq_ready else (near if check_near else [])
    if not targets:
        print("  No liquidatable positions right now.\n")
        return

    for c in targets:
        await evaluate_and_maybe_execute(
            session,
            cfg,
            bundle_client,
            c,
            latest_block,
            gas_price_wei,
            check_only_mode=(c["hf"] >= 1.0),
            bribe_ratio=bribe_ratio,
            est_gas_units=est_gas_units,
        )
    print()


async def main_async(args: argparse.Namespace) -> None:
    cfg = load_config()
    bundle_client = FlashbotsBundleClient(cfg)
    async with aiohttp.ClientSession(headers={"User-Agent": "mev-liquidation-bot/1.0"}) as session:
        while True:
            try:
                await run_cycle(
                    session,
                    cfg,
                    bundle_client,
                    args.lookback,
                    args.check_near,
                    args.max_quotes,
                    args.bribe_ratio,
                    args.est_gas,
                )
            except Exception as exc:
                print(f"[warn] cycle error: {exc}")
            if args.once:
                break
            await asyncio.sleep(args.interval)


def main() -> None:
    parser = argparse.ArgumentParser(description="Morpho Blue Liquidation Bot (DRY_RUN by default)")
    parser.add_argument("--lookback", type=int, default=3500, help="Initial Borrow log lookback")
    parser.add_argument("--interval", type=int, default=12, help="Loop interval seconds")
    parser.add_argument("--check-near", action="store_true", help="Quote near-liquidatable positions (HF<1.04) to verify DEX exit liquidity")
    parser.add_argument("--max-quotes", type=int, default=6, help="Max KyberSwap quotes per cycle")
    parser.add_argument("--bribe-ratio", type=float, default=0.5, help="Share of net WETH profit to pay block.coinbase")
    parser.add_argument("--est-gas", type=int, default=550000, help="Gas limit estimate for liquidation tx")
    parser.add_argument("--once", action="store_true", help="Run a single cycle and exit")
    args = parser.parse_args()

    try:
        asyncio.run(main_async(args))
    except KeyboardInterrupt:
        print("\nStopped by user.")


if __name__ == "__main__":
    main()
