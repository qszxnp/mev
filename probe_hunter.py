#!/usr/bin/env python3
"""
Probe-verified KyberSwap cycle arbitrage hunter (升级版)

新特性:
  - Tier1 + Tier2 两腿循环 + 显式三币三角循环
  - USD 名义金额自动换算为各代币最小单位（随实时价格刷新）
  - 链上 Multicall3 + Uniswap V3 Quoter / UniV2 / Sushi / Curve 3pool 预筛，
    每轮只把最接近有利的候选交给 KyberSwap API，降低 API 限速带来的延迟
  - probe() 零成本链上真实成交验证，只有实测净利润覆盖 Gas 才发送私有 Bundle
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
BAL_ABI = ERC20 + [{"name": "balanceOf", "type": "function", "stateMutability": "view",
          "inputs": [{"name": "a", "type": "address"}], "outputs": [{"name": "", "type": "uint256"}]}]

# symbol: (address, decimals, fallback USD price)
TOK = {
    "WETH":   ("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", 18, 1500.0),
    "USDT":   ("0xdAC17F958D2ee523a2206206994597C13D831ec7", 6, 1.0),
    "USDC":   ("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", 6, 1.0),
    "DAI":    ("0x6B175474E89094C44Da98b954EedeAC495271d0F", 18, 1.0),
    "WBTC":   ("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599", 8, 45000.0),
    "LINK":   ("0x514910771AF9Ca656af840dff83E8264EcF986CA", 18, 7.7),
    "wstETH": ("0x7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0", 18, 1877.0),
    "rETH":   ("0xae78736cd615f374d3085123a210448e74fc6393", 18, 1740.0),
    "cbBTC":  ("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf", 8, 45000.0),
    "USDe":   ("0x4c9EDD5852cd905f086C759E8383e09bff1e68B3", 18, 1.0),
    "PYUSD":  ("0x6c3ea9036406852006290770BEdFcAbA0e23A0e8", 6, 1.0),
}
TOK = {k: (Web3.to_checksum_address(v[0]), v[1], v[2]) for k, v in TOK.items()}
PRICE_USD = {k: v[2] for k, v in TOK.items()}

# 链上预筛常量
MULTICALL3 = Web3.to_checksum_address("0xcA11bde05977b3631167028862bE2a173976CA11")
V3_FACTORY = Web3.to_checksum_address("0x1F98431c8aD98523631AE4a59f267346ea31F984")
UNIV2_FACTORY = Web3.to_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
SUSHI_FACTORY = Web3.to_checksum_address("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac")
QUOTER_V2 = Web3.to_checksum_address("0x61fFE014bA17989E743c5F6cB21bF9697530B21e")
CURVE_3POOL = Web3.to_checksum_address("0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7")
AAVE_ORACLE = Web3.to_checksum_address("0x54586bE62E3c3580375aE3723C145253060Ca0C2")

MC_ABI = [{"name":"aggregate3","type":"function","stateMutability":"nonpayable","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"allowFailure","type":"bool"},{"name":"callData","type":"bytes"}]}],"outputs":[{"name":"returnData","type":"tuple[]","components":[{"name":"success","type":"bool"},{"name":"returnData","type":"bytes"}]}]}]
QUOTER_ABI = [{"name":"quoteExactInputSingle","type":"function","stateMutability":"nonpayable","inputs":[{"name":"params","type":"tuple","components":[{"name":"tokenIn","type":"address"},{"name":"tokenOut","type":"address"},{"name":"amountIn","type":"uint256"},{"name":"fee","type":"uint24"},{"name":"sqrtPriceLimitX96","type":"uint160"}]}],"outputs":[{"name":"amountOut","type":"uint256"},{"name":"sqrtPriceX96After","type":"uint160"},{"name":"initializedTicksCrossed","type":"uint32"},{"name":"gasEstimate","type":"uint256"}]}]
CURVE_ABI = [{"name":"get_dy","type":"function","stateMutability":"view","inputs":[{"name":"i","type":"int128"},{"name":"j","type":"int128"},{"name":"dx","type":"uint256"}],"outputs":[{"name":"","type":"uint256"}]}]
ORACLE_ABI = [{"name":"getAssetPrice","type":"function","stateMutability":"view","inputs":[{"name":"a","type":"address"}],"outputs":[{"name":"","type":"uint256"}]}]
MC = W3.eth.contract(address=MULTICALL3, abi=MC_ABI)
QUOTER = W3.eth.contract(address=QUOTER_V2, abi=QUOTER_ABI)
CURVE3 = W3.eth.contract(address=CURVE_3POOL, abi=CURVE_ABI)
AAVE_OR = W3.eth.contract(address=AAVE_ORACLE, abi=ORACLE_ABI)
CURVE_IDX = {"DAI": 0, "USDC": 1, "USDT": 2}

PROBE_SEL = "0x" + keccak(text="ProbeResult(uint256)")[:4].hex()
RELAYS = [
    "https://relay.flashbots.net",
    "https://rpc.titanbuilder.xyz",
    "https://rpc.buildernet.org",
    "https://rsync-builder.xyz",
    "https://builder0x69.io",
    "https://rpc.f1b.io",
]

# ============================ 策略组合配置（USD 名义金额） ============================
# 两腿循环: (tier, tokenA, tokenB, [USD sizes])，执行 A -> B -> A
PAIR_CYCLES = [
    # Tier 1: 核心高流动性
    ("Tier1", "WETH", "USDT", [5000, 10000, 20000, 50000]),
    ("Tier1", "WETH", "USDC", [5000, 10000, 20000, 50000]),
    ("Tier1", "WETH", "DAI",  [10000, 30000]),
    ("Tier1", "WETH", "WBTC", [10000, 30000]),
    ("Tier1", "USDC", "USDT", [30000, 100000]),
    ("Tier1", "USDT", "USDC", [30000, 100000]),
    # Tier 2: 相关资产 / 稳定币互兑
    ("Tier2", "WETH", "wstETH", [5000, 15000]),
    ("Tier2", "WETH", "rETH",   [5000, 15000]),
    ("Tier2", "WBTC", "cbBTC",  [10000, 50000]),
    ("Tier2", "USDC", "USDe",   [10000, 50000]),
    ("Tier2", "USDC", "PYUSD",  [10000, 50000]),
    ("Tier2", "USDC", "DAI",    [30000, 100000]),
    ("Tier2", "USDT", "DAI",    [30000, 100000]),
]
# 三角循环: (tokenA, tokenB, tokenC, [USD sizes])，执行 A -> B -> C -> A
TRIANGLES = [
    ("WETH", "USDC", "USDT", [10000, 30000]),
    ("WETH", "USDT", "USDC", [10000, 30000]),
    ("WETH", "WBTC", "USDC", [10000, 30000]),
    ("WETH", "DAI",  "USDC", [10000, 30000]),
    ("USDC", "USDT", "DAI",  [30000, 100000]),
]

_last_api = 0.0
MIN_NET_USD = float(os.environ.get("HUNTER_MIN_NET_USD", "0.50"))
PAPER_MIN_USD = float(os.environ.get("HUNTER_PAPER_MIN_USD", "0.60"))
# 给 builder 的 priority fee（gwei）：builder 直接拿 tip，验证者拿 coinbase 贿赂，两头都得照顾。
PRIORITY_FEE_GWEI = float(os.environ.get("HUNTER_PRIORITY_FEE_GWEI", "1.0"))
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
        usdt = W3.eth.contract(address=usdt_addr, abi=BAL_ABI).functions.balanceOf(WALLET).call() / 1e6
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
        except Exception:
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
            labels = {0: "授权买入代币", 1: "第1腿兑换", 2: "重置授权", 3: "授权数量",
                      4: "第2腿兑换", 5: "重置授权", 6: "授权数量", 7: "第3腿兑换"}
            label = labels.get(idx, f"第{idx}步")
            if "Call failed" in reason_txt:
                reason_txt += "（聚合器/RFQ 报价已失效或链上池子状态已变化）"
            if "TRANSFER_FROM_FAILED" in reason_txt:
                reason_txt += "（前一腿实际到账少于报价预估，扣款失败）"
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


def refresh_prices():
    """刷新各代币的 USD 价格：ETH 用 Chainlink，其余优先用 Aave Oracle，失败回退静态价格。"""
    global ETH_USD
    ETH_USD = get_eth_usd()
    PRICE_USD["WETH"] = ETH_USD
    for sym in ("USDT", "USDC", "DAI"):
        PRICE_USD[sym] = 1.0
    # Aave Oracle 覆盖 WBTC/wstETH/rETH/LINK/USDe/PYUSD 等
    for sym, (addr, dec, fallback) in TOK.items():
        if sym == "WETH":
            continue
        try:
            raw = AAVE_OR.functions.getAssetPrice(addr).call()
            p = raw / 1e8
            if 0 < p < 1e7:
                PRICE_USD[sym] = p
        except Exception:
            PRICE_USD[sym] = fallback if sym not in ("wstETH", "rETH") else (
                (1.251 if sym == "wstETH" else 1.16) * ETH_USD
            )
    if not PRICE_USD.get("cbBTC"):
        PRICE_USD["cbBTC"] = PRICE_USD.get("WBTC", 45000.0)


def token_usd(sym, amount):
    return amount / 10**TOK[sym][1] * PRICE_USD.get(sym, 0.0)


def usd_to_raw(sym, usd):
    price = PRICE_USD.get(sym, 0.0)
    if price <= 0: return 0
    return max(1, int(round(usd / price * 10**TOK[sym][1])))


# ======================== 链上 Multicall3 预筛 ========================
def _pad(addr):
    return bytes.fromhex("0" * 24 + addr[2:].lower())


def _get_pool_data(a, b, fee):
    return bytes.fromhex("1698ee82") + _pad(a) + _pad(b) + fee.to_bytes(32, "big")


def _get_pair_data(a, b):
    return bytes.fromhex("e6a43905") + _pad(a) + _pad(b)


class PoolDB:
    """本地文件型内存数据库：启动时把 data/pool_db.json 读入内存，O(1) 查询，脏标记定期写回。

    保存三类先验信息：
      1. tokens  - 代币元数据（symbol / decimals），永久缓存，省去启动时的 symbol()/decimals() 查询
      2. pools   - 池子元数据（kind / token0 / token1 / fee / 最近 reserves / TVL 估算），
                   用于预筛时直接知道哪些池子流动性够、方向如何
      3. pair_stats - 每个交易对的「历史价差统计」（采样数 / 历史最大价差 / 平均价差 / 最近价差），
                   这是最重要的先验：程序会记住哪些 pair 历史上最「松」，在探索轮换时优先盯它们
    """
    PATH = "/home/ubuntu/mev/data/pool_db.json"

    def __init__(self):
        self.tokens = {}
        self.pools = {}
        self.pair_stats = {}
        self._dirty = False
        self.load()

    def load(self):
        try:
            j = json.load(open(self.PATH))
            self.tokens = j.get("tokens", {})
            self.pools = j.get("pools", {})
            self.pair_stats = j.get("pair_stats", {})
            log(f"[PoolDB] 已加载先验缓存: {len(self.tokens)} 代币 / {len(self.pools)} 池子 / {len(self.pair_stats)} 交易对统计")
        except Exception:
            log("[PoolDB] 首次运行，无历史先验缓存（将从头积累）")

    def save(self):
        try:
            os.makedirs(os.path.dirname(self.PATH), exist_ok=True)
            json.dump({"tokens": self.tokens, "pools": self.pools, "pair_stats": self.pair_stats},
                      open(self.PATH, "w"), indent=1)
            self._dirty = False
        except Exception as e:
            log(f"[PoolDB] 写回失败: {e}")

    def mark_dirty(self):
        self._dirty = True

    def flush_if_dirty(self):
        if self._dirty:
            self.save()

    # ---- token ----
    def put_token(self, addr, symbol, decimals):
        self.tokens[addr.lower()] = {"symbol": symbol, "decimals": decimals}
        self.mark_dirty()

    def get_token(self, addr):
        return self.tokens.get(addr.lower())

    # ---- pool ----
    def put_pool(self, addr, kind, token0, token1, fee=None, factory=None,
                 reserve0=None, reserve1=None, tvl_usd=None, block=None):
        key = addr.lower()
        ent = self.pools.get(key) or {}
        ent["kind"] = kind
        ent["token0"] = token0.lower()
        ent["token1"] = token1.lower()
        if fee is not None:
            ent["fee"] = fee
        if factory is not None:
            ent["factory"] = factory
        if reserve0 is not None:
            ent["reserve0"] = str(reserve0)
        if reserve1 is not None:
            ent["reserve1"] = str(reserve1)
        if tvl_usd is not None:
            ent["tvl_usd"] = tvl_usd
        if block is not None:
            ent["block"] = block
        self.pools[key] = ent
        self.mark_dirty()

    def get_pool(self, addr):
        return self.pools.get(addr.lower())

    # ---- pair 历史价差统计（核心先验）----
    def record_pair_spread(self, a, b, bps):
        """记录一条边 (a->b) 的链上实时报价价差 bps（正=有利，负=亏损）。"""
        key = "|".join(sorted([a, b]))
        s = self.pair_stats.get(key)
        if s is None:
            s = {"n": 0, "best_bps": bps, "avg_bps": 0.0, "last_bps": bps}
        s["n"] += 1
        s["last_bps"] = bps
        # 历史最大价差用绝对值：越「松」的 pair 越值得盯
        if abs(bps) > abs(s["best_bps"]):
            s["best_bps"] = bps
        s["avg_bps"] = (s["avg_bps"] * (s["n"] - 1) + bps) / s["n"]
        self.pair_stats[key] = s
        self.mark_dirty()

    def pair_prior(self, a, b):
        """返回 pair 的历史先验；best_bps 绝对值越大 = 历史上价差越松 = 越值得优先监控。"""
        return self.pair_stats.get("|".join(sorted([a, b])))


class OnchainPrefilter:
    """使用 Multicall3 + V3 Quoter / UniV2 / Sushi / Curve3 对预设循环做链上精确预筛。"""
    CACHE_PATH = "/home/ubuntu/mev/data/probe_pool_cache.json"

    def __init__(self, symbols):
        self.symbols = sorted(symbols)
        self.v3 = {}
        self.v2s = {"univ2": {}, "sushi": {}}
        self.db = PoolDB()
        for sym, (addr, dec, _p) in TOK.items():
            self.db.put_token(addr, sym, dec)
        self._load_or_discover()

    def _sync_pools_to_db(self):
        """若 PoolDB 池子表为空，从地址缓存同步元数据（避免旧缓存导致池子表长期为空）。"""
        if self.db.pools:
            return
        for key, addr in self.v3.items():
            parts = key.split("|")
            if len(parts) == 3 and parts[0] in TOK and parts[1] in TOK:
                self.db.put_pool(addr, "v3", TOK[parts[0]][0], TOK[parts[1]][0], fee=int(parts[2]))
        for kind in ("univ2", "sushi"):
            for key, ent in self.v2s[kind].items():
                parts = key.split("|")
                if len(parts) == 2 and parts[0] in TOK and parts[1] in TOK:
                    self.db.put_pool(ent["addr"], kind, TOK[parts[0]][0], TOK[parts[1]][0], factory=kind)
        self.db.flush_if_dirty()

    def _mcalls(self, calls, chunk=120):
        out = []
        if not calls:
            return out
        for i in range(0, len(calls), chunk):
            sub = calls[i:i + chunk]
            for attempt in range(2):
                try:
                    r = MC.functions.aggregate3([(t, True, d) for t, d in sub]).call()
                    out += [(bool(x[0]), bytes(x[1])) for x in r]
                    break
                except Exception:
                    if attempt == 1:
                        out += [(False, b"")] * len(sub)
                    else:
                        time.sleep(0.8)
        return out

    def _load_or_discover(self):
        try:
            j = json.load(open(self.CACHE_PATH))
            if j.get("tokens") == self.symbols:
                self.v3 = j["v3"]
                self.v2s = j["v2s"]
                self._sync_pools_to_db()
                return
        except Exception:
            pass
        log("[预筛] 首次构建池子地址缓存（V3/UniV2/Sushi）...")
        t0 = time.time()
        calls, meta = [], []
        for i in range(len(self.symbols)):
            for j in range(i + 1, len(self.symbols)):
                a, b = self.symbols[i], self.symbols[j]
                A, B = TOK[a][0], TOK[b][0]
                for fee in (100, 500, 3000, 10000):
                    calls.append((V3_FACTORY, _get_pool_data(A, B, fee)))
                    meta.append(("v3", a, b, fee))
                calls.append((UNIV2_FACTORY, _get_pair_data(A, B)))
                meta.append(("univ2", a, b, 0))
                calls.append((SUSHI_FACTORY, _get_pair_data(A, B)))
                meta.append(("sushi", a, b, 0))
        res = self._mcalls(calls, 150)
        v2_addrs = []
        for m, (ok, data) in zip(meta, res):
            if not ok or len(data) < 32:
                continue
            p = "0x" + data[-20:].hex()
            if int(p, 16) == 0:
                continue
            kind, a, b, fee = m
            if kind == "v3":
                self.v3[f"{a}|{b}|{fee}"] = Web3.to_checksum_address(p)
                self.db.put_pool(p, "v3", TOK[a][0], TOK[b][0], fee=fee)
            else:
                key = f"{a}|{b}"
                self.v2s[kind][key] = {"addr": p}
                v2_addrs.append((kind, key, p))
                self.db.put_pool(p, kind, TOK[a][0], TOK[b][0], factory=kind)
        # token0 for V2/Sushi orientation
        if v2_addrs:
            calls2 = [(Web3.to_checksum_address(p), bytes.fromhex("0dfe1681")) for _, _, p in v2_addrs]
            res2 = self._mcalls(calls2, 150)
            for (kind, key, p), (ok, data) in zip(v2_addrs, res2):
                if ok and len(data) >= 32:
                    self.v2s[kind][key]["token0"] = ("0x" + data[-20:].hex()).lower()
        try:
            json.dump({"tokens": self.symbols, "v3": self.v3, "v2s": self.v2s},
                      open(self.CACHE_PATH, "w"), indent=1)
        except Exception:
            pass
        log(f"[预筛] 池子缓存完成: V3={len(self.v3)} UniV2={len(self.v2s['univ2'])} Sushi={len(self.v2s['sushi'])} 用时 {time.time()-t0:.2f}s")

    def score_groups(self, pair_groups, tri_groups, notional_usd=10000.0):
        """返回 {group_key: score}，score 为链上精确报价的 USD 循环倍率（>1 表示扣费后仍盈利）。"""
        needed = set()
        for g in pair_groups:
            a, b = g["a"], g["b"]
            needed.add((a, b)); needed.add((b, a))
        for g in tri_groups:
            a, b, c = g["a"], g["b"], g["c"]
            needed.add((a, b)); needed.add((b, c)); needed.add((c, a))

        calls, meta = [], []
        reserves_addrs = {}
        # V3 exact quotes
        for (a, b) in needed:
            amt = usd_to_raw(a, notional_usd)
            key = f"{min(a,b)}|{max(a,b)}"
            for fee in (100, 500, 3000, 10000):
                pool = self.v3.get(f"{key}|{fee}")
                if not pool:
                    continue
                data = QUOTER.functions.quoteExactInputSingle(
                    (TOK[a][0], TOK[b][0], int(amt), fee, 0))._encode_transaction_data()
                calls.append((QUOTER_V2, data))
                meta.append(("v3", a, b, fee, amt))
        # V2/Sushi reserves
        for kind in ("univ2", "sushi"):
            for (a, b) in needed:
                key = f"{min(a,b)}|{max(a,b)}"
                ent = self.v2s[kind].get(key)
                if not ent:
                    continue
                addr = ent["addr"]
                if addr not in reserves_addrs:
                    idx = len(calls)
                    calls.append((Web3.to_checksum_address(addr), bytes.fromhex("0902f1ac")))
                    meta.append(("res", addr))
                    reserves_addrs[addr] = idx
        # Curve 3pool
        for (a, b) in needed:
            if a in CURVE_IDX and b in CURVE_IDX:
                amt = usd_to_raw(a, notional_usd)
                data = CURVE3.functions.get_dy(CURVE_IDX[a], CURVE_IDX[b], int(amt))._encode_transaction_data()
                calls.append((CURVE_3POOL, data))
                meta.append(("curve", a, b, amt))

        res = self._mcalls(calls, 120)
        best_rate = {}
        reserves = {}

        def consider(a, b, out, amt, venue):
            if out <= 0 or amt <= 0:
                return
            in_usd = amt / 10**TOK[a][1] * PRICE_USD[a]
            out_usd = out / 10**TOK[b][1] * PRICE_USD[b]
            if in_usd <= 0:
                return
            r = out_usd / in_usd
            cur = best_rate.get((a, b))
            if cur is None or r > cur[0]:
                best_rate[(a, b)] = (r, venue)

        for m, (ok, data) in zip(meta, res):
            if not ok or len(data) < 32:
                continue
            if m[0] == "v3":
                _, a, b, fee, amt = m
                out = int.from_bytes(data[:32], "big")
                consider(a, b, out, amt, f"v3-{fee}")
            elif m[0] == "res":
                addr = m[1]
                if len(data) >= 64:
                    reserves[addr] = (int.from_bytes(data[:32], "big"), int.from_bytes(data[32:64], "big"))
            elif m[0] == "curve":
                _, a, b, amt = m
                out = int.from_bytes(data[:32], "big")
                consider(a, b, out, amt, "curve3")

        # compute V2/Sushi rates
        for kind in ("univ2", "sushi"):
            for (a, b) in needed:
                key = f"{min(a,b)}|{max(a,b)}"
                ent = self.v2s[kind].get(key)
                if not ent: continue
                addr = ent["addr"]
                if addr not in reserves: continue
                r0, r1 = reserves[addr]
                amt = usd_to_raw(a, notional_usd)
                if ent.get("token0") == TOK[a][0].lower():
                    rIn, rOut = r0, r1
                else:
                    rIn, rOut = r1, r0
                if rIn <= 0 or rOut <= 0: continue
                out = rOut * amt * 9970 // (rIn * 10000 + amt * 9970)
                consider(a, b, out, amt, kind)

        scores = {}
        for g in pair_groups:
            a, b = g["a"], g["b"]
            r1 = best_rate.get((a, b)); r2 = best_rate.get((b, a))
            key = ("pair", a, b)
            scores[key] = (r1[0] * r2[0]) if (r1 and r2) else None
        for g in tri_groups:
            a, b, c = g["a"], g["b"], g["c"]
            r1 = best_rate.get((a, b)); r2 = best_rate.get((b, c)); r3 = best_rate.get((c, a))
            scores[("tri", a, b, c)] = (r1[0] * r2[0] * r3[0]) if (r1 and r2 and r3) else None
        # 积累历史价差先验（每条边单边 rate 偏离 1 的 bps）
        for (a, b), (rate, _venue) in best_rate.items():
            self.db.record_pair_spread(a, b, (rate - 1.0) * 10000.0)
        return scores, best_rate


def build_groups():
    pairs = []
    for tier, a, b, sizes in PAIR_CYCLES:
        pairs.append({"kind": "pair", "tier": tier, "a": a, "b": b, "c": None, "sizes": sizes})
    tris = []
    for a, b, c, sizes in TRIANGLES:
        tris.append({"kind": "tri", "tier": "Tri", "a": a, "b": b, "c": c, "sizes": sizes})
    return pairs, tris


def select_combos(pair_groups, tri_groups, scores, round_idx, max_calls, db=None):
    """按链上预筛分数排序，选出本轮 Kyber 查询组合（含轮换探索，探索时用历史先验）。"""
    def score_of(g):
        key = ("pair", g["a"], g["b"]) if g["kind"] == "pair" else ("tri", g["a"], g["b"], g["c"])
        s = scores.get(key)
        return s if s is not None else -1.0

    def prior_of(g):
        """组合的历史价差先验：取两条边（或三条边）best_bps 绝对值的最大值。"""
        if db is None:
            return 0.0
        syms = (g["a"], g["b"]) if g["kind"] == "pair" else (g["a"], g["b"], g["c"])
        best = 0.0
        for i in range(len(syms)):
            p = db.pair_prior(syms[i], syms[(i + 1) % len(syms)])
            if p:
                best = max(best, abs(p.get("best_bps", 0.0)))
        return best

    pair_ranked = sorted(pair_groups, key=score_of, reverse=True)
    tri_ranked = sorted(tri_groups, key=score_of, reverse=True)
    # 头部之外「探索区」的排序：历史价差大的优先（先验信息复用）
    pair_explore = sorted(pair_ranked[4:], key=prior_of, reverse=True) if len(pair_ranked) > 4 else []
    tri_explore = sorted(tri_ranked[2:], key=prior_of, reverse=True) if len(tri_ranked) > 2 else []
    selected = []
    used_calls = 0

    def add_group(g, size_limit):
        nonlocal used_calls
        cost = 2 if g["kind"] == "pair" else 3
        sizes = g["sizes"]
        if len(sizes) <= size_limit:
            chosen = sizes
        else:
            start = round_idx % len(sizes)
            chosen = [sizes[(start + k) % len(sizes)] for k in range(size_limit)]
        for usd in chosen:
            if used_calls + cost > max_calls:
                return False
            selected.append((g, usd))
            used_calls += cost
        return True

    if tri_ranked:
        add_group(tri_ranked[0], 1)
    for g in pair_ranked[:4]:
        add_group(g, 2)
    if len(tri_ranked) > 1:
        add_group(tri_ranked[1 + (round_idx % (len(tri_ranked) - 1))], 1)
    if pair_explore:
        start = (round_idx * 2) % len(pair_explore)
        added = 0
        for k in range(len(pair_explore)):
            if used_calls >= max_calls:
                break
            add_group(pair_explore[(start + k) % len(pair_explore)], 2)
            added += 1
            if added >= 3:
                break
    if tri_explore:
        start = round_idx % len(tri_explore)
        for k in range(min(1, len(tri_explore))):
            if used_calls < max_calls:
                add_group(tri_explore[(start + k) % len(tri_explore)], 1)

    top_info = []
    for g in pair_ranked[:2]:
        s = score_of(g)
        top_info.append(f"{g['a']}/{g['b']}={s:.5f}" if s > 0 else f"{g['a']}/{g['b']}=N/A")
    for g in tri_ranked[:1]:
        s = score_of(g)
        top_info.append(f"{g['a']}-{g['b']}-{g['c']}={s:.5f}" if s > 0 else f"{g['a']}-{g['b']}-{g['c']}=N/A")
    return selected, used_calls, " | ".join(top_info)


# ============================ 发送 / 结算工具 ============================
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


def try_execute(a, amt, steps, out_final, blk, eth_usd):
    profit_raw = out_final - amt
    profit_usd = token_usd(a, profit_raw)
    c = W3.eth.contract(address=EX, abi=ABI)
    try:
        base_fee = W3.eth.get_block("latest").get("baseFeePerGas", W3.eth.gas_price)
    except Exception:
        base_fee = W3.eth.gas_price
    max_prio = int(PRIORITY_FEE_GWEI * 1e9)
    max_fee = max(int(base_fee + max_prio) + 1_000_000,
                  int(W3.eth.gas_price * 2) + 1_000_000)
    probe_fn = c.functions.execute(Web3.to_checksum_address(TOK[a][0]), int(amt), steps, 0,
                                   blk + 2, 0)
    try:
        est = W3.eth.estimate_gas({"from": WALLET, "to": EX,
                                   "data": probe_fn._encode_transaction_data()})
        gas_limit = int(est * 1.25) + 40_000
    except Exception as e:
        log(f"   estimateGas failed: {str(e)[:150]}"); return False
    # 实际 gas 成本 = base fee + priority fee（tip 给 builder 的部分也算进成本）
    gas_cost_wei = gas_limit * (base_fee + max_prio)
    gas_cost_usd = gas_cost_wei / 1e18 * eth_usd
    net_usd = profit_usd - gas_cost_usd
    log(f"[验证结果] 链上实测盈利 ${profit_usd:+.3f} | 预估Gas ${gas_cost_usd:.3f} | 预估净利 ${net_usd:+.3f} | 输入 {fmt_token(a, amt)} | 输出 {fmt_token(a, out_final)}")
    if net_usd < MIN_NET_USD:
        log(f"[跳过] 预估净利 ${net_usd:.3f} 低于阈值 ${MIN_NET_USD:.2f}，放弃本次机会")
        return False
    if a == "WETH":
        gas_cost_tok = gas_cost_wei
        keep_wei = int(0.00002 * 1e18)
        avail = profit_raw - gas_cost_tok - keep_wei
        if avail <= 0:
            log("[跳过] 实测利润不足以覆盖 Gas + 最低保留利润"); return False
        bribe = int(avail * 0.4)
        min_profit = profit_raw - bribe - int(avail * 0.10)
        if min_profit < gas_cost_tok: min_profit = gas_cost_tok
    else:
        bribe = 0
        threshold_usd = gas_cost_usd + max(MIN_NET_USD, 0.05)
        min_profit = usd_to_raw(a, threshold_usd) + 1
        if min_profit > profit_raw:
            min_profit = max(1, profit_raw - int(profit_raw * 0.15))
    fn = c.functions.execute(Web3.to_checksum_address(TOK[a][0]), int(amt), steps,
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


# ============================ 组合评估 ============================
def process_pair(a, b, usd, amt, stats):
    rs1 = kyber_route(a, b, amt)
    if not rs1: return False
    o1q = int(rs1["amountOut"])
    rs2q = kyber_route(b, a, o1q)
    if not rs2q: return False
    o2q = int(rs2q["amountOut"])
    paper_usd = token_usd(a, o2q - amt)
    stats["scanned"] += 1; stats["total_scanned"] += 1
    if paper_usd > stats["best_paper"]: stats["best_paper"] = paper_usd
    if o2q <= amt or paper_usd < PAPER_MIN_USD:
        return False
    stats["probed"] += 1; stats["total_probed"] += 1
    log(f"[发现候选机会] {a} -> {b} -> {a} | 输入 {fmt_token(a, amt)} (${usd:,.0f}) | 报价预估毛利 ${paper_usd:+.3f} | 开始链上 probe 实测验证 ...")
    b1 = kyber_build(rs1, EX, EX)
    if not b1:
        log("[验证结果] 构建第一腿 calldata 失败，放弃")
        return False
    steps1 = [(TOK[a][0], 0, approve_data(TOK[a][0], b1["routerAddress"], amt)),
              (Web3.to_checksum_address(b1["routerAddress"]), 0, b1["data"])]
    blk = W3.eth.block_number
    out1, err = probe(TOK[a][0], amt, steps1, TOK[b][0])
    if out1 is None:
        log(f"[验证结果] 第一腿 probe 失败（仅 eth_call 模拟，未上链、不消耗Gas）: {err}")
        return False
    if out1 <= 1: return False
    amt2 = out1 - 1
    rs2 = kyber_route(b, a, amt2)
    if not rs2: return False
    b2 = kyber_build(rs2, EX, EX)
    if not b2: return False
    steps2 = steps1 + [
        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], 0)),
        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], amt2)),
        (Web3.to_checksum_address(b2["routerAddress"]), 0, b2["data"]),
    ]
    out2, err2 = probe(TOK[a][0], amt, steps2, TOK[a][0])
    if out2 is None:
        log(f"[验证结果] 完整循环 probe 失败（仅 eth_call 模拟，未上链、不消耗Gas）: {err2}")
        return False
    prof_usd = token_usd(a, out2 - amt)
    v1 = [h["exchange"] for p in rs1.get("route", []) for h in p]
    v2 = [h["exchange"] for p in rs2.get("route", []) for h in p]
    if prof_usd > 0.15:
        log(f"[发现机会] 链上实测确认盈利 ${prof_usd:+.3f}! 场所: {','.join(v1)} | {','.join(v2)} -> 开始执行套利")
        return try_execute(a, amt, steps2, out2, blk, ETH_USD)
    log(f"[验证结果] 实测不可行: 报价 ${paper_usd:+.3f} -> 链上实际 ${prof_usd:+.3f}（报价虚高/价格冲击），放弃 | 场所: {','.join(v1)} | {','.join(v2)}")
    return False


def process_triangle(a, b, c, usd, amt, stats):
    rs1 = kyber_route(a, b, amt)
    if not rs1: return False
    o1q = int(rs1["amountOut"])
    rs2q = kyber_route(b, c, o1q)
    if not rs2q: return False
    o2q = int(rs2q["amountOut"])
    rs3q = kyber_route(c, a, o2q)
    if not rs3q: return False
    o3q = int(rs3q["amountOut"])
    paper_usd = token_usd(a, o3q - amt)
    stats["scanned"] += 1; stats["total_scanned"] += 1
    if paper_usd > stats["best_paper"]: stats["best_paper"] = paper_usd
    if o3q <= amt or paper_usd < PAPER_MIN_USD:
        return False
    stats["probed"] += 1; stats["total_probed"] += 1
    log(f"[发现候选机会] 三角 {a} -> {b} -> {c} -> {a} | 输入 {fmt_token(a, amt)} (${usd:,.0f}) | 报价预估毛利 ${paper_usd:+.3f} | 开始链上 probe 实测验证 ...")
    b1 = kyber_build(rs1, EX, EX)
    if not b1:
        log("[验证结果] 构建第一腿 calldata 失败，放弃"); return False
    steps1 = [(TOK[a][0], 0, approve_data(TOK[a][0], b1["routerAddress"], amt)),
              (Web3.to_checksum_address(b1["routerAddress"]), 0, b1["data"])]
    blk = W3.eth.block_number
    out1, err = probe(TOK[a][0], amt, steps1, TOK[b][0])
    if out1 is None:
        log(f"[验证结果] 第1腿 probe 失败（仅 eth_call，不消耗Gas）: {err}"); return False
    if out1 <= 1: return False
    amt2 = out1 - 1
    rs2 = kyber_route(b, c, amt2)
    if not rs2: return False
    b2 = kyber_build(rs2, EX, EX)
    if not b2: return False
    steps2 = steps1 + [
        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], 0)),
        (TOK[b][0], 0, approve_data(TOK[b][0], b2["routerAddress"], amt2)),
        (Web3.to_checksum_address(b2["routerAddress"]), 0, b2["data"]),
    ]
    out2, err2 = probe(TOK[a][0], amt, steps2, TOK[c][0])
    if out2 is None:
        log(f"[验证结果] 前2腿 probe 失败（仅 eth_call，不消耗Gas）: {err2}"); return False
    if out2 <= 1: return False
    amt3 = out2 - 1
    rs3 = kyber_route(c, a, amt3)
    if not rs3: return False
    b3 = kyber_build(rs3, EX, EX)
    if not b3: return False
    steps3 = steps2 + [
        (TOK[c][0], 0, approve_data(TOK[c][0], b3["routerAddress"], 0)),
        (TOK[c][0], 0, approve_data(TOK[c][0], b3["routerAddress"], amt3)),
        (Web3.to_checksum_address(b3["routerAddress"]), 0, b3["data"]),
    ]
    out3, err3 = probe(TOK[a][0], amt, steps3, TOK[a][0])
    if out3 is None:
        log(f"[验证结果] 完整三角 probe 失败（仅 eth_call，不消耗Gas）: {err3}"); return False
    prof_usd = token_usd(a, out3 - amt)
    v1 = [h["exchange"] for p in rs1.get("route", []) for h in p]
    v2 = [h["exchange"] for p in rs2.get("route", []) for h in p]
    v3 = [h["exchange"] for p in rs3.get("route", []) for h in p]
    if prof_usd > 0.15:
        log(f"[发现机会] 三角链上实测确认盈利 ${prof_usd:+.3f}! 场所: {','.join(v1)} | {','.join(v2)} | {','.join(v3)} -> 开始执行套利")
        return try_execute(a, amt, steps3, out3, blk, ETH_USD)
    log(f"[验证结果] 三角实测不可行: 报价 ${paper_usd:+.3f} -> 链上实际 ${prof_usd:+.3f}，放弃 | 场所: {','.join(v1)} | {','.join(v2)} | {','.join(v3)}")
    return False


def main():
    global ETH_USD, MIN_NET_USD, PAPER_MIN_USD
    ap = argparse.ArgumentParser(description="链上预筛 + probe 验证的套利猎手（Tier1+Tier2+三角循环）")
    ap.add_argument("--duration", type=float, default=0, help="运行时长(秒)，0 表示一直运行直到 Ctrl+C")
    ap.add_argument("--min-net-usd", type=float, default=float(os.environ.get("HUNTER_MIN_NET_USD", "0.50")),
                    help="最小预估净利润(美元)，低于该值不执行")
    ap.add_argument("--max-calls", type=int, default=28, help="每轮 Kyber 报价调用预算（控制延迟）")
    ap.add_argument("--no-prefilter", action="store_true", help="关闭链上预筛（扫描全部预设组合，较慢）")
    args = ap.parse_args()
    MIN_NET_USD = args.min_net_usd
    try:
        os.makedirs("/home/ubuntu/mev/logs", exist_ok=True)
    except Exception:
        pass
    refresh_prices()
    pair_groups, tri_groups = build_groups()
    total_pair_combos = sum(len(g["sizes"]) for g in pair_groups)
    total_tri_combos = sum(len(g["sizes"]) for g in tri_groups)
    prefilter = None
    if not args.no_prefilter:
        try:
            syms = sorted({s for g in pair_groups for s in (g["a"], g["b"])} |
                          {s for g in tri_groups for s in (g["a"], g["b"], g["c"])})
            prefilter = OnchainPrefilter(syms)
        except Exception as e:
            log(f"[预筛] 初始化失败，自动降级为全量扫描: {e}")
    log("=" * 78)
    log("套利程序启动 (Tier1 + Tier2 + 三角循环 + 链上预筛 + USD 自动金额)")
    log(f"钱包地址: {WALLET}")
    log(f"执行合约: {EX}")
    log(f"ETH/USD: {ETH_USD:.2f} | {wallet_status()} | nonce={W3.eth.get_transaction_count(WALLET)}")
    log(f"预设组合: 两腿 {len(pair_groups)} 组/{total_pair_combos} 档 + 三角 {len(tri_groups)} 组/{total_tri_combos} 档 = {total_pair_combos + total_tri_combos} 个")
    log(f"每轮 Kyber 调用预算: {args.max_calls} 次 | 链上预筛: {'开启' if prefilter else '关闭'} | 最小净利阈值: ${MIN_NET_USD:.2f}")
    log("=" * 78)
    t0 = time.time()
    rounds = 0
    stats = {"scanned": 0, "probed": 0, "best_paper": 0.0, "total_scanned": 0, "total_probed": 0}
    try:
        while args.duration <= 0 or time.time() - t0 < args.duration:
            rounds += 1
            if rounds % 20 == 1:
                refresh_prices()
            stats["scanned"] = 0; stats["probed"] = 0; stats["best_paper"] = 0.0
            if prefilter:
                t_pf = time.time()
                try:
                    scores, best_rate = prefilter.score_groups(pair_groups, tri_groups, 10000.0)
                    selected, used_calls, top_info = select_combos(
                        pair_groups, tri_groups, scores, rounds - 1, args.max_calls,
                        db=getattr(prefilter, "db", None))
                    log(f"[扫描] 第 {rounds} 轮开始：{total_pair_combos + total_tri_combos} 个预设组合 | 链上预筛 {time.time()-t_pf:.2f}s，本轮选取 {len(selected)} 个组合 ({used_calls} 次报价) | 链上最紧: {top_info}")
                except Exception as e:
                    log(f"[预筛] 本轮预筛异常，降级为前 8 个组合: {e}")
                    all_groups = [(g, usd) for g in pair_groups + tri_groups for usd in g["sizes"]]
                    selected = all_groups[:8]
            else:
                selected = [(g, usd) for g in pair_groups + tri_groups for usd in g["sizes"]]
                log(f"[扫描] 第 {rounds} 轮开始：检查全部 {len(selected)} 个组合 ...")
            for g, usd in selected:
                if args.duration > 0 and time.time() - t0 >= args.duration:
                    break
                amt = usd_to_raw(g["a"], usd)
                if amt <= 0:
                    continue
                if g["kind"] == "pair":
                    if process_pair(g["a"], g["b"], usd, amt, stats):
                        log(f"[完成] 本次套利结束，累计扫描 {stats['total_scanned']} 次，链上验证 {stats['total_probed']} 次")
                        return
                else:
                    if process_triangle(g["a"], g["b"], g["c"], usd, amt, stats):
                        log(f"[完成] 本次套利结束，累计扫描 {stats['total_scanned']} 次，链上验证 {stats['total_probed']} 次")
                        return
            log(f"[扫描] 第 {rounds} 轮结束：本轮检查 {stats['scanned']} 个组合，链上验证 {stats['probed']} 次，报价最高 ${stats['best_paper']:+.3f} | 累计扫描 {stats['total_scanned']} 次/验证 {stats['total_probed']} 次")
            if prefilter and rounds % 10 == 0:
                prefilter.db.flush_if_dirty()
    except KeyboardInterrupt:
        if prefilter:
            prefilter.db.flush_if_dirty()
        log(f"[停止] 手动中断。累计扫描 {stats['total_scanned']} 次，链上验证 {stats['total_probed']} 次，未发生亏损交易")
        return
    if prefilter:
        prefilter.db.flush_if_dirty()
    log(f"[结束] 运行结束：累计扫描 {stats['total_scanned']} 次，链上验证 {stats['total_probed']} 次")


if __name__ == "__main__":
    main()
