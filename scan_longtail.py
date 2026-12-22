#!/usr/bin/env python3
"""Scan Uniswap token list for cross-venue price dislocations (UniV2 / Sushi / V3 fee tiers)."""
import os, json, time, math
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
w3=Web3(Web3.HTTPProvider(os.getenv("RPC_HTTP_URL"), request_kwargs={"timeout":20}))
MC=Web3.to_checksum_address("0xcA11bde05977b3631167028862bE2a173976CA11")
V3F=Web3.to_checksum_address("0x1F98431c8aD98523631AE4a59f267346ea31F984")
UNIV2F=Web3.to_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
SUSHIF=Web3.to_checksum_address("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac")
WETH="0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
MCABI=[{"name":"aggregate3","type":"function","stateMutability":"nonpayable","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"allowFailure","type":"bool"},{"name":"callData","type":"bytes"}]}],"outputs":[{"name":"returnData","type":"tuple[]","components":[{"name":"success","type":"bool"},{"name":"returnData","type":"bytes"}]}]}]
mc=w3.eth.contract(address=MC,abi=MCABI)
def pad(a): return bytes.fromhex("0"*24+a[2:].lower())
def sel(sig4): return bytes.fromhex(sig4)
def getPair_data(a,b): return bytes.fromhex("e6a43905")+pad(a)+pad(b)
def getPool_data(a,b,fee): return bytes.fromhex("1698ee82")+pad(a)+pad(b)+fee.to_bytes(32,'big')
def balanceOf_data(a): return bytes.fromhex("70a08231")+pad(a)
RESERVES=bytes.fromhex("0902f1ac"); TOKEN0=bytes.fromhex("0dfe1681"); SLOT0=bytes.fromhex("3850c7bd"); LIQ=bytes.fromhex("1a686502")
def mcalls(calls, chunk=120, label=""):
    out=[]
    for i in range(0,len(calls),chunk):
        sub=calls[i:i+chunk]
        if label: print(f"  {label} chunk {i//chunk+1}/{(len(calls)+chunk-1)//chunk}",flush=True)
        ok=False
        for attempt in range(3):
            try:
                res=mc.functions.aggregate3([(t,True,d) for t,d in sub]).call()
                out+=res; ok=True; break
            except Exception as e:
                print("   chunk err",str(e)[:120],flush=True)
                time.sleep(1)
        if not ok:
            out += [(False,b"")]*len(sub)
    return out
def fmt_addr(b): return "0x"+b[-20:].hex()
if __name__=="__main__":
    eth_usd=1500.0
    tl=json.load(open("/home/ubuntu/mev/data/uniswap_tokenlist_mainnet.json"))
    toks={}
    for t in tl:
        a=t["address"].lower()
        if a==WETH.lower(): continue
        if t.get("extensions",{}).get("bridgeInfo"): pass
        toks[a]={"symbol":t["symbol"],"decimals":t["decimals"]}
    print("tokens",len(toks),"t0",time.time(),flush=True)
    # Step 1: discover pools for each token vs WETH
    W=Web3.to_checksum_address(WETH)
    calls=[]; meta=[]
    for a in toks:
        A=Web3.to_checksum_address(a)
        calls.append((UNIV2F,getPair_data(A,W))); meta.append(("univ2",a,0))
        calls.append((SUSHIF,getPair_data(A,W))); meta.append(("sushi",a,0))
        for fee in [100,500,3000,10000]:
            calls.append((V3F,getPool_data(A,W,fee))); meta.append(("v3",a,fee))
    print("discovery calls",len(calls),flush=True)
    res=mcalls(calls,150)
    pools=[]
    for m,r in zip(meta,res):
        if not (r[0] and len(r[1])>=32): continue
        p=fmt_addr(r[1])
        if int(p,16)==0: continue
        pools.append((m[0],m[1],m[2],Web3.to_checksum_address(p)))
    print("pools found",len(pools),flush=True)
    print("step2 start",time.time(),flush=True)
    # Step 2: fetch state for all pools
    calls=[]; pmeta=[]
    for kind,tok,fee,p in pools:
        if kind in ("univ2","sushi"):
            calls.append((p,RESERVES)); pmeta.append((kind,tok,fee,p,"res"))
            calls.append((p,TOKEN0)); pmeta.append((kind,tok,fee,p,"t0"))
        else:
            calls.append((p,SLOT0)); pmeta.append((kind,tok,fee,p,"slot0"))
            calls.append((p,TOKEN0)); pmeta.append((kind,tok,fee,p,"t0"))
            calls.append((p,LIQ)); pmeta.append((kind,tok,fee,p,"liq"))
    res=mcalls(calls,120)
    state={}
    for (kind,tok,fee,p,what),r in zip(pmeta,res):
        key=(kind,tok,fee,p)
        state.setdefault(key,{})
        if not (r[0] and len(r[1])>0): continue
        if what=="res" and len(r[1])>=64:
            state[key]["r0"]=int.from_bytes(r[1][0:32],'big'); state[key]["r1"]=int.from_bytes(r[1][32:64],'big')
        elif what=="t0" and len(r[1])>=32:
            state[key]["t0"]=fmt_addr(r[1]).lower()
        elif what=="slot0" and len(r[1])>=32:
            state[key]["sqrt"]=int.from_bytes(r[1][0:32],'big')
        elif what=="liq" and len(r[1])>=32:
            state[key]["L"]=int.from_bytes(r[1][0:32],'big')
    print("step2 done",time.time(),flush=True)
    # compute prices & rough liquidity
    venues={}
    for (kind,tok,fee,p),st in state.items():
        if "t0" not in st: continue
        dec=toks[tok]["decimals"]
        t0=st["t0"]
        try:
            if kind in ("univ2","sushi"):
                if "r0" not in st or st["r0"]==0 or st["r1"]==0: continue
                r0,r1=st["r0"],st["r1"]
                if t0==WETH.lower():
                    weth_res=r0/1e18; tok_res=r1/10**dec
                elif t0==tok:
                    tok_res=r0/10**dec; weth_res=r1/1e18
                else: continue
                if tok_res<=0: continue
                price=weth_res/tok_res  # WETH per token
                tvl=2*weth_res*eth_usd
                venues.setdefault(tok,[]).append({"venue":f"{kind}","fee":fee,"price":price,"tvl":tvl,"pool":p,
                                                   "base_res":weth_res,"mid_res":tok_res,"kind":kind})
            else:
                sqrt=st.get("sqrt",0)
                if sqrt==0 or st.get("L",0)==0: continue
                raw=(sqrt/2**96)**2  # token1_raw per token0_raw
                if t0==WETH.lower():
                    # token0=WETH, token1=tok: raw = tok/WETH human ratio*10^(dec-18)? raw = tok_raw/weth_raw
                    # WETH per token = 1 / (raw * 10^(18-dec))
                    price=1.0/(raw*10**(18-dec))
                elif t0==tok:
                    # token0=tok, token1=WETH: raw=weth_raw/tok_raw; WETH per token = raw*10**(dec-18)
                    price=raw*10**(dec-18)
                else: continue
                venues.setdefault(tok,[]).append({"venue":f"v3-{fee}","fee":fee,"price":price,"tvl":None,"pool":p,
                                                   "kind":"v3"})
        except Exception:
            continue
    # find spreads across venues
    cands=[]
    for tok,lst in venues.items():
        if len(lst)<2: continue
        prices=[x["price"] for x in lst if x["price"]>0 and math.isfinite(x["price"])]
        if len(prices)<2: continue
        hi=max(lst,key=lambda x:x["price"]); lo=min(lst,key=lambda x:x["price"])
        spread=(hi["price"]-lo["price"])/lo["price"]
        # v2 pools with tvl > 500 or v3 promising
        tvl_lo=lo.get("tvl") or 0; tvl_hi=hi.get("tvl") or 0
        if spread>0.015:
            cands.append((spread,tok,lo,hi,lst,tvl_lo,tvl_hi))
    cands.sort(reverse=True,key=lambda x:x[0])
    print("price dislocations >1.5%:",len(cands),flush=True)
    # Step 3: fetch actual token balances for ALL V3 pools to measure real TVL
    v3all=[]
    for tok,lst in venues.items():
        for v in lst:
            if v["kind"]=="v3": v3all.append((tok,v))
    print("step3 all v3 pools",len(v3all),flush=True)
    calls=[]; meta=[]
    for tok,v in v3all:
        p=Web3.to_checksum_address(v["pool"])
        calls.append((p,balanceOf_data(Web3.to_checksum_address(WETH)))); meta.append((tok,v,"weth"))
        calls.append((p,balanceOf_data(Web3.to_checksum_address(tok)))); meta.append((tok,v,"tok"))
    for tok,lst in venues.items():
        for v in lst:
            if v["kind"]=="v3": v["tvl"]=0.0
    if calls:
        res=mcalls(calls,60,"step3")
        for (tok,v,what),r in zip(meta,res):
            if r[0] and len(r[1])>=32:
                val=int.from_bytes(r[1][:32],'big')
                if what=="weth":
                    v["tvl"]=2*(val/1e18)*eth_usd
            # if token bal 0 also zero tvl
            if r[0] and len(r[1])>=32 and what=="tok":
                if int.from_bytes(r[1][:32],'big')==0: v["tvl"]=0.0
    print("step4 filter start",flush=True)
    out=[]
    for tok,lst in venues.items():
        if len(lst)<2: continue
        liquid=[v for v in lst if (v.get("tvl") or 0)>=500]
        if len(liquid)<2: continue
        # remove duplicate venue fee? keep
        hi=max(liquid,key=lambda x:x["price"]); lo=min(liquid,key=lambda x:x["price"])
        if lo["price"]<=0: continue
        spread=(hi["price"]-lo["price"])/lo["price"]
        if spread>0.005:
            out.append((spread,tok,lo,hi,lst))
    out.sort(reverse=True,key=lambda x:x[0])
    print("liquid dislocations >0.5%:",len(out),flush=True)
    for spread,tok,lo,hi,lst in out[:40]:
        sym=toks[tok]["symbol"]
        print("DISLOC",sym,round(spread*100,2),lo["venue"],lo["price"],int(lo.get("tvl") or 0),hi["venue"],hi["price"],int(hi.get("tvl") or 0),flush=True)
