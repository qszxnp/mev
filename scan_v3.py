import os, json, math
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
w3=Web3(Web3.HTTPProvider(os.getenv("RPC_HTTP_URL"), request_kwargs={"timeout":60}))
MULTICALL=Web3.to_checksum_address("0xcA11bde05977b3631167028862bE2a173976CA11")
V3F=Web3.to_checksum_address("0x1F98431c8aD98523631AE4a59f267346ea31F984")
fr_abi=[{"name":"aggregate3","type":"function","stateMutability":"nonpayable","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"allowFailure","type":"bool"},{"name":"callData","type":"bytes"}]}],"outputs":[{"name":"returnData","type":"tuple[]","components":[{"name":"success","type":"bool"},{"name":"returnData","type":"bytes"}]}]}]
mc=w3.eth.contract(address=MULTICALL,abi=fr_abi)
def batch(calls,chunk=200):
    out=[]
    for i in range(0,len(calls),chunk):
        out+=mc.functions.aggregate3([(t,True,d) for t,d in calls[i:i+chunk]]).call()
    return out
def pad(a): return bytes.fromhex("0"*24+a[2:].lower())
def getPool(a,b,fee): return bytes.fromhex("1698ee82")+pad(a)+pad(b)+fee.to_bytes(32,'big')
def slot0(): return bytes.fromhex("3850c7bd")
def liq(): return bytes.fromhex("1a686502")
def token0(): return bytes.fromhex("0dfe1681")
toks={
"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18),
"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6),
"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6),
"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8),
"DAI":("0x6B175474E89094C44Da98b954EedeAC495271d0F",18),
"LINK":("0x514910771AF9Ca656af840dff83E8264EcF986CA",18),
"UNI":("0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984",18),
"AAVE":("0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9",18),
"wstETH":("0x7f39c581f595B53c5cb19bD0b3f8dA6c935E2Ca0",18),
"rETH":("0xae78736Cd615f374D3085123A210448E74Fc6393",18),
"cbBTC":("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf",8),
"PEPE":("0x6982508145454Ce325dDbE47a25d4ec3d2311933",18),
"SHIB":("0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE",18),
"CRV":("0xD533a949740bb3306d119CC777fa900bA034cd52",18),
"LDO":("0x5A98FcBEA516Cf06857215779Fd812CA3beF1B32",18),
"ARB":("0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1",18),
"ENS":("0xC18360217D8F7Ab5e7c516566761Ea12Ce7F9D72",18),
"MKR":("0x9f8F72aA9304c8B593d555F12ef6589cC3A579A2",18),
"USDe":("0x4c9eDd5852Cd905f086C759E8383e09bFf1e68B3",18),
}
fees=[100,500,3000,10000]
pairs=[(names[i],names[j]) for names in [list(toks)] for i in range(len(names)) for j in range(i+1,len(names))]
q=[];meta=[]
for a,b in pairs:
    for fee in fees:
        q.append((V3F,getPool(Web3.to_checksum_address(toks[a][0]),Web3.to_checksum_address(toks[b][0]),fee)))
        meta.append((a,b,fee))
res=batch(q)
pools=[]
for m,r in zip(meta,res):
    if r[0] and len(r[1])>=32:
        p="0x"+r[1][-20:].hex()
        if int(p,16)!=0: pools.append((m,p))
q=[]
for m,p in pools:
    q+=[(Web3.to_checksum_address(p),slot0()),(Web3.to_checksum_address(p),liq()),(Web3.to_checksum_address(p),token0())]
res=batch(q)
out=[]
for i,(m,p) in enumerate(pools):
    a,b,fee=m
    r0,r1,r2=res[3*i],res[3*i+1],res[3*i+2]
    if not (r0[0] and len(r0[1])>=224 and r1[0] and len(r1[1])>=32 and r2[0] and len(r2[1])>=32): continue
    sqrt=int.from_bytes(r0[1][0:32],'big'); L=int.from_bytes(r1[1][0:32],'big')
    t0="0x"+r2[1][-20:].hex().lower()
    if sqrt==0 or L==0: continue
    # map token0/token1
    if t0==toks[a][0].lower(): s0,s1=a,b
    elif t0==toks[b][0].lower(): s0,s1=b,a
    else: continue
    d0,d1=toks[s0][1],toks[s1][1]
    p_raw=(sqrt/2**96)**2  # token1_raw per token0_raw
    # human price token1 per token0
    price=p_raw*10**(d0-d1)
    # virtual reserves raw
    x=L/sqrt*2**96  # raw token0 (not right: x=L/sqrtP where sqrtP=sqrt/2^96 => x=L*2^96/sqrt)
    y=L*sqrt/2**96
    x_h=x/10**d0; y_h=y/10**d1
    out.append({"a":a,"b":b,"fee":fee,"p":p,"s0":s0,"s1":s1,"price":price,"x":x_h,"y":y_h,"L":L,"sqrt":sqrt,"d0":d0,"d1":d1})
from collections import defaultdict
g=defaultdict(list)
for o in out: g[(o["a"],o["b"])].append(o)
rows=[]
for k,v in g.items():
    if len(v)<2: continue
    # convert all to price of b per a
    def pb(o):
        return o["price"] if o["s0"]==o["a"] else 1/o["price"]
    # use pool with deepest liquidity as reference? list spreads between all
    for i in range(len(v)):
        for j in range(len(v)):
            if i==j: continue
            hi=pb(v[i]); lo=pb(v[j])
            if hi<=lo: continue
            # buy a? if pool i gives more b per a (b is more expensive in a? careful) skip direction math; just report max/min
            spread=(hi-lo)/lo
            # pool j (cheaper b? pb = b per a: higher pb means b worth more / a cheaper)
            rows.append((spread,k,v[i],v[j],pb(v[i]),pb(v[j])))
rows.sort(key=lambda x:-x[0])
print("=== top spreads among V3 fee tiers, with virtual depth ===")
seen=set()
for spread,k,oi,oj,p1,p2 in rows:
    key=(k,round(spread,5))
    if key in seen: continue
    seen.add(key)
    if spread<0.0003: continue
    print(f"{k[0]}/{k[1]} spread={spread*100:.3f}% | A fee={oi['fee']} price={p1:.8f} depth: {oi['x']:.2f} {oi['s0']} / {oi['y']:.2f} {oi['s1']} | B fee={oj['fee']} price={p2:.8f} depth: {oj['x']:.2f} {oj['s0']} / {oj['y']:.2f} {oj['s1']}")
