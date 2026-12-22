import json, urllib.request, urllib.parse, time, os
API="https://aggregator-api.kyberswap.com/ethereum/api/v1"
HDR={"User-Agent":"curl/8.5.0","Content-Type":"application/json"}
T={
"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18,1500),
"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6,1),
"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6,1),
"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8,45000),
"DAI":("0x6B175474E89094C44Da98b954EedeAC495271d0F",18,1),
}
def kg(ti,to,amt):
    u=f"{API}/routes?"+urllib.parse.urlencode({"tokenIn":T[ti][0],"tokenOut":T[to][0],"amountIn":str(int(amt))})
    with urllib.request.urlopen(urllib.request.Request(u,headers=HDR),timeout=10) as r:
        return json.load(r)["data"]["routeSummary"]
def kb(rs,sender,recipient,slippage=30,dl=60):
    body={"routeSummary":rs,"sender":sender,"recipient":recipient,"slippageTolerance":slippage,"deadline":int(time.time())+dl,"source":"mev-bot"}
    req=urllib.request.Request(f"{API}/route/build",data=json.dumps(body).encode(),headers=HDR,method="POST")
    with urllib.request.urlopen(req,timeout=15) as r:
        return json.load(r)["data"]
SENDER="0x202bee0fd0DdD5d9940266737fDc77a4F38b64a8"
def evalcycle(a,b,notional,buffer_bps=10):
    amt=int(notional/T[a][2]*10**T[a][1])
    rs1=kg(a,b,amt); b1=kb(rs1,SENDER,SENDER)
    o1=int(b1["amountOut"])
    amt2=o1*(10000-buffer_bps)//10000
    rs2=kg(b,a,amt2); b2=kb(rs2,SENDER,SENDER)
    o2=int(b2["amountOut"])
    # leftover in b converted at leg2 rate
    leftover=o1-amt2
    leftover_a=leftover*o2/amt2 if amt2 else 0
    gross_a=(o2-amt)+leftover_a
    gas=int(b1["gas"])+int(b2["gas"])+600000
    v1=[h["exchange"] for p in rs1.get("route",[]) for h in p]
    v2=[h["exchange"] for p in rs2.get("route",[]) for h in p]
    return gross_a,gas,v1,v2,amt,o1,amt2,o2
pairs=[("WETH","USDT"),("WETH","USDC"),("WETH","DAI"),("WETH","WBTC"),("USDC","USDT")]
sizes={"WETH":[0.5,1,2,5,10],"USDC":[1000,5000,10000],"USDT":[1000,5000,10000]}
t0=time.time(); i=0
while time.time()-t0<40:
    i+=1; res=[]
    for a,b in pairs:
        ns=[x*1500 for x in sizes["WETH"]] if a=="WETH" else sizes[a]
        for n in ns:
            try:
                g,gas,v1,v2,amt,o1,amt2,o2=evalcycle(a,b,n)
                prof_usd=g/10**T[a][1]*T[a][2]
                gas_usd=gas*0.08e-9*1500
                net=prof_usd-gas_usd
                if net>0.05:
                    res.append((net,prof_usd,gas_usd,n,f"{a}/{b}",v1,v2))
            except Exception as e:
                pass
    res.sort(reverse=True)
    print(f"[{time.time()-t0:5.1f}s]", " || ".join(f"{p[4]} ${p[3]:.0f} profit=${p[1]:.3f} gas=${p[2]:.3f} net=${p[0]:.3f} [{','.join(p[5])}|{','.join(p[6])}]" for p in res[:4]) or "none", flush=True)
    time.sleep(0.5)
