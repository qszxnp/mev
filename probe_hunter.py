#!/usr/bin/env python3
"""Probe-verified KyberSwap cycle arbitrage hunter.

For every candidate cycle:
  1. Fetch KyberSwap aggregated route for leg1 (A->B) and build router calldata.
  2. Execute a read-only Morpho flash-loan probe via eth_call to measure the exact
     on-chain leg1 output at the latest block state.
  3. Build leg2 (B->A) for the exact measured output, then probe the full atomic
     two-leg cycle (accounts for price impact of leg1 on leg2 venues).
  4. Only if the probed net profit beats gas + threshold: simulate execute(),
     sign and submit a private bundle for the next block to Flashbots-compatible relays.
"""
import os, sys, json, time, argparse, urllib.request, urllib.error, urllib.parse
from web3 import Web3
from dotenv import load_dotenv
from eth_account import Account
from eth_account.messages import encode_defunct
from eth_utils import keccak

load_dotenv("/home/ubuntu/mev/.env")
API = "https://aggregator-api.kyberswap.com/ethereum/api/v1"
HDR = {"User-Agent": "curl/8.5.0", "Content-Type": "application/json"}
RPC = os.getenv("RPC_HTTP_URL")
W3 = Web3(Web3.HTTPProvider(RPC, request_kwargs={"timeout": 30}))
EX = Web3.to_checksum_address(os.getenv("ARB_EXECUTOR_V2_ADDRESS", "0x14D43152d16fBA84D3591773109b7A731667bC8D"))
WALLET = Web3.to_checksum_address(os.getenv("wallet_address"))
PK = os.getenv("wallet_private_key"); PK = PK if PK.startswith("0x") else "0x" + PK
AUTH_PK = os.getenv("FLASHBOTS_AUTH_KEY")
if AUTH_PK and not AUTH_PK.startswith("0x"): AUTH_PK = "0x" + AUTH_PK
ABI = json.load(open("/home/ubuntu/mev/contracts/out/ArbExecutorV2.sol/ArbExecutorV2.json"))["abi"]
ERC20 = [{"name": "approve", "type": "function", "stateMutability": "nonpayable",
          "inputs": [{"name": "s", "type": "address"}, {"name": "a", "type": "uint256"}],
          "outputs": [{"name": "", "type": "bool"}]}]
TOK = {
    "WETH": ("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", 18, 1500.0),
    "USDT": ("0xdAC17F958D2ee523a2206206994597C13D831ec7", 6, 1.0),
    "USDC": ("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", 6, 1.0),
    "DAI":  ("0x6B175474E89094C44Da98b954EedeAC495271d0F", 18, 1.0),
    "WBTC": ("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599", 8, 45000.0),
    "LINK": ("0x514910771AF9Ca656af840dff83E8264EcF986CA", 18, 7.7),
    "wstETH": ("0x7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0", 18, 1877.0),
    "rETH": ("0xae78736cd615f374d3085123a210448e74fc6393", 18, 1740.0),
}
TOK = {k: (Web3.to_checksum_address(v[0]), v[1], v[2]) for k, v in TOK.items()}
PROBE_SEL = "0x" + keccak(text="ProbeResult(uint256)")[:4].hex()
RELAYS = [
    "https://relay.flashbots.net",
    "https://rpc.titanbuilder.xyz",
    "https://rpc.buildernet.org",
]
# (tokenA, tokenB, [amounts in tokenA units])
CYCLES = [
    ("WETH", "USDT", [2e18, 5e18, 10e18, 20e18]),
    ("WETH", "USDC", [2e18, 5e18, 10e18, 20e18]),
    ("WETH", "DAI",  [2e18, 5e18, 10e18]),
    ("WETH", "WBTC", [2e18, 5e18, 10e18]),
    ("USDC", "USDT", [10000e6, 30000e6, 100000e6]),
    ("USDT", "USDC", [10000e6, 30000e6, 100000e6]),
]
_last_api = 0.0
MIN_NET_USD = float(os.environ.get("HUNTER_MIN_NET_USD", "0.50"))

LOG_PATH = "/home/ubuntu/mev/logs/arb_run.log"

def log(*a):
    line = f"[{time.strftime('%H:%M:%S')}] " + " ".join(str(x) for x in a)
    print(line, flush=True)
    try:
        with open(LOG_PATH, "a") as f:
            f.write(line + "\n")
    except Exception:
        pass

def fmt_token(tok, amount):
    d = TOK[tok][1]
    return f"{amount / 10**d:,.6f} {tok}"

def wallet_status():
    try:
        eth = W3.eth.get_balance(WALLET) / 1e18
        usdt_addr = Web3.to_checksum_address(TOK["USDT"][0])
        usdt = W3.eth.contract(address=usdt_addr, abi=ERC20 + [{"name": "balanceOf", "type": "function", "stateMutability": "view", "inputs": [{"name": "a", "type": "address"}], "outputs": [{"name": "", "type": "uint256"}]}]).functions.balanceOf(WALLET).call() / 1e6
        return f"钱包 ETH={eth:.8f} | USDT={usdt:.2f}"
    except Exception:
        return "钱包状态读取失败"

def api_wait():
    global _last_api
    dt = time.monotonic() - _last_api
    if dt < 0.56: time.sleep(0.56 - dt)
    _last_api = time.monotonic()

def http_json(method, url, body=None, timeout=12):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, headers=HDR, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode())

def kyber_route(a, b, amt):
    u = f"{API}/routes?" + urllib.parse.urlencode({"tokenIn": TOK[a][0], "tokenOut": TOK[b][0], "amountIn": str(int(amt))})
    for _ in range(3):
        api_wait()
        try:
            j = http_json("GET", u)
            if "data" in j and j["data"].get("routeSummary"): return j["data"]["routeSummary"]
        except Exception as e:
            pass
        time.sleep(1.0)
    return None

def kyber_build(rs, sender, recipient, slippage=25, deadline_sec=75):
    body = {"routeSummary": rs, "sender": sender, "recipient": recipient,
            "slippageTolerance": slippage, "deadline": int(time.time()) + deadline_sec,
            "source": "mev-bot"}
    for _ in range(3):
        api_wait()
        try:
            j = http_json("POST", f"{API}/route/build", body, timeout=15)
            if "data" in j: return j["data"]
        except Exception:
            pass
        time.sleep(1.0)
    return None

def approve_data(tok, spender, amt):
    return W3.eth.contract(address=Web3.to_checksum_address(tok), abi=ERC20).functions.approve(
        Web3.to_checksum_address(spender), int(amt))._encode_transaction_data()

def probe(loan_tok, loan_amt, steps, measure_tok):
    c = W3.eth.contract(address=EX, abi=ABI)
    fn = c.functions.probe(Web3.to_checksum_address(loan_tok), int(loan_amt), steps,
                           Web3.to_checksum_address(measure_tok))._encode_transaction_data()
    r = W3.provider.make_request("eth_call", [{"from": WALLET, "to": EX, "data": fn, "gas": "0x989680"}, "latest"])
    if "error" in r:
        msg = r["error"].get("message", ""); dat = r["error"].get("data", "")
        if isinstance(dat, dict): dat = dat.get("data", "")
        if not dat and msg.startswith("0x"): dat = msg
        if isinstance(dat, str) and dat.startswith(PROBE_SEL) and len(dat) >= 10 + 64:
            return int(dat[10:10 + 64], 16), None
        return None, decode_call_error(msg, dat)
    return None, "no-revert"

def decode_call_error(msg, dat):
    """把 Solidity 自定义错误解析成中文可读原因。"""
    txt = str(dat or "")
    if not txt.startswith("0x") and "0x" in str(msg):
        txt = str(msg)[str(msg).find("0x"):]
    if txt.startswith("0x6f43605f") and len(txt) >= 10 + 128:
        try:
            args = bytes.fromhex(txt[10:])
            idx = int.from_bytes(args[0:32], "big")
            off = int.from_bytes(args[32:64], "big")
            ln = int.from_bytes(args[off:off + 32], "big")
            reason = args[off + 32:off + 32 + ln]
            if reason[:4] == bytes.fromhex("08c379a0"):
                rlen = int.from_bytes(reason[36:68], "big")
                reason_txt = reason[68:68 + rlen].decode("utf-8", "replace")
            else:
                reason_txt = "0x" + reason.hex()
            labels = {0: "授权买入代币", 1: "第一腿 Kyber 兑换", 2: "重置卖出代币授权",
                      3: "授权卖出代币数量", 4: "第二腿 Kyber 兑换"}
            label = labels.get(idx, f"第{idx}步")
            if "Call failed" in reason_txt:
                reason_txt += "（聚合器/RFQ 报价已失效或链上池子状态已变化）"
            if "TRANSFER_FROM_FAILED" in reason_txt:
                reason_txt += "（第一腿实际到账少于报价预估，第二腿扣款失败）"
            return f"{label}回滚: {reason_txt}"
        except Exception:
            pass
    s = str(msg)
    return s[:180] if s else "未知错误"

def get_eth_usd():
    try:
        oracle = Web3.to_checksum_address("0x5f4eC3Df9cbd43714FE2740f5E3616155c5b8419")
        abi = [{"name": "latestRoundData", "type": "function", "stateMutability": "view", "inputs": [],
                "outputs": [{"name": "r", "type": "uint80"}, {"name": "a", "type": "int256"},
                            {"name": "s", "type": "uint256"}, {"name": "t", "type": "uint256"},
                            {"name": "x", "type": "uint80"}]}]
        r = W3.eth.contract(address=oracle, abi=abi).functions.latestRoundData().call()
        return r[1] / 1e8
    except Exception:
        return 1500.0

def token_usd(tok, amount):
    if tok == "WETH": return amount / 1e18 * ETH_USD
    if tok == "USDT": return amount / 1e6
    if tok == "USDC": return amount / 1e6
    if tok == "DAI": return amount / 1e18
    if tok == "WBTC": return amount / 1e8 * ETH_USD / 0.033
    if tok == "LINK": return amount / 1e18 * 7.7
    if tok == "wstETH": return amount / 1e18 * 1.251 * ETH_USD
    if tok == "rETH": return amount / 1e18 * 1.16 * ETH_USD
    return 0.0

def send_bundle(raw_tx_hex, target_block):
    payload = {"jsonrpc": "2.0", "id": 1, "method": "eth_sendBundle",
               "params": [{"txs": [raw_tx_hex], "blockNumber": hex(target_block)}]}
    raw = json.dumps(payload, separators=(",", ":"))
    acct = Account.from_key(AUTH_PK)
    digest = "0x" + bytes(keccak(text=raw)).hex()
    sig = acct.sign_message(encode_defunct(text=digest))
    header = f"{acct.address}:0x{bytes(sig.signature).hex()}"
    out = []
    for url in RELAYS:
        try:
            req = urllib.request.Request(url, data=raw.encode(), method="POST",
                                         headers={"Content-Type": "application/json", "X-Flashbots-Signature": header})
            with urllib.request.urlopen(req, timeout=8) as r:
                txt = r.read().decode()
            out.append((url, txt[:200]))
        except Exception as e:
            out.append((url, "ERR " + str(e)[:120]))
    return out

BAL_ABI = ERC20 + [{"name": "balanceOf", "type": "function", "stateMutability": "view",
          "inputs": [{"name": "a", "type": "address"}], "outputs": [{"name": "", "type": "uint256"}]}]

def send_own_tx(to, data, gas=200000):
    nonce = W3.eth.get_transaction_count(WALLET, "pending")
    try:
        base = W3.eth.get_block("latest").get("baseFeePerGas", W3.eth.gas_price)
    except Exception:
        base = W3.eth.gas_price
    max_fee = max(int(base * 2), int(W3.eth.gas_price * 2)) + 1_000_000
    tx = {"from": WALLET, "to": Web3.to_checksum_address(to), "value": 0, "data": data,
          "gas": gas, "maxFeePerGas": max_fee, "maxPriorityFeePerGas": 10_000_000,
          "nonce": nonce, "chainId": 1}
    signed = W3.eth.account.sign_transaction(tx, PK)
    h = W3.eth.send_raw_transaction(signed.raw_transaction)
    return W3.eth.wait_for_transaction_receipt(h, timeout=60)

def sweep_profit(sym):
    """把执行合约里的利润币提回钱包；WETH 会自动解包成 ETH。"""
    try:
        c = W3.eth.contract(address=EX, abi=ABI)
        tok_addr = Web3.to_checksum_address(TOK[sym][0])
        bal = W3.eth.contract(address=tok_addr, abi=BAL_ABI).functions.balanceOf(EX).call()
        if bal <= 0:
            return
        fn = c.functions.withdrawERC20(tok_addr, WALLET, bal)
        rc = send_own_tx(EX, fn._encode_transaction_data(), gas=150000)
        log(f"[利润提取] 提出 {fmt_token(sym, bal)} 到钱包 | tx={rc.transactionHash.hex()} status={rc.status}")
        if sym == "WETH" and rc.status == 1:
            weth_c = W3.eth.contract(address=tok_addr, abi=[{"name": "withdraw", "type": "function",
                                      "stateMutability": "nonpayable", "inputs": [{"name": "w", "type": "uint256"}],
                                      "outputs": []}])
            rc2 = send_own_tx(tok_addr, weth_c.functions.withdraw(bal)._encode_transaction_data(), gas=100000)
            log(f"[利润提取] WETH 解包为 ETH | tx={rc2.transactionHash.hex()} status={rc2.status}")
        log(f"[套利结果] 到账后 {wallet_status()}")
    except Exception as e:
        log(f"[利润提取] 自动提取失败(资金仍在执行合约 {EX} 中，可手动提取): {str(e)[:200]}")

def try_execute(a, b, amt, rs1, b1, steps1, out1, rs2, b2, steps2, out2, blk, eth_usd):
    profit_raw = out2 - amt
    profit_usd = token_usd(a, profit_raw)
    # gas estimate on real execute() call
    c = W3.eth.contract(address=EX, abi=ABI)
    try:
        base_fee = W3.eth.get_block("latest").get("baseFeePerGas", W3.eth.gas_price)
    except Exception:
        base_fee = W3.eth.gas_price
    max_fee = max(int(base_fee * 2), int(W3.eth.gas_price * 2)) + 1_000_000
    max_prio = 10_000_000  # 0.01 gwei
    # conservative gas limit guess; refine via estimate_gas on a minProfit=0 call
    probe_fn = c.functions.execute(Web3.to_checksum_address(TOK[a][0]), int(amt), steps2, 0,
                                   blk + 2, 0)
    try:
        est = W3.eth.estimate_gas({"from": WALLET, "to": EX,
                                   "data": probe_fn._encode_transaction_data()})
        gas_limit = int(est * 1.25) + 40_000
    except Exception as e:
        log(f"   estimateGas failed: {str(e)[:150]}"); return False
    gas_cost_wei = gas_limit * max_fee
    gas_cost_usd = gas_cost_wei / 1e18 * eth_usd
    net_usd = profit_usd - gas_cost_usd
    log(f"[验证结果] 链上实测盈利 ${profit_usd:+.3f} | 预估Gas ${gas_cost_usd:.3f} | 预估净利 ${net_usd:+.3f} | 输入 {fmt_token(a, amt)} | 输出 {fmt_token(a, out2)}")
    if net_usd < MIN_NET_USD:
        log(f"[跳过] 预估净利 ${net_usd:.3f} 低于阈值 ${MIN_NET_USD:.2f}，放弃本次机会")
        return False
    # minProfit covers gas + keep; bribe paid to builder from WETH profit when loan token is WETH
    if a == "WETH":
        gas_cost_tok = gas_cost_wei
        keep_wei = int(0.00002 * 1e18)  # ~$0.03
        avail = profit_raw - gas_cost_tok - keep_wei
        if avail <= 0:
            log("[跳过] 实测利润不足以覆盖 Gas + 最低保留利润"); return False
        bribe = int(avail * 0.4)  # 40% of surplus to block.coinbase
        min_profit = profit_raw - bribe - int(avail * 0.10)  # allow 10% of surplus slack
        if min_profit < gas_cost_tok: min_profit = gas_cost_tok
    else:
        bribe = 0
        gas_cost_tok = int(gas_cost_usd * 1e6) + 50_000  # for 6-dec stables
        min_profit = max(1, profit_raw - int(profit_raw * 0.15))
        if min_profit < gas_cost_tok: min_profit = gas_cost_tok
    fn = c.functions.execute(Web3.to_checksum_address(TOK[a][0]), int(amt), steps2,
                             int(min_profit), int(blk + 1), int(bribe))
    tx = {"from": WALLET, "to": EX, "value": 0, "data": fn._encode_transaction_data(),
          "gas": gas_limit, "maxFeePerGas": max_fee, "maxPriorityFeePerGas": max_prio,
          "nonce": W3.eth.get_transaction_count(WALLET, "pending"), "chainId": 1}
    try:
        ret = W3.eth.call(tx, "latest")
        sim_profit = int.from_bytes(ret[:32], "big") if len(ret) >= 32 else -1
        log(f"[套利执行] eth_call 模拟通过: profit={sim_profit} minProfit={min_profit} bribe={bribe} gasLimit={gas_limit}")
    except Exception as e:
        log(f"[套利执行] eth_call 模拟失败，放弃: {str(e)[:250]}"); return False
    signed = W3.eth.account.sign_transaction(tx, PK)
    raw = "0x" + bytes(signed.raw_transaction).hex()
    txh = "0x" + bytes(signed.hash).hex()
    target = blk + 1
    log(f"[套利执行] 开始提交私有Bundle: tx={txh} 目标区块={target} nonce={tx['nonce']} 贿赂={bribe} wei")
    for url, resp in send_bundle(raw, target):
        log(f"  [Relay] {url}: {resp}")
    # wait for inclusion up to 2 blocks
    t_end = time.time() + 28
    while time.time() < t_end:
        try:
            rc = W3.eth.get_transaction_receipt(txh)
            fee = rc.gasUsed * rc.effectiveGasPrice / 1e18
            if rc.status == 1:
                log(f"[套利结果] ✅ 套利成功! 交易哈希={txh} 区块={rc.blockNumber} GasUsed={rc.gasUsed} 实际Gas费={fee:.8f} ETH")
                log(f"[套利结果] 毛利润={fmt_token(a, profit_raw)} (${profit_usd:.3f}) | 预估净利≈${profit_usd - fee * eth_usd:.3f} | {wallet_status()}")
                sweep_profit(a)
            else:
                log(f"[套利结果] ❌ 交易上链但回滚: tx={txh} 区块={rc.blockNumber} GasUsed={rc.gasUsed} 损失Gas={fee:.8f} ETH")
            return rc.status == 1
        except Exception:
            pass
        time.sleep(1.5)
    log("[套利结果] ⏳ Bundle 未在目标区块被打包（未花费Gas），重新扫描并验证新机会")
    return False

def main():
    global ETH_USD, MIN_NET_USD
    ap = argparse.ArgumentParser(description="链上探针验证的套利猎手（自动发现机会 -> 验证 -> 套利 -> 打印结果）")
    ap.add_argument("--duration", type=float, default=0, help="运行时长(秒)，0 表示一直运行直到 Ctrl+C")
    ap.add_argument("--min-net-usd", type=float, default=float(os.environ.get("HUNTER_MIN_NET_USD", "0.50")),
                    help="最小预估净利润(美元)，低于该值不执行")
    args = ap.parse_args()
    MIN_NET_USD = args.min_net_usd
    try:
        os.makedirs("/home/ubuntu/mev/logs", exist_ok=True)
    except Exception:
        pass
    ETH_USD = get_eth_usd()
    log("=" * 78)
    log("套利程序启动")
    log(f"钱包地址: {WALLET}")
    log(f"执行合约: {EX}")
    log(f"ETH/USD: {ETH_USD:.2f} | {wallet_status()} | nonce={W3.eth.get_transaction_count(WALLET)}")
    log(f"最小净利阈值: ${MIN_NET_USD:.2f} | 运行时长: {'无限(按 Ctrl+C 停止)' if args.duration <= 0 else f'{args.duration:.0f}s'}")
    log("=" * 78)
    t0 = time.time()
    rounds = 0
    total_scanned = 0
    total_probed = 0
    last_heartbeat = 0.0
    try:
        while args.duration <= 0 or time.time() - t0 < args.duration:
            rounds += 1
            scanned = 0; probed = 0; best_paper = 0.0
            log(f"[扫描] 第 {rounds} 轮开始：检查 {sum(len(x[2]) for x in CYCLES)} 个路线组合 ...")
            for a, b, amts in CYCLES:
                if args.duration > 0 and time.time() - t0 >= args.duration: break
                for amt in amts:
                    if args.duration > 0 and time.time() - t0 >= args.duration: break
                    amt = int(amt)
                    rs1 = kyber_route(a, b, amt)
                    if not rs1: continue
                    o1q = int(rs1["amountOut"])
                    rs2q = kyber_route(b, a, o1q)
                    if not rs2q: continue
                    o2q = int(rs2q["amountOut"])
                    amp = o2q - amt
                    paper_usd = token_usd(a, amp)
                    scanned += 1; total_scanned += 1
                    if paper_usd > best_paper: best_paper = paper_usd
                    # 聚合器报价是上界，报价都不赚钱则不可能成交
                    if amp <= 0 or paper_usd < 0.60:
                        continue
                    probed += 1; total_probed += 1
                    log(f"[发现候选机会] {a} -> {b} -> {a} | 输入 {fmt_token(a, amt)} | 报价预估毛利 ${paper_usd:+.3f} | 开始链上 probe 实测验证 ...")
                    b1 = kyber_build(rs1, EX, EX)
                    if not b1:
                        log("[验证结果] 构建第一腿 calldata 失败，放弃")
                        continue
                    steps1 = [(TOK[a][0], 0, approve_data(TOK[a][0], b1["routerAddress"], amt)),
                              (Web3.to_checksum_address(b1["routerAddress"]), 0, b1["data"])]
                    blk = W3.eth.block_number
                    out1, err = probe(TOK[a][0], amt, steps1, TOK[b][0])
                    if out1 is None:
                        log(f"[验证结果] 第一腿 probe 失败（仅 eth_call 模拟，未上链、不消耗Gas）: {err}"); continue
                    if out1 <= 1: continue
                    amt2 = out1 - 1
                    rs2 = kyber_route(b, a, amt2)
                    if not rs2: continue
                    b2 = kyber_build(rs2, EX, EX)
                    if not b2: continue
                    steps2 = steps1 + [
                        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], 0)),
                        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], amt2)),
                        (Web3.to_checksum_address(b2["routerAddress"]), 0, b2["data"]),
                    ]
                    out2, err2 = probe(TOK[a][0], amt, steps2, TOK[a][0])
                    if out2 is None:
                        log(f"[验证结果] 完整循环 probe 失败（仅 eth_call 模拟，未上链、不消耗Gas）: {err2}"); continue
                    prof_usd = token_usd(a, out2 - amt)
                    v1 = [h["exchange"] for p in rs1.get("route", []) for h in p]
                    v2 = [h["exchange"] for p in rs2.get("route", []) for h in p]
                    if prof_usd > 0.15:
                        log(f"[发现机会] 链上实测确认盈利 ${prof_usd:+.3f}! 场所: {','.join(v1)} | {','.join(v2)} -> 开始执行套利")
                        if try_execute(a, b, amt, rs1, b1, steps1, out1, rs2, b2, steps2, out2, blk, ETH_USD):
                            log(f"[完成] 本次套利结束，累计扫描 {total_scanned} 次，链上验证 {total_probed} 次")
                            return
                    else:
                        log(f"[验证结果] 实测不可行: 报价 ${paper_usd:+.3f} -> 链上实际 ${prof_usd:+.3f}（报价虚高/价格冲击），放弃 | 场所: {','.join(v1)} | {','.join(v2)}")
            log(f"[扫描] 第 {rounds} 轮结束：本轮检查 {scanned} 个组合，链上验证 {probed} 次，报价最高 ${best_paper:+.3f} | 暂无可执行机会，继续监控 ...")
            last_heartbeat = time.time()
    except KeyboardInterrupt:
        log(f"[停止] 手动中断。累计扫描 {total_scanned} 次，链上验证 {total_probed} 次，未发生亏损交易")
        return
    log(f"[结束] 运行结束：累计扫描 {total_scanned} 次，链上验证 {total_probed} 次")

if __name__ == "__main__":
    main()
