#!/usr/bin/env python3
"""Fast exact on-chain quote scanner: Uniswap V3 (all fee tiers) + UniV2 + Sushi + Curve 3pool.
Finds cross-venue cycles using live eth_call quotes (no aggregator/API dependency)."""
import os, sys, json, time
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
RPC=os.getenv("RPC_HTTP_URL")
w3=Web3(Web3.HTTPProvider(RPC, request_kwargs={"timeout":30}))
MC=Web3.to_checksum_address("0xcA11bde05977b3631167028862bE2a173976CA11")
QUOTER=Web3.to_checksum_address("0x61fFE014bA17989E743c5F6cB21bF9697530B21e")
V3F=Web3.to_checksum_address("0x1F98431c8aD98523631AE4a59f267346ea31F984")
UNIV2F=Web3.to_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
SUSHIF=Web3.to_checksum_address("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac")
CURVE3=Web3.to_checksum_address("0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7")
TOK={
"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18,1500.0),
"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6,1.0),
"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6,1.0),
"DAI": ("0x6B175474E89094C44Da98b954EedeAC495271d0F",18,1.0),
"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8,45000.0),
"LINK":("0x514910771AF9Ca656af840dff83E8264EcF986CA",18,7.7),
"UNI": ("0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984",18,4.3),
"AAVE":("0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9",18,92.0),
"wstETH":("0x7f39c581f595B53c5cb19bD0b3f8dA6c935E2Ca0",18,1877.0),
"rETH":("0xae78736Cd615f374D3085123A210448E74Fc6393",18,1740.0),
"cbBTC":("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf",8,45000.0),
"USDe":("0x4c9eDd5852Cd905f086C759E8383e09bFf1e68B3",18,1.0),
}
MCABI=[{"name":"aggregate3","type":"function","stateMutability":"nonpayable","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"allowFailure","type":"bool"},{"name":"callData","type":"bytes"}]}],"outputs":[{"name":"returnData","type":"tuple[]","components":[{"name":"success","type":"bool"},{"name":"returnData","type":"bytes"}]}]}]
QABI=[{"name":"quoteExactInputSingle","type":"function","stateMutability":"nonpayable","inputs":[{"name":"params","type":"tuple","components":[{"name":"tokenIn","type":"address"},{"name":"tokenOut","type":"address"},{"name":"amountIn","type":"uint256"},{"name":"fee","type":"uint24"},{"name":"sqrtPriceLimitX96","type":"uint160"}]}],"outputs":[{"name":"amountOut","type":"uint256"},{"name":"sqrtPriceX96After","type":"uint160"},{"name":"initializedTicksCrossed","type":"uint32"},{"name":"gasEstimate","type":"uint256"}]}]
FABI=[{"name":"getPool","type":"function","stateMutability":"view","inputs":[{"name":"a","type":"address"},{"name":"b","type":"address"},{"name":"fee","type":"uint24"}],"outputs":[{"name":"","type":"address"}]},{"name":"getPair","type":"function","stateMutability":"view","inputs":[{"name":"a","type":"address"},{"name":"b","type":"address"}],"outputs":[{"name":"","type":"address"}]}]
RABI=[{"name":"getReserves","type":"function","stateMutability":"view","inputs":[],"outputs":[{"name":"r0","type":"uint112"},{"name":"r1","type":"uint112"},{"name":"ts","type":"uint32"}]},{"name":"token0","type":"function","stateMutability":"view","inputs":[],"outputs":[{"name":"","type":"address"}]}]
mc=w3.eth.contract(address=MC,abi=MCABI); q=w3.eth.contract(address=QUOTER,abi=QABI)
fab=w3.eth.contract(address=V3F,abi=FABI); ufab=w3.eth.contract(address=UNIV2F,abi=FABI); sfab=w3.eth.contract(address=SUSHIF,abi=FABI)
curve=w3.eth.contract(address=CURVE3,abi=[{"name":"get_dy","type":"function","stateMutability":"view","inputs":[{"name":"i","type":"int128"},{"name":"j","type":"int128"},{"name":"dx","type":"uint256"}],"outputs":[{"name":"","type":"uint256"}]}])
def mcalls(calls, chunk=120):
    out=[]
    for i in range(0,len(calls),chunk):
        sub=calls[i:i+chunk]
        res=mc.functions.aggregate3([(t,True,d) for t,d in sub]).call()
        out+=res
    return out
if __name__=="__main__":
    names=list(TOK)
    # discover pools cache
    cache_path="/home/ubuntu/mev/data/pool_map_cache.json"
    if os.path.exists(cache_path):
        pm=json.load(open(cache_path))
    else:
        pm={"v3":{},"univ2":{},"sushi":{}}
        calls=[]; meta=[]
        for i in range(len(names)):
            for j in range(i+1,len(names)):
                a,b=names[i],names[j]
                A=Web3.to_checksum_address(TOK[a][0]); B=Web3.to_checksum_address(TOK[b][0])
                for fee in [100,500,3000,10000]:
                    calls.append((V3F,fab.functions.getPool(A,B,fee)._encode_transaction_data())); meta.append(("v3",a,b,fee))
                for fn,key in [(ufab,"univ2"),(sfab,"sushi")]:
                    calls.append((fn.address,fn.functions.getPair(A,B)._encode_transaction_data())); meta.append((key,a,b,0))
        res=mcalls(calls,150)
        for (kind,a,b,fee),r in zip(meta,res):
            if not r[0] or len(r[1])<32: continue
            addr="0x"+r[1][-20:].hex()
            if int(addr,16)==0: continue
            pm["v3"][f"{a}|{b}|{fee}"]=addr
            if kind!="v3": pm[kind][f"{a}|{b}"]=addr
        json.dump(pm,open(cache_path,"w"))
    # fetch v2/sushi reserves + token0 once (pools static, reserves per scan)
    v2pairs=[]
    for key in ["univ2","sushi"]:
        for k,addr in pm[key].items():
            a,b=k.split("|"); v2pairs.append((key,a,b,addr))
    # V3 active pools list
    v3pools=[]
    for k,addr in pm["v3"].items():
        a,b,fee=k.split("|"); fee=int(fee); v3pools.append((a,b,fee,addr))
    # remove duplicate pair orientations: keys generated i<j; ensure a=names[i]? yes a<b index; but names order not address; handle orientation via token0 for v3 too
    # fetch v3 token0 and liquidity to filter
    def enc_slot0(): return bytes.fromhex("3850c7bd")
    def enc_t0(): return bytes.fromhex("0dfe1681")
    calls=[]
    for a,b,fee,addr in v3pools:
        calls.append((Web3.to_checksum_address(addr),enc_t0()))
        calls.append((Web3.to_checksum_address(addr),enc_slot0()))
    res=mcalls(calls,120)
    v3info=[]
    for idx,(a,b,fee,addr) in enumerate(v3pools):
        r0,r1=res[2*idx],res[2*idx+1]
        if not (r0[0] and r1[0] and len(r0[1])>=32 and len(r1[1])>=32): continue
        t0="0x"+r0[1][-20:].hex().lower()
        sqrt=int.from_bytes(r1[1][:32],'big')
        if sqrt==0: continue
        # token0 orientation
        v3info.append({"a":a,"b":b,"fee":fee,"addr":addr,"t0":t0,"sqrt":sqrt})
    calls=[]
    for key,a,b,addr in v2pairs:
        P=Web3.to_checksum_address(addr)
        calls.append((P,bytes.fromhex("0902f1ac")))
        calls.append((P,bytes.fromhex("0dfe1681")))
    res=mcalls(calls,120)
    v2info=[]
    for idx,(key,a,b,addr) in enumerate(v2pairs):
        r0,r1=res[2*idx],res[2*idx+1]
        if not (r0[0] and r1[0] and len(r0[1])>=64 and len(r1[1])>=32): continue
        rr0=int.from_bytes(r0[1][:32],'big'); rr1=int.from_bytes(r0[1][32:64],'big')
        if rr0==0 or rr1==0: continue
        t0="0x"+r1[1][-20:].hex().lower()
        v2info.append({"venue":key,"a":a,"b":b,"addr":addr,"r0":rr0,"r1":rr1,"t0":t0})
    print("v3 pools",len(v3info),"v2/sushi pools",len(v2info))
    # Build quotes at fixed USD notional for each token as source
    notional=float(sys.argv[1]) if len(sys.argv)>1 else 10000.0
    # For each token, amount = notional/price
    amounts={n:int(notional/TOK[n][2]*10**TOK[n][1]) for n in names}
    # Collect quotes: for each directed pair, list (venue, out_amount, meta)
    edges={}
    # V3 quotes via multicall: for each pool, both directions (use token0 orientation from pool data? quote tokenIn/Out can be either order; Uniswap pool supports both)
    calls=[]; meta=[]
    for info in v3info:
        a,b,fee,addr=info["a"],info["b"],info["fee"],info["addr"]
        for ti,to in [(a,b),(b,a)]:
            amt=amounts[ti]
            data=q.functions.quoteExactInputSingle((Web3.to_checksum_address(TOK[ti][0]),Web3.to_checksum_address(TOK[to][0]),amt,fee,0))._encode_transaction_data()
            calls.append((QUOTER,data)); meta.append(("v3",ti,to,fee,addr,amt))
    res=mcalls(calls,110)
    for m,r in zip(meta,res):
        if not (r[0] and len(r[1])>=32): continue
        out=int.from_bytes(r[1][:32],'big')
        if out<=0: continue
        kind,ti,to,fee,addr,amt=m
        edges.setdefault((ti,to),[]).append({"venue":f"v3-{fee}","out":out,"amt":amt,"addr":addr})
    # V2/Sushi quotes locally
    for info in v2info:
        a,b,key=info["a"],info["b"],info["venue"]
        t0=info["t0"]; A=TOK[a][0].lower()
        # reserves by token
        if t0==A: rA,rB=info["r0"],info["r1"]
        else: rA,rB=info["r1"],info["r0"]
        for ti,to,rIn,rOut in [(a,b,rA,rB),(b,a,rB,rA)]:
            amt=amounts[ti]
            out=rOut*amt*9970//(rIn*10000+amt*9970)
            if out>0: edges.setdefault((ti,to),[]).append({"venue":key,"out":out,"amt":amt,"addr":info["addr"]})
    # Curve 3pool
    idxmap={"DAI":0,"USDC":1,"USDT":2}
    for ti in idxmap:
        for to in idxmap:
            if ti==to: continue
            amt=amounts[ti]
            out=curve.functions.get_dy(idxmap[ti],idxmap[to],amt).call()
            if out>0: edges.setdefault((ti,to),[]).append({"venue":"curve3","out":out,"amt":amt,"addr":str(CURVE3)})
    # USD value ratio per edge at standardized notional (amounts are ~$notional)
    rate_edges={}
    for k,lst in edges.items():
        ti,to=k
        best=None
        for e in lst:
            out_val=e["out"]/10**TOK[to][1]*TOK[to][2]
            in_val=e["amt"]/10**TOK[ti][1]*TOK[ti][2]
            r=out_val/in_val
            if best is None or r>best[0]: best=(r,e)
        rate_edges[k]=best
    # print best edges with rate deviating strongly from parity
    rows=[]
    for (ti,to),(r,e) in rate_edges.items():
        rows.append((r,ti,to,e["venue"]))
    rows.sort(reverse=True)
    print("=== highest single-edge rates at $%.0f ==="%notional)
    for r,ti,to,v in rows[:12]:
        print(f" {ti}->{to} {r:.6f} via {v}")
    # find cycles 2..4 using product of best edge rates (approx at standard notional)
    best_cycles=[]
    for start in names:
        def dfs(cur,path,rate):
            if len(path)>1 and cur==start:
                best_cycles.append((rate,list(path))); return
            if len(path)>=4: return
            for to in names:
                if to==cur: continue
                if to!=start and to in path: continue
                if (cur,to) not in rate_edges: continue
                r=rate_edges[(cur,to)][0]
                # prune
                path.append(to); dfs(to,path,rate*r); path.pop()
        dfs(start,[start],1.0)
    # dedupe rotations
    seen=set(); uniq=[]
    for rate,path in sorted(best_cycles,reverse=True):
        key=tuple(path)
        if key in seen: continue
        # normalize rotation to start at alphabetically min? keep only if start==min(path) or start=="WETH"
        seen.add(key); uniq.append((rate,path))
    print("=== top cycles (standardized $%.0f edges) ==="%notional)
    shown=0
    for rate,path in uniq:
        pth=path[:-1] if len(path)>1 and path[0]==path[-1] else path
        print(f" {rate:.6f} "+" -> ".join(f"{p}[{rate_edges[(pth[i],pth[(i+1)%len(pth)])][1]['venue']}]" for i,p in enumerate(pth)))
        shown+=1
        if shown>=10: break
    if shown==0: print(" none")
