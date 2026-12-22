import json, urllib.request, urllib.parse, time, sys
API="https://aggregator-api.kyberswap.com/ethereum/api/v1"
HDR={"User-Agent":"curl/8.5.0"}
T={
"WETH":("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",18,1500),
"USDT":("0xdac17f958d2ee523a2206206994597c13d831ec7",6,1),
"USDC":("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",6,1),
"WBTC":("0x2260fac5e5542a773aa44fbcfedf7c193bc2c599",8,45000),
"DAI":("0x6b175474e89094c44da98b954eedeac495271d0f",18,1),
}
def route(ti,to,amt):
    u=f"{API}/routes?"+urllib.parse.urlencode({"tokenIn":T[ti][0],"tokenOut":T[to][0],"amountIn":str(int(amt))})
    req=urllib.request.Request(u,headers=HDR)
    for _ in range(3):
        try:
            with urllib.request.urlopen(req,timeout=10) as r:
                j=json.load(r)
            if "data" in j: return j["data"]["routeSummary"]
        except Exception as e:
            time.sleep(0.5)
    return None
def cycle(ti,to,usd):
    amt=T[ti][1] and int(usd/T[ti][2]*10**T[ti][1])
    if amt<1: amt=1
    r1=route(ti,to,amt)
    if not r1: return None
    o1=int(r1["amountOut"])
    r2=route(to,ti,o1)
    if not r2: return None
    o2=int(r2["amountOut"])
    gas=int(r1["gas"])+int(r2["gas"])
    profit_usd=(o2-amt)/10**T[ti][1]*T[ti][2]
    gas_usd=gas*0.1e-9*1500  # at 0.1 gwei
    venues1=[h["exchange"] for p in r1.get("route",[]) for h in p]
    venues2=[h["exchange"] for p in r2.get("route",[]) for h in p]
    return profit_usd, (o2-amt)/amt*1e4, gas_usd, venues1, venues2
t0=time.time()
pairs=[("WETH","USDT"),("WETH","USDC"),("USDC","USDT"),("WETH","WBTC"),("WETH","DAI")]
i=0
while time.time()-t0 < 35:
    i+=1
    line=[f"t={time.time()-t0:5.1f}s"]
    for a,b in pairs:
        for usd in [1000]:
            c=cycle(a,b,usd)
            if not c: continue
            p,bps,gas,v1,v2=c
            if p>-0.05:
                line.append(f"{a}/{b} {p:+.3f}$ ({bps:+.1f}bp) g${gas:.2f} [{','.join(v1)}|{','.join(v2)}]")
    print(" | ".join(line),flush=True)
    time.sleep(1.0)
