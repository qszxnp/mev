#!/usr/bin/env python3
"""
KyberSwap cross-venue cycle arbitrage executor (Morpho Blue 0-fee flash loan).

Strategy (matching on-chain 0x5738C66F... searcher behaviour):
  1. Quote token A -> B -> A cycles across all venues aggregated by KyberSwap
     (Uniswap V3/V4, Curve, Ekubo, Fluid, Bebop/Kipseli/Goliath RFQ props, ...).
  2. When the round-trip is profitable after fees + gas, build both swap legs
     for our AtomicArbExecutor contract.
  3. Execute atomically inside a Morpho Blue flash loan:
       approve -> swap A->B -> approve -> swap B->A -> Morpho pulls principal.
     Profit stays in the executor contract; every step reverts atomically if
     minProfit / deadline is not met, so principal can never be lost.
  4. Simulate the full transaction with eth_call before broadcasting.
"""
import argparse, asyncio, json, os, sys, time
import aiohttp
from web3 import Web3
from dotenv import load_dotenv

load_dotenv("/home/ubuntu/mev/.env")
API = "https://aggregator-api.kyberswap.com/ethereum/api/v1"
HDR = {"User-Agent": "curl/8.5.0", "Content-Type": "application/json"}

class RateLimiter:
    def __init__(self, min_interval=0.30):
        self.min_interval = min_interval
        self.lock = asyncio.Lock()
        self.next_t = 0.0
    async def wait(self):
        async with self.lock:
            now = time.monotonic()
            if self.next_t > now:
                await asyncio.sleep(self.next_t - now)
            self.next_t = time.monotonic() + self.min_interval
RL = None

TOKENS = {
    "WETH": ("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", 18, 1500.0),
    "USDT": ("0xdAC17F958D2ee523a2206206994597C13D831ec7", 6, 1.0),
    "USDC": ("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", 6, 1.0),
    "DAI":  ("0x6B175474E89094C44Da98b954EedeAC495271d0F", 18, 1.0),
    "WBTC": ("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599", 8, 45000.0),
}
ERC20_ABI = [
    {"name": "approve", "type": "function", "stateMutability": "nonpayable",
     "inputs": [{"name": "s", "type": "address"}, {"name": "a", "type": "uint256"}],
     "outputs": [{"name": "", "type": "bool"}]},
    {"name": "balanceOf", "type": "function", "stateMutability": "view",
     "inputs": [{"name": "a", "type": "address"}], "outputs": [{"name": "", "type": "uint256"}]},
]

# (token A, token B, list of USD notional sizes to probe)
CYCLES = [
    ("WETH", "USDT", [15000, 30000]),
    ("WETH", "USDC", [15000, 30000]),
    ("USDC", "USDT", [30000]),
]

def load_executor_abi():
    p = "/home/ubuntu/mev/contracts/out/AtomicArbExecutor.sol/AtomicArbExecutor.json"
    return json.load(open(p))["abi"]

async def http_json(session, method, url, body=None, timeout=10):
    try:
        async with session.request(method, url, json=body, headers=HDR,
                                   timeout=aiohttp.ClientTimeout(total=timeout)) as r:
            if r.status != 200:
                txt = await r.text()
                print(f"   [api] {method} status={r.status} body={txt[:200]}")
                return None
            return await r.json(content_type=None)
    except Exception as e:
        print(f"   [api] {method} exception: {e}")
        return None

async def kyber_route(session, ta, tb, amount):
    url = f"{API}/routes?tokenIn={TOKENS[ta][0].lower()}&tokenOut={TOKENS[tb][0].lower()}&amountIn={int(amount)}"
    for attempt in range(3):
        if RL: await RL.wait()
        j = await http_json(session, "GET", url)
        if j and "data" in j:
            return j["data"]["routeSummary"]
        await asyncio.sleep(1.2)
    return None

async def kyber_build(session, rs, sender, recipient, slippage=30, deadline_sec=90):
    body = {"routeSummary": rs, "sender": sender, "recipient": recipient,
            "slippageTolerance": slippage, "deadline": int(time.time()) + deadline_sec,
            "source": "mev-bot"}
    for attempt in range(3):
        if RL: await RL.wait()
        j = await http_json(session, "POST", f"{API}/route/build", body, timeout=15)
        if j and "data" in j:
            return j["data"]
        await asyncio.sleep(1.0)
    return None

def encode_approve(w3, token, spender, amount):
    c = w3.eth.contract(address=Web3.to_checksum_address(token), abi=ERC20_ABI)
    return c.functions.approve(Web3.to_checksum_address(spender), int(amount))._encode_transaction_data()

def build_plan_fn(w3, abi, executor, ta, tb, amt, amt2, min_profit, deadline, b1, b2):
    steps = [
        {"target": Web3.to_checksum_address(TOKENS[ta][0]), "value": 0,
         "data": encode_approve(w3, TOKENS[ta][0], b1["routerAddress"], amt)},
        {"target": Web3.to_checksum_address(b1["routerAddress"]), "value": 0, "data": b1["data"]},
        {"target": Web3.to_checksum_address(TOKENS[tb][0]), "value": 0,
         "data": encode_approve(w3, TOKENS[tb][0], b2["routerAddress"], 0)},
        {"target": Web3.to_checksum_address(TOKENS[tb][0]), "value": 0,
         "data": encode_approve(w3, TOKENS[tb][0], b2["routerAddress"], amt2)},
        {"target": Web3.to_checksum_address(b2["routerAddress"]), "value": 0, "data": b2["data"]},
    ]
    plan = {
        "profitToken": Web3.to_checksum_address(TOKENS[ta][0]),
        "minProfit": int(min_profit),
        "bribeWei": 0,
        "deadline": int(deadline),
        "unwrapWethForBribe": False,
        "steps": steps,
    }
    c = w3.eth.contract(address=Web3.to_checksum_address(executor), abi=abi)
    return c.functions.executeMorphoFlashArb(
        Web3.to_checksum_address(TOKENS[ta][0]), int(amt), plan)

def get_eth_usd(w3):
    try:
        oracle = Web3.to_checksum_address("0x5f4eC3Df9cbd43714FE2740f5E3616155c5b8419")
        abi = [{"name": "latestRoundData", "type": "function", "stateMutability": "view", "inputs": [],
                "outputs": [{"name": "r", "type": "uint80"}, {"name": "a", "type": "int256"},
                            {"name": "s", "type": "uint256"}, {"name": "t", "type": "uint256"},
                            {"name": "x", "type": "uint80"}]}]
        r = w3.eth.contract(address=oracle, abi=abi).functions.latestRoundData().call()
        return r[1] / 1e8
    except Exception:
        return 1500.0

async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rpc", default=os.getenv("RPC_HTTP_URL"))
    ap.add_argument("--executor", required=True)
    ap.add_argument("--send", action="store_true", help="broadcast profitable simulated tx")
    ap.add_argument("--duration", type=float, default=600.0, help="max seconds to hunt")
    ap.add_argument("--min-net-usd", type=float, default=0.60, help="min expected net profit after gas")
    ap.add_argument("--buffer-ppm", type=int, default=5, help="safety buffer (parts per million) on leg-1 output")
    ap.add_argument("--max-reverts", type=int, default=2)
    args = ap.parse_args()

    w3 = Web3(Web3.HTTPProvider(args.rpc, request_kwargs={"timeout": 30}))
    abi = load_executor_abi()
    wallet = Web3.to_checksum_address(os.getenv("wallet_address"))
    executor = Web3.to_checksum_address(args.executor)
    eth_usd = get_eth_usd(w3)
    print(f"[init] wallet={wallet} executor={executor} ETH/USD={eth_usd:.2f} send={args.send}")
    code = w3.eth.get_code(executor)
    if len(code) == 0:
        print("ERROR: executor has no code"); sys.exit(1)

    deadline = time.time() + args.duration
    reverts = 0
    sem = asyncio.Semaphore(3)
    global RL
    RL = RateLimiter(0.55)
    async with aiohttp.ClientSession() as session:
        async def guarded_route(ta, tb, amt):
            async with sem:
                return await kyber_route(session, ta, tb, amt)
        while time.time() < deadline:
            try:
                blk = w3.eth.get_block("latest")
                base_fee = blk.get("baseFeePerGas", w3.eth.gas_price)
                block_num = blk.number
            except Exception as e:
                print(f"[rpc] block fetch error: {e}"); await asyncio.sleep(1); continue
            base_gwei = base_fee / 1e9

            # Stage 1: fast route-only scan of all cycles/sizes
            tasks = []
            meta = []
            for ta, tb, sizes in CYCLES:
                for usd in sizes:
                    amt = int(usd / eth_usd * 10**TOKENS[ta][1])
                    tasks.append(guarded_route(ta, tb, amt))
                    meta.append(("r1", ta, tb, usd, amt))
            r1s = await asyncio.gather(*tasks)
            # second legs depend on r1 outputs -> another concurrent round
            tasks2 = []; meta2 = []
            for (tag, ta, tb, usd, amt), rs1 in zip(meta, r1s):
                if not rs1: continue
                o1 = int(rs1["amountOut"])
                if o1 <= 0: continue
                tasks2.append(guarded_route(tb, ta, o1))
                meta2.append((ta, tb, usd, amt, rs1, o1))
            r2s = await asyncio.gather(*tasks2)

            cands = []
            for (ta, tb, usd, amt, rs1, o1), rs2 in zip(meta2, r2s):
                if not rs2: continue
                o2 = int(rs2["amountOut"])
                # value of returned A + any leftover B (none in quote-only pass)
                profit_a = o2 - amt
                prof_usd = profit_a / 10**TOKENS[ta][1] * TOKENS[ta][2] * (eth_usd / 1500.0 if ta == "WETH" else 1.0)
                if ta == "WETH":
                    prof_usd = profit_a / 1e18 * eth_usd
                gas = int(rs1.get("gas", 0)) + int(rs2.get("gas", 0)) + 650_000
                gas_usd = gas * base_fee / 1e18 * eth_usd
                net = prof_usd - gas_usd
                if net > args.min_net_usd:
                    cands.append((net, prof_usd, gas_usd, ta, tb, usd, amt, rs1, rs2))
            cands.sort(key=lambda x: -x[0])
            if cands:
                print(f"[{time.strftime('%H:%M:%S')}] block={block_num} base={base_gwei:.4f}gwei candidates={len(cands)} best: "
                      f"{cands[0][3]}/{cands[0][4]} ${cands[0][5]} gross=${cands[0][1]:.3f} gas=${cands[0][2]:.3f} net=${cands[0][0]:.3f}")
            else:
                print(f"[{time.strftime('%H:%M:%S')}] block={block_num} base={base_gwei:.4f}gwei no candidate (best net below ${args.min_net_usd})")
                await asyncio.sleep(0.4)
                continue

            # Stage 2: build precise calldata for top candidate(s)
            for cand in cands[:2]:
                net, prof_usd, gas_usd, ta, tb, usd, amt, rs1_q, rs2_q = cand
                async with sem:
                    b1 = await kyber_build(session, rs1_q, executor, executor, slippage=30, deadline_sec=60)
                if not b1:
                    print("   build1 failed; skip"); continue
                o1 = int(b1["amountOut"])
                amt2 = o1 * (1_000_000 - args.buffer_ppm) // 1_000_000
                async with sem:
                    rs2 = await kyber_route(session, tb, ta, amt2)
                    if not rs2:
                        print("   route2 failed; skip"); continue
                    b2 = await kyber_build(session, rs2, executor, executor, slippage=30, deadline_sec=60)
                if not b2:
                    print("   build2 failed; skip"); continue
                o2 = int(b2["amountOut"])
                weth_profit = o2 - amt
                if weth_profit <= 0:
                    print(f"   build legs weth_profit={weth_profit} <=0 after buffer; skip"); continue
                leftover_b = o1 - amt2
                # convert leftover B to A at leg2 execution rate
                leftover_a = leftover_b * o2 / amt2 if amt2 > 0 else 0
                total_profit_a = weth_profit + leftover_a
                total_usd = total_profit_a / 10**TOKENS[ta][1] * (eth_usd if ta == "WETH" else 1.0)
                actual_gas = int(b1.get("gas", 0)) + int(b2.get("gas", 0)) + 650_000
                actual_gas_usd = actual_gas * base_fee / 1e18 * eth_usd
                net2 = total_usd - actual_gas_usd
                v1 = [h["exchange"] for p in rs1_q.get("route", []) for h in p]
                v2 = [h["exchange"] for p in rs2.get("route", []) for h in p]
                print(f"   built {ta}->{tb}->{ta} ${usd}: o1={o1} amt2={amt2} o2={o2} wethProfit={weth_profit} leftB={leftover_b} "
                      f"total=${total_usd:.3f} gasEst=${actual_gas_usd:.3f} net=${net2:.3f} venues={v1}|{v2}")
                if net2 < args.min_net_usd:
                    print(f"   net2 ${net2:.3f} below threshold ${args.min_net_usd}; skip")
                    continue

                # refresh block for deadline
                try:
                    block_num = w3.eth.block_number
                except Exception:
                    pass
                min_profit = max(1, int(weth_profit * 0.7))
                fn = build_plan_fn(w3, abi, executor, ta, tb, amt, amt2, min_profit,
                                   block_num + 3, b1, b2)
                nonce = w3.eth.get_transaction_count(wallet, "pending")
                gas_price = w3.eth.gas_price
                max_fee = max(int(base_fee * 2), gas_price * 2)
                tx = fn.build_transaction({
                    "from": wallet, "gas": 8_000_000,
                    "maxFeePerGas": max_fee, "maxPriorityFeePerGas": 1_000_000,
                    "nonce": nonce, "chainId": 1,
                })
                try:
                    ret = w3.eth.call(tx, "latest")
                    sim_profit = int.from_bytes(ret[:32], "big") if len(ret) >= 32 else 0
                    print(f"   [SIM] eth_call OK profit={sim_profit} (minProfit={min_profit})")
                except Exception as e:
                    print(f"   [SIM] eth_call REVERT: {str(e)[:250]}")
                    try:
                        json.dump({"tx": tx, "block": block_num, "ta": ta, "tb": tb,
                                   "b1": b1, "b2": b2, "o1": o1, "amt2": amt2, "o2": o2,
                                   "venues1": v1, "venues2": v2,
                                   "router": b1.get("routerAddress")},
                                  open("/tmp/last_fail.json", "w"), default=str)
                        print("   [SIM] saved /tmp/last_fail.json")
                    except Exception as ee:
                        print("   save fail err", ee)
                    continue
                try:
                    g_est = w3.eth.estimate_gas(tx)
                    tx["gas"] = int(g_est * 1.25) + 30_000
                    gas_cost_usd = tx["gas"] * max_fee / 1e18 * eth_usd
                    print(f"   [GAS] estimate={g_est} limit={tx['gas']} maxCost=${gas_cost_usd:.3f}")
                except Exception as e:
                    print(f"   [GAS] estimate failed: {str(e)[:150]}")
                if not args.send:
                    print("   [dry-run] not sending"); continue
                if reverts >= args.max_reverts:
                    print("   too many reverted sends, stopping"); return

                pk = os.getenv("wallet_private_key")
                pk = pk if pk.startswith("0x") else "0x" + pk
                signed = w3.eth.account.sign_transaction(tx, pk)
                try:
                    h = w3.eth.send_raw_transaction(signed.rawTransaction)
                except Exception as e:
                    print(f"   send_raw_transaction error: {e}"); continue
                print(f"   [SENT] tx={h.hex()} targetBlock<={block_num+3} nonce={nonce}")
                try:
                    rc = w3.eth.wait_for_transaction_receipt(h, timeout=90)
                except Exception as e:
                    print(f"   receipt timeout/error: {e}"); continue
                print(f"   [MINED] block={rc.blockNumber} status={rc.status} gasUsed={rc.gasUsed} effPrice={rc.effectiveGasPrice/1e9:.4f}gwei")
                if rc.status == 1:
                    # report balances
                    cA = w3.eth.contract(address=Web3.to_checksum_address(TOKENS[ta][0]), abi=ERC20_ABI)
                    cB = w3.eth.contract(address=Web3.to_checksum_address(TOKENS[tb][0]), abi=ERC20_ABI)
                    balA = cA.functions.balanceOf(executor).call()
                    balB = cB.functions.balanceOf(executor).call()
                    print(f"   [SUCCESS] executor {ta} balance={balA} ({balA/10**TOKENS[ta][1]}), {tb} balance={balB} ({balB/10**TOKENS[tb][1]})")
                    return
                else:
                    reverts += 1
                    print("   [REVERTED ON-CHAIN]")
            await asyncio.sleep(0.2)

if __name__ == "__main__":
    asyncio.run(main())
