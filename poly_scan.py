#!/usr/bin/env python3
"""Polymarket 套利扫描（只读：不需要账号、不需要私钥、不会下单）

全部按盘口真实挂单、逐档成交、扣掉 taker 手续费计算（费率逐个市场从接口读取）：
  1. 同一市场  买 YES + 买 NO < 1       -> 合并成 1 美元，立刻兑现
  2. 多选一    每个选项都买 NO < n-1     -> 用 NegRisk 转换，立刻兑现
  3. 多选一    每个选项都买 YES < 1      -> 必有一个赢；旧版合约只能持有到结算
对冲组合（两三个有逻辑关系的市场，都要持有到结算）：
  4. 价格阶梯  低价位 YES + 高价位 NO < 1       涨过高价位就一定涨过低价位；落在中间时两边都赢
  5. 时间阶梯  较晚日期 YES + 较早日期 NO < 1   早就发生了，晚的那个也一定算发生
  6. 阶梯和区间  “高于 K1”“高于 K2”和“K1 到 K2 之间”三个市场互相锁定
  7. 触及和收盘  “期间碰到 K” YES + “某日高于 K” NO < 1   收盘高于 K，期间一定碰过 K

用法：
  python3 poly_scan.py                    扫一次
  python3 poly_scan.py --loop 5           每 5 秒扫一次，机会追加到 poly_opps.jsonl
  python3 poly_scan.py --events 1000 --min-profit 2 --max-usd 500
"""
import argparse, json, os, re, sys, time, urllib.request
from collections import defaultdict
from datetime import datetime, timedelta, timezone

GAMMA = os.getenv("GAMMA_URL", "https://gamma-api.polymarket.com")
CLOB = os.getenv("CLOB_URL", "https://clob.polymarket.com")


def http(url, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, headers={"User-Agent": "poly-scan/1.0", "Content-Type": "application/json"})
    for n in range(4):
        try:
            with urllib.request.urlopen(req, timeout=20) as r:
                return json.loads(r.read())
        except Exception as e:
            if n == 3:
                raise SystemExit(f"请求失败 {url.split('?')[0]}: {e}")
            time.sleep(1 + 2 * n)


def as_list(v):
    return json.loads(v) if isinstance(v, str) else (v or [])


def load_events(want, tags):
    """成交量最高的 want 个事件，再加上每个标签里的（对冲组合多在成交量不大的盘里）"""
    seen = {}
    for query, n in [("", want)] + [(f"&tag_slug={t}", 200) for t in tags]:
        for offset in range(0, n, 50):
            page = http(f"{GAMMA}/events?active=true&closed=false&order=volume24hr&ascending=false&limit=50&offset={offset}{query}")
            for e in page or []:
                seen.setdefault(str(e.get("id") or e.get("slug")), e)
            if len(page or []) < 50:
                break
    return list(seen.values())


def parse_market(m):
    ids = as_list(m.get("clobTokenIds"))
    names = [str(x).lower() for x in as_list(m.get("outcomes"))]
    if len(ids) != 2 or m.get("closed") or not m.get("active", True) or m.get("acceptingOrders") is False:
        return None
    # 有的市场两个结果是队名而不是 Yes/No，顺序不影响第 1 种检查
    yes = names.index("yes") if "yes" in names else 0
    fee = 0.0
    if m.get("feesEnabled"):
        s = m.get("feeSchedule") or {}
        if s.get("exponent", 1) != 1 or s.get("rate") is None:
            return None  # 不认识的收费公式，宁可跳过
        fee = float(s["rate"])
    return {"name": m.get("groupItemTitle") or m.get("question") or "?", "yes": ids[yes], "no": ids[1 - yes], "fee": fee,
            "end": m.get("endDate"), "q": m.get("question") or "", "rule": m.get("description") or "", "yesno": "yes" in names}


def load_books(tokens):
    books = {}
    for i in range(0, len(tokens), 200):
        for b in http(f"{CLOB}/books", [{"token_id": t} for t in tokens[i:i + 200]]):
            asks = sorted((float(x["price"]), float(x["size"])) for x in b.get("asks") or [])
            books[b["asset_id"]] = [x for x in asks if x[1] > 0]
    return books


def walk(legs, payout, max_usd):
    """每份组合拿到 payout。逐档往上买，直到再买一份不赚钱。legs = [(asks, fee)]"""
    if any(not a for a, _ in legs):
        return None
    pos, left = [0] * len(legs), [a[0][1] for a, _ in legs]
    size = cost = fees = 0.0
    top = sum(a[0][0] + f * a[0][0] * (1 - a[0][0]) for a, f in legs)
    while True:
        px = [a[p][0] for (a, _), p in zip(legs, pos)]
        c, f = sum(px), sum(fee * x * (1 - x) for x, (_, fee) in zip(px, legs))
        if c + f >= payout:
            break
        n = min(left)
        room = (max_usd - cost - fees) / (c + f)
        done = n >= room
        n = min(n, room)
        size, cost, fees = size + n, cost + n * c, fees + n * f
        if done:
            break
        left = [x - n for x in left]
        for i, (a, _) in enumerate(legs):
            if left[i] <= 1e-9:
                pos[i] += 1
                if pos[i] == len(a):
                    return result(size, cost, fees, payout, top)
                left[i] = a[pos[i]][1]
    return result(size, cost, fees, payout, top)


def result(size, cost, fees, payout, top):
    return {"size": size, "cost": cost + fees, "fees": fees, "profit": size * payout - cost - fees, "gap": top - payout}


NUM = r"\$?\s?(\d[\d,]*(?:\.\d+)?)\s?([kKmMbBtT](?![a-zA-Z]))?"
MONTHS = "january february march april may june july august september october november december".split()
DAY = re.compile(r"\bby (?:end of )?(" + "|".join(MONTHS) + r")(?: (\d{1,2}))?(?:,? (20\d\d))?", re.I)
# 数字越大越难满足 / 数字越小越难满足
UP = re.compile(r"\b(?:above|over|reach|exceed|higher than|greater than|more than|at least)\s+" + NUM, re.I)
DOWN = re.compile(r"\b(?:below|under|dip to|drop to|fall to|lower than|less than)\s+" + NUM, re.I)
BETWEEN = re.compile(r"^will the price of (.+?) be between " + NUM + " and " + NUM + r" on (.+?)\?", re.I)
ABOVE = re.compile(r"^will the price of (.+?) be above " + NUM + r" on (.+?)\?", re.I)
TOUCH = re.compile(r"^will (?:the price of )?(.+?) (?:reach|hit) " + NUM + r" (?:in|by|on) (.+?)\?", re.I)


def number(digits, unit):
    return float(digits.replace(",", "")) * {"k": 1e3, "m": 1e6, "b": 1e9, "t": 1e12}.get((unit or "").lower(), 1)


def source(m):
    """结算来源和时间点相同，三个市场才真的锁得住"""
    t = m["rule"].lower()
    return ("binance" in t, "12:00" in t, "coinbase" in t, "chainlink" in t, "pyth" in t)


def by_date(day, m):
    """“by December 31”这类日期。没写年份时用市场的截止时间推，两者对不上就放弃：
    把 2026 年底当成 2027 年底，组合会整个反过来，两边可能一起输。"""
    month = MONTHS.index(day[1].lower()) + 1
    last = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1]
    try:
        # 美东 12 月 31 日午夜在 UTC 里已经是次年 1 月 1 日
        end = datetime.fromisoformat(m["end"].replace("Z", "+00:00")) - timedelta(days=1)
        date = datetime(int(day[3] or end.year), month, int(day[2] or last), tzinfo=timezone.utc)
    except Exception:
        return None
    return date if day[3] or abs((date - end).days) <= 5 else None


def threshold(m):
    """价位阶梯的方向和数字：+1 数字越大越容易满足，-1 数字越小越容易满足。看不懂返回 None"""
    q = m["q"]
    if re.search(r"\bbetween\b", q, re.I):
        return None
    arrow = {"↓": 1, "↑": -1}.get((re.search("[↓↑]", m["name"] + " " + q) or [""])[0])
    down = re.search(r"\b(?:or (?:lower|below|less)|\(low\))", q, re.I)
    up = re.search(r"\b(?:or (?:higher|above|more|greater)|\(high\))", q, re.I)
    for rx, sign in ((UP, -1), (DOWN, 1)):
        hit = rx.search(q)
        if not hit:
            continue
        # “reach”“hit”本身不分涨跌：箭头和 or lower 说了算，互相矛盾就放弃
        says = {x for x in (arrow, 1 if down else None, -1 if up else None) if x}
        if len(says) > 1 or (says and says != {sign} and not hit[0].lower().startswith("reach")):
            return None
        sign = says.pop() if says else sign
        return sign, number(hit[1], hit[2]), q[:hit.start()] + ("up #" if sign < 0 else "down #") + q[hit.end():]
    return None


def ladders(ms):
    """同一事件里，除了一个数字（或一个日期）之外问题完全相同的市场。返回 (种类, 容易满足的, 难满足的)"""
    groups = defaultdict(list)
    for m in ms:
        if not m["yesno"]:
            continue
        day = DAY.search(m["q"])
        date = by_date(day, m) if day else None
        if date:
            groups["日期", DAY.sub("by #", m["q"]).lower()].append((date.timestamp(), m))
        x = threshold(m)
        if x and (not day or date):
            # 日期也写进分组，只比较同一天的价位
            groups["价格", x[2].lower() + str(date)].append((x[0] * x[1], m))
    for (kind, _), g in groups.items():
        g.sort(key=lambda x: x[0], reverse=True)  # 前面的最容易满足
        for i, (a, easy) in enumerate(g):
            for b, hard in g[i + 1:]:
                if a != b and source(easy) == source(hard):
                    yield kind, easy, hard


def month_start(text, end):
    """“in December”“in 2026”这类期间从哪天开始；看不懂就返回 None"""
    try:
        e = datetime.fromisoformat(end.replace("Z", "+00:00"))
    except Exception:
        return None
    t = text.lower()
    m = re.fullmatch(r"(" + "|".join(MONTHS) + r")(?:,? 20\d\d)?", t)
    if m:
        k = MONTHS.index(m[1]) + 1
        return e.replace(year=e.year - (k > e.month), month=k, day=2, hour=0, minute=0)
    m = re.fullmatch(r"(" + "|".join(MONTHS) + r") (\d{1,2})\s?[-–]\s?(?:[a-z]+ )?\d{1,2}(?:,? 20\d\d)?", t)
    if m:
        k = MONTHS.index(m[1]) + 1
        # 多留一天，避开美东时间和 UTC 的差别
        return datetime(e.year - (k > e.month), k, int(m[2]), 12, tzinfo=timezone.utc)
    return None


def hedges(pairs):
    """跨事件的组合。pairs = [(事件, 市场)]，产出 (种类, 事件, 腿, 至少拿回, 名称, 结算时间)"""
    above, between, touch = defaultdict(dict), [], []
    for e, m in pairs:
        if not m["yesno"]:
            continue
        x = ABOVE.search(m["q"])
        if x:
            above[x[1].lower(), (m["end"] or "")[:10], source(m)][number(x[2], x[3])] = (e, m)
            continue
        x = BETWEEN.search(m["q"])
        if x:
            between.append((x[1].lower(), number(x[2], x[3]), number(x[4], x[5]), e, m))
            continue
        x = TOUCH.search(m["q"])
        if x and "↓" not in m["name"] and not re.search(r"\b(?:low|lower|below)\b", m["q"], re.I):
            touch.append((x[1].lower(), number(x[2], x[3]), x[4], e, m))
    for coin, lo, hi, e, m in between:
        side = above.get((coin, (m["end"] or "")[:10], source(m)), {})
        if lo in side and hi in side:
            (_, a), (_, b) = side[lo], side[hi]
            name = f"{coin} {lo:g}/{hi:g}"
            yield "阶梯+区间", e, [(m["yes"], m["fee"]), (b["yes"], b["fee"]), (a["no"], a["fee"])], 1.0, "买 区间YES、高位YES、低位NO | " + name, m["end"]
            yield "阶梯+区间", e, [(m["no"], m["fee"]), (b["no"], b["fee"]), (a["yes"], a["fee"])], 2.0, "买 区间NO、高位NO、低位YES | " + name, m["end"]
    for coin, k, period, e, m in touch:
        start = month_start(period, m["end"] or "")
        if not start:
            continue
        for (c, day, src), side in above.items():
            if c != coin or k not in side or src[0] != source(m)[0] or not src[0]:
                continue
            _, a = side[k]
            t = datetime.fromisoformat(a["end"].replace("Z", "+00:00"))
            if start <= t <= datetime.fromisoformat(m["end"].replace("Z", "+00:00")):
                yield "触及+收盘", e, [(m["yes"], m["fee"]), (a["no"], a["fee"])], 1.0, f"{coin} {k:g}：买 {period} 触及YES、{day} 高于NO", m["end"]


def days_left(end):
    try:
        t = datetime.fromisoformat(end.replace("Z", "+00:00"))
        return max((t - datetime.now(timezone.utc)).total_seconds() / 86400, 0.04)
    except Exception:
        return None


def scan(a):
    events = load_events(a.events, [t for t in a.tags.split(',') if t])
    jobs, pairs = [], []
    for e in events:
        raw = e.get("markets") or []
        ms = [p for p in map(parse_market, raw) if p]
        for m in ms:
            jobs.append(("同市场 YES+NO", e, [(m["yes"], m["fee"]), (m["no"], m["fee"])], 1.0, m["name"], m["end"], ""))
        pairs += [(e, m) for m in ms]
        for kind, easy, hard in ladders(ms):
            jobs.append((kind + "阶梯", e, [(easy["yes"], easy["fee"]), (hard["no"], hard["fee"])], 1.0,
                         f"买 {easy['name']} YES、{hard['name']} NO", max(easy["end"] or "", hard["end"] or ""), ""))
        if not e.get("negRisk") or len(ms) < 2:
            continue
        # 已关闭的选项：输了没关系，赢了说明事件已定
        won = any(x.get("closed") and (as_list(x.get("outcomePrices")) + ["0"])[0] in ("1", "1.0") for x in raw)
        if won:
            continue
        hidden = sum(1 for x in raw if not x.get("closed")) - len(ms)
        bps = float(e.get("negRiskFeeBips") or 0) / 1e4
        n = len(ms)
        jobs.append(("全买 NO", e, [(m["no"], m["fee"]) for m in ms], (n - 1) * (1 - bps), f"{n} 个选项", None, ""))
        # 买全 YES 只有在选项覆盖了所有可能时才稳赚
        warn = []
        if hidden:
            warn.append(f"有 {hidden} 个选项没开放交易")
        if e.get("negRiskAugmented") or e.get("enableNegRisk") and not any("other" in m["name"].lower() for m in ms):
            warn.append("以后可能新增选项")
        jobs.append(("全买 YES", e, [(m["yes"], m["fee"]) for m in ms], 1.0, f"{n} 个选项", e.get("endDate") or ms[0]["end"], "；".join(warn)))
    jobs += [(kind, e, legs, pay, name, end, "") for kind, e, legs, pay, name, end in hedges(pairs)]
    books = load_books(sorted({t for j in jobs for t, _ in j[2]}))
    found, near, odd = [], [], []
    for kind, e, legs, payout, name, end, warn in jobs:
        r = walk([(books.get(t, []), f) for t, f in legs], payout, a.max_usd)
        if not r:
            continue
        r.update(kind=kind, title=e.get("title", "?"), name=name, warn=warn, url="https://polymarket.com/event/" + str(e.get("slug", "")))
        if kind not in ("同市场 YES+NO", "全买 NO"):
            d = days_left(end or "")
            r["days"] = d
            if d and r["cost"]:
                r["apr"] = r["profit"] / r["cost"] * 365 / d
        r["edge"] = -r["gap"] / payout
        (found if r["profit"] >= a.min_profit else near).append(r)
    # 真实的无风险差价不会有好几个百分点。差太多说明规则读错了，或者两个市场并不等价，
    # 同一事件里同类的其他结果也就不可信。
    bad = {(r["url"], r["kind"]) for r in found if r["edge"] > a.max_edge / 100}
    odd = [r for r in found if (r["url"], r["kind"]) in bad or r["warn"]]
    found = [r for r in found if r not in odd]
    # 同一事件的几个组合往往共用同一批挂单，利润不能相加，只留最好的一个
    best = {}
    for r in sorted(found, key=lambda r: -r["profit"]):
        best.setdefault(r["url"], {**r, "more": -1})["more"] += 1
    found = list(best.values())
    now = datetime.now().strftime("%H:%M:%S")
    count = defaultdict(int)
    for j in jobs:
        count[j[0]] += 1
    print("  检查了：" + "，".join(f"{k} {n}" for k, n in count.items()))
    print(f"[{now}] 事件={len(events)} 组合={len(jobs)} 盘口={len(books)} 扣费后有利润={len(found)} 个事件，可疑={len(odd)}")
    for r in sorted(found, key=lambda r: -r["profit"]):
        line = f"  ✅ {r['kind']} | 利润 ${r['profit']:.2f} | 投入 ${r['cost']:.2f} (含手续费 ${r['fees']:.2f}) | {r['size']:.1f} 份 | {r['title']} / {r['name']}"
        if r.get("days"):
            line += f" | 要等约 {r['days']:.0f} 天" + (f"，年化 {r['apr'] * 100:.1f}%" if r.get("apr") else "")
        print(line + (f" | 同事件另有 {r['more']} 个类似组合" if r["more"] else "") + f"\n     {r['url']}")
        with open("poly_opps.jsonl", "a") as f:
            f.write(json.dumps({"time": datetime.now().isoformat(timespec="seconds"), **r}, ensure_ascii=False) + "\n")
    if odd and a.odd:
        print("  ⚠️ 可疑，不要买（差价大得不合理，或者选项不完整）：")
        for r in sorted(odd, key=lambda r: -r["edge"])[:a.odd]:
            print(f"    差价 {r['edge'] * 100:.1f}% | {r['kind']} | {r['title'][:50]} / {r['name'][:50]}" + (f" | {r['warn']}" if r["warn"] else ""))
    if a.near:
        print("  离赚钱最近的：")
        for r in sorted(near, key=lambda r: r["gap"])[:a.near]:
            print(f"    差 {r['gap'] * 100:+.2f} 美分/份 | {r['kind']} | {r['title'][:60]} / {r['name'][:30]}")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description="Polymarket 套利扫描（只读）")
    p.add_argument("--events", type=int, default=300, help="按 24 小时成交量取前多少个事件")
    p.add_argument("--tags", default="crypto,finance,economy", help="另外扫描这些分类，每个最多 200 个事件")
    p.add_argument("--min-profit", type=float, default=1.0, help="扣费后至少赚多少美元才显示")
    p.add_argument("--max-usd", type=float, default=1000.0, help="每个机会最多投入多少美元")
    p.add_argument("--near", type=int, default=5, help="另外显示几个最接近的")
    p.add_argument("--max-edge", type=float, default=3.0, help="差价超过百分之几就当成规则读错，不算机会")
    p.add_argument("--odd", type=int, default=5, help="另外显示几个可疑的")
    p.add_argument("--loop", type=float, default=0, help="每隔多少秒重复扫描")
    a = p.parse_args()
    try:
        while True:
            scan(a)
            sys.stdout.flush()
            if not a.loop:
                break
            time.sleep(a.loop)
    except KeyboardInterrupt:
        pass
