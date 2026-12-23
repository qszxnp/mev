#!/usr/bin/env python3
"""
DexScreener 长尾池子扫描器（只读，不交易）

发现「偏」池子里的跨 DEX / 跨链价差：
  1. 从 DexScreener 的 token-profiles / token-boosts 拉最新活跃的新 token（这些是新池子，竞争少）
  2. 对每个 token 拉它跨所有链、所有 DEX 的池子
  3. 筛流动性 $5k–$500k 的「偏」池子（太小没肉、太大被专业机器人盯死）
  4. 同一 token 地址在不同池子间的价格做差，打印价差 > 阈值的机会
  5. 同链跨 DEX = 可套利；跨链 = 需桥（标注，不直接套利）
"""
import os, sys, json, time, argparse, signal, urllib.request
from collections import Counter

BASE = "https://api.dexscreener.com"
GECKO = "https://api.geckoterminal.com/api/v2"
HDR = {"User-Agent": "curl/8.5.0"}
LOG_PATH = "/home/ubuntu/mev/logs/dexscreener.log"

MIN_LIQ_USD = float(os.environ.get("DS_MIN_LIQ_USD", "1000"))
MAX_LIQ_USD = float(os.environ.get("DS_MAX_LIQ_USD", "2000000"))
MIN_SPREAD = float(os.environ.get("DS_MIN_SPREAD", "0.01"))   # 1%
MIN_SPREAD_ABS = float(os.environ.get("DS_MIN_SPREAD_ABS", "0.0"))  # 可选：绝对价差(USD)


def log(*a):
    line = f"[{time.strftime('%H:%M:%S')}] " + " ".join(str(x) for x in a)
    print(line, flush=True)
    try:
        with open(LOG_PATH, "a") as f:
            f.write(line + "\n")
    except Exception:
        pass


def http_get(url, timeout=15):
    req = urllib.request.Request(url, headers=HDR)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def discover_tokens():
    """合并多个发现源，返回 {tokenAddress: (chainId, desc)} 去重后的新/活跃 token。"""
    seen = {}
    for ep in ["token-profiles/latest/v1", "token-boosts/latest/v1", "token-boosts/top/v1"]:
        try:
            j = http_get(f"{BASE}/{ep}")
            for p in j or []:
                addr = p.get("tokenAddress")
                if addr and addr not in seen:
                    seen[addr] = (p.get("chainId"), (p.get("description") or "")[:60])
        except Exception as e:
            log(f"  [发现] {ep} 拉取失败: {e}")
        time.sleep(0.3)
    return seen


def _f(v):
    try:
        return float(v)
    except (TypeError, ValueError):
        return 0.0


def liq_usd(p):
    return _f(p.get("liquidity", {}).get("usd"))


def vol24_usd(p):
    return _f(p.get("volume", {}).get("h24"))


def scan_once(round_idx):
    tokens = discover_tokens()
    log(f"[扫描] 第 {round_idx} 轮：发现 {len(tokens)} 个新/活跃 token，逐个拉池子找价差 ...")
    results = []
    checked_addrs = set()
    for addr, (chain, desc) in tokens.items():
        try:
            j = http_get(f"{BASE}/latest/dex/tokens/{addr}")
            pairs = j.get("pairs", []) or []
        except Exception:
            time.sleep(0.4)
            continue
        checked_addrs.add(addr)
        # 筛流动性在 [MIN, MAX] 之间的「偏」池子，并把 priceUsd 归一化成 float
        liquid = []
        for p in pairs:
            if not (MIN_LIQ_USD <= liq_usd(p) <= MAX_LIQ_USD):
                continue
            price = _f(p.get("priceUsd"))
            if price <= 0:
                continue
            q = dict(p)
            q["_price"] = price
            liquid.append(q)
        if len(liquid) < 2:
            time.sleep(0.4)
            continue
        # 同一 token（同地址）在不同池子的价格 min/max
        hi = max(liquid, key=lambda p: p["_price"])
        lo = min(liquid, key=lambda p: p["_price"])
        hp, lp = hi["_price"], lo["_price"]
        if lp <= 0:
            time.sleep(0.4)
            continue
        spread = (hp - lp) / lp
        spread_abs = hp - lp
        if spread < MIN_SPREAD and (MIN_SPREAD_ABS <= 0 or spread_abs < MIN_SPREAD_ABS):
            time.sleep(0.4)
            continue
        same_chain = hi.get("chainId") == lo.get("chainId")
        sym = hi.get("baseToken", {}).get("symbol", addr[:8])
        results.append({
            "sym": sym, "addr": addr, "spread": spread, "spread_abs": spread_abs,
            "hi": hi, "lo": lo, "same_chain": same_chain, "desc": desc,
            "n_pools": len(pairs), "n_liquid": len(liquid),
        })
        time.sleep(0.4)

    results.sort(key=lambda r: -r["spread"])
    return results, checked_addrs


def fmt_pool(p):
    return (f"{p.get('dexId')}/{p.get('chainId')} "
            f"${p.get('_price', _f(p.get('priceUsd'))):.8g} "
            f"liq=${liq_usd(p):,.0f} vol24h=${vol24_usd(p):,.0f}")


def gecko_pool_to_pair(p):
    """把 GeckoTerminal 的池子转成与 DexScreener 一致的字段结构，复用 fmt_pool/liq_usd/vol24_usd。"""
    a = p.get("attributes", {})
    r = p.get("relationships", {})
    base_id = r.get("base_token", {}).get("data", {}).get("id") or ""
    network = r.get("network", {}).get("data", {}).get("id") or "?"
    dex = r.get("dex", {}).get("data", {}).get("id") or "?"
    name = a.get("name") or ""
    sym = name.split(" / ")[0].strip() if " / " in name else (base_id[-8:] if base_id else "?")
    addr = base_id.split("_", 1)[1] if "_" in base_id else base_id
    return {
        "chainId": network,
        "dexId": dex,
        "baseToken": {"symbol": sym, "address": addr},
        "_price": _f(a.get("base_token_price_usd")),
        "liquidity": {"usd": _f(a.get("reserve_in_usd"))},
        "volume": {"h24": _f(a.get("volume_usd", {}).get("h24"))},
    }


def scan_geckoterminal():
    """从 GeckoTerminal trending_pools 拉全链活跃池子，按 base_token 分组找跨 DEX/跨链价差。"""
    pools = []
    for page in range(1, 11):  # 10 页 × 20 = 200 个全链热门池子
        try:
            j = http_get(f"{GECKO}/networks/trending_pools?page={page}")
            data = j.get("data", []) or []
            if not data:
                break
            pools += data
        except Exception:
            break
        time.sleep(0.6)  # GeckoTerminal 免费档 30 req/min
    by_token = {}
    for p in pools:
        pair = gecko_pool_to_pair(p)
        if not (MIN_LIQ_USD <= pair["liquidity"]["usd"] <= MAX_LIQ_USD):
            continue
        if pair["_price"] <= 0:
            continue
        by_token.setdefault(pair["baseToken"]["address"], []).append(pair)
    results = []
    for addr, plist in by_token.items():
        if len(plist) < 2:
            continue
        hi = max(plist, key=lambda x: x["_price"])
        lo = min(plist, key=lambda x: x["_price"])
        hp, lp = hi["_price"], lo["_price"]
        if lp <= 0:
            continue
        spread = (hp - lp) / lp
        spread_abs = hp - lp
        if spread < MIN_SPREAD and (MIN_SPREAD_ABS <= 0 or spread_abs < MIN_SPREAD_ABS):
            continue
        same_chain = hi["chainId"] == lo["chainId"]
        results.append({
            "sym": hi["baseToken"]["symbol"], "addr": addr, "spread": spread,
            "spread_abs": spread_abs, "hi": hi, "lo": lo, "same_chain": same_chain,
            "desc": "", "n_pools": len(plist), "n_liquid": len(plist), "source": "gecko",
        })
    results.sort(key=lambda r: -r["spread"])
    return results, len(pools)


def write_report(all_results, rounds, t_start, total_tokens):
    """运行结束时输出汇总报告（写文件 + 打印到屏幕）。"""
    results = list(all_results.values())
    results.sort(key=lambda r: -r["spread"])
    chains = Counter(r["hi"]["chainId"] for r in results)
    buckets = {"1-2%": 0, "2-5%": 0, "5-10%": 0, ">10%": 0}
    for r in results:
        sp = r["spread"]
        if sp < 0.02:
            buckets["1-2%"] += 1
        elif sp < 0.05:
            buckets["2-5%"] += 1
        elif sp < 0.10:
            buckets["5-10%"] += 1
        else:
            buckets[">10%"] += 1
    same = sum(1 for r in results if r["same_chain"])
    cross = len(results) - same

    L = []
    L.append("=" * 80)
    L.append("DexScreener 长尾池子观察报告（只读，未产生任何交易）")
    L.append(f"生成时间: {time.strftime('%Y-%m-%d %H:%M:%S')}")
    L.append(f"运行时长: {(time.time()-t_start)/60:.1f} 分钟 | 扫描轮数: {rounds} | 累计观察 token: {total_tokens} 个")
    L.append("-" * 80)
    L.append(f"【总体】发现价差机会: {len(results)} 个")
    if not results:
        L.append("  本次观察未发现价差 > 阈值的偏池子机会（可能时段冷清或阈值偏高）。")
    else:
        L.append("")
        L.append("【按链分布】（哪条链的偏池子价差最多）")
        for chain, cnt in chains.most_common():
            L.append(f"  {chain:<20} {cnt} 个")
        L.append("")
        L.append("【按价差量级】")
        for k, v in buckets.items():
            if v:
                L.append(f"  {k:<8} {v} 个")
        L.append("")
        L.append("【同链 vs 跨链】")
        L.append(f"  同链可套利  {same} 个")
        L.append(f"  跨链需桥    {cross} 个")
        L.append("")
        L.append("【Top 价差机会】（按价差从大到小）")
        for i, r in enumerate(results[:15], 1):
            tag = "同链" if r["same_chain"] else "跨链"
            warn = " ⚠️疑似失真/蜜罐" if r["spread"] > 0.30 else ""
            L.append(f"  {i:2}. {r['sym']:<14} {r['spread']*100:6.2f}% [{tag}] "
                     f"高 {fmt_pool(r['hi'])} | 低 {fmt_pool(r['lo'])}{warn}")
        L.append("")
        L.append("【提示】")
        L.append("  - 价差 > 10% 的多半是新池子失真或蜜罐币，别急着冲")
        L.append("  - 只有「同链可套利」才能用现有 EVM 工具直接执行")
        L.append("  - 跨链价差要过桥，gas+时间成本高，对小池子不划算")
    L.append("=" * 80)
    report = "\n".join(L)
    path = "/home/ubuntu/mev/logs/dexscreener_report.txt"
    try:
        with open(path, "w") as f:
            f.write(report + "\n")
        log(f"[报告] 已写入 {path}")
    except Exception as e:
        log(f"[报告] 写文件失败: {e}")
    print(report, flush=True)


def main():
    ap = argparse.ArgumentParser(description="DexScreener 长尾池子价差扫描器（只读）")
    ap.add_argument("--once", action="store_true", help="只扫一轮就退出")
    ap.add_argument("--interval", type=int, default=300, help="轮询间隔(秒)，默认 300")
    ap.add_argument("--duration", type=int, default=0, help="运行多少秒后自动停止并出报告，0=一直跑")
    args = ap.parse_args()
    try:
        os.makedirs("/home/ubuntu/mev/logs", exist_ok=True)
    except Exception:
        pass
    log("=" * 78)
    log("DexScreener 长尾池子扫描器启动（只读，不交易）")
    log(f"流动性窗口: ${MIN_LIQ_USD:,.0f} ~ ${MAX_LIQ_USD:,.0f} | 价差阈值: {MIN_SPREAD*100:.1f}%")
    log(f"轮询间隔: {'单次' if args.once else f'{args.interval}s'} | 日志: {LOG_PATH}")
    log("=" * 78)

    # SIGTERM/SIGINT 都触发报告（配合 run_both.sh 的 kill）
    def _stop(signum, frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)

    all_results = {}   # addr -> 最大价差记录（去重）
    seen_tokens = set()
    round_idx = 0
    t_start = time.time()
    try:
        while True:
            round_idx += 1
            t0 = time.time()
            try:
                results_ds, checked_addrs = scan_once(round_idx)
            except Exception as e:
                log(f"[扫描] DexScreener 来源异常: {e}")
                results_ds, checked_addrs = [], set()
            try:
                results_gt, gt_pools = scan_geckoterminal()
            except Exception as e:
                log(f"[扫描] GeckoTerminal 来源异常: {e}")
                results_gt, gt_pools = [], 0
            # 合并去重（同一 token 保留最大价差）
            merged = {}
            for r in results_ds + results_gt:
                a = r["addr"]
                if a not in merged or r["spread"] > merged[a]["spread"]:
                    merged[a] = r
            results = sorted(merged.values(), key=lambda r: -r["spread"])
            seen_tokens |= checked_addrs
            for r in results:
                addr = r["addr"]
                if addr not in all_results or r["spread"] > all_results[addr]["spread"]:
                    all_results[addr] = r
            if not results:
                log(f"[扫描] 第 {round_idx} 轮结束：DexScreener {len(checked_addrs)} token + GeckoTerminal {gt_pools} 池子，未发现价差 > {MIN_SPREAD*100:.1f}% 的机会（耗时 {time.time()-t0:.1f}s）")
            else:
                log(f"[扫描] 第 {round_idx} 轮结束：DexScreener {len(checked_addrs)} token + GeckoTerminal {gt_pools} 池子，发现 {len(results)} 个价差机会：")
                for r in results:
                    tag = "同链可套利" if r["same_chain"] else "跨链需桥"
                    warn = ""
                    if r["spread"] > 0.30:
                        warn = " ⚠️价差异常大，疑似新池子失真/蜜罐，谨慎"
                    log(f"  [{tag}] {r['sym']:<14} 价差 {r['spread']*100:6.2f}% (${r['spread_abs']:.6g}) | "
                        f"高: {fmt_pool(r['hi'])} | 低: {fmt_pool(r['lo'])} | 池子 {r['n_pools']}个(流动达标{r['n_liquid']}){warn}")
                    if r["desc"]:
                        log(f"          描述: {r['desc']}")
            if args.once:
                break
            if args.duration > 0 and time.time() - t_start >= args.duration:
                log(f"[扫描] 达到设定时长 {args.duration}s，停止并生成报告 ...")
                break
            time.sleep(max(10, args.interval))
    except KeyboardInterrupt:
        log("[扫描] 收到停止信号，生成报告 ...")
    finally:
        write_report(all_results, round_idx, t_start, len(seen_tokens))


if __name__ == "__main__":
    main()
