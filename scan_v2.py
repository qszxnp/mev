import os, json, math
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
w3=Web3(Web3.HTTPProvider(os.getenv("RPC_HTTP_URL"), request_kwargs={"timeout":60}))
MULTICALL=Web3.to_checksum_address("0xcA11bde05977b3631167028862bE2a173976CA11")
UNIV2F=Web3.to_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
SUSHIF=Web3.to_checksum_address("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac")
BASE={"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18),"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6),"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6),"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8)}
cache=json.load(open("/home/ubuntu/mev/data/token_cache.json"))
toks={k.lower():v for k,v in cache.items()}
extra={"LINK":("0x514910771AF9Ca656af840dff83E8264EcF986CA",18),"UNI":("0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984",18),"AAVE":("0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9",18),"MKR":("0x9f8F72aA9304c8B593d555F12ef6589cC3A579A2",18),"CRV":("0xD533a949740bb3306d119CC777fa900bA034cd52",18),"PEPE":("0x6982508145454Ce325dDbE47a25d4ec3d2311933",18),"SHIB":("0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE",18),"ARB":("0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1",18),"LDO":("0x5A98FcBEA516Cf06857215779Fd812CA3beF1B32",18),"ENS":("0xC18360217D8F7Ab5e7c516566761Ea12Ce7F9D72",18),"SUSHI":("0x6B3595068778DD592e39A122f4f5a5cF09C90fE2",18),"COMP":("0xc00e94Cb662C3520282E6f5717214004A7f26888",18),"SNX":("0xC011a73ee8576Fb46F5E1c5751cA3B9Fe0af2a6F",18),"1INCH":("0x111111111117dC0aa78b770fA6A738034120C302",18),"RPL":("0xD33526068D116cE69F19A9ee46F0bd304F21A51f",18),"YFI":("0x0bc529c00C6401aEF6D220BE8C6Ea1667F6Ad93e",18),"GRT":("0xc944E90C64B2c07662A292be6244BDf05Cda44a7",18),"FXS":("0x3432B6A60D23Ca0dFCa7761B7ab56459D9C964D0",18),"BAL":("0xba100000625a3754423978a60c9317c58a424e3D",18)}
for k,(a,dec) in extra.items():
    if a.lower() not in toks: toks[a.lower()]={"symbol":k,"decimals":dec}
items=[(a,v["symbol"],v["decimals"]) for a,v in toks.items()]
fr_abi=[{"name":"aggregate3","type":"function","stateMutability":"nonpayable","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"allowFailure","type":"bool"},{"name":"callData","type":"bytes"}]}],"outputs":[{"name":"returnData","type":"tuple[]","components":[{"name":"success","type":"bool"},{"name":"returnData","type":"bytes"}]}]}]
mc=w3.eth.contract(address=MULTICALL,abi=fr_abi)
def batch_calls(calls,chunk=150):
    out=[]
    for i in range(0,len(calls),chunk):
        sub=calls[i:i+chunk]
        out+=mc.functions.aggregate3([(t,True,d) for t,d in sub]).call()
    return out
def pad(addr): return bytes.fromhex("0"*24+addr[2:].lower())
def enc_getPair(a,b): return bytes.fromhex("e6a43905")+pad(a)+pad(b)
def enc_getReserves(): return bytes.fromhex("0902f1ac")
def enc_token0(): return bytes.fromhex("0dfe1681")
queries=[];meta=[]
for a,sym,dec in items:
    if any(a.lower()==b[0].lower() for b in BASE.values()): continue
    for bname,(b,bdec) in BASE.items():
        for fac,fname in [(UNIV2F,"uni"),(SUSHIF,"sushi")]:
            queries.append((fac,enc_getPair(Web3.to_checksum_address(a),Web3.to_checksum_address(b))))
            meta.append((a.lower(),sym,dec,bname))
res=batch_calls(queries)
pairs=[]
for m,r in zip(meta,res):
    if r[0] and len(r[1])>=32:
        p="0x"+r[1][-20:].hex()
        if int(p,16)!=0: pairs.append((m,p))
res2=batch_calls([(Web3.to_checksum_address(p),enc_getReserves()) for m,p in pairs])
by={}
for (m,p),r in zip(pairs,res2):
    if not (r[0] and len(r[1])>=64): continue
    tok,sym,dec,bname=m
    r0=int.from_bytes(r[1][0:32],'big'); r1=int.from_bytes(r[1][32:64],'big')
    if r0==0 or r1==0: continue
    by.setdefault((tok,sym,dec,bname),{})[p]=(r0,r1)
# get token0 for each unique pool
allpools=[]
for k,d in by.items():
    for p,(r0,r1) in d.items(): allpools.append((k,p,r0,r1))
# pair two factories by token/base: query factories again? we lost fname. redo minimal mapping
# rebuild mapping with fname
pairmap={}
for m,p in pairs: pairmap.setdefault(m,[]).append(p)
# token0 for all unique pools
unique=list({p for m,p in pairs})
t0res=batch_calls([(Web3.to_checksum_address(p),enc_token0()) for p in unique])
t0map={p:("0x"+r[1][-20:].hex().lower() if r[0] and len(r[1])>=32 else None) for p,r in zip(unique,t0res)}
# fee tiers: uni/sushi 30 bps
def out_amt(x, rin, rout, fee=30):
    return rout*x*(10000-fee)//(rin*10000 + x*(10000-fee))
def optimal(rin_a,rout_a,rin_b,rout_b,fee_a=30,fee_b=30):
    # pool A: in base rin_a -> out mid rout_a; pool B: in mid rin_b -> out base rout_b
    a=(10000-fee_a)/10000; b=(10000-fee_b)/10000
    if rin_a<=0 or rout_a<=0 or rin_b<=0 or rout_b<=0: return 0,0
    K=math.sqrt(a*rout_b*b*rin_b/(rin_a*rout_a)) if False else None
    # derivation vars: u=rin_a, v=rout_a (mid), s=rin_b (mid reserves pool B), t=rout_b (base reserves pool B)
    u,v,s,t=float(rin_a),float(rout_a),float(rin_b),float(rout_b)
    K=math.sqrt(a*t*b*s/(u*v))
    if K<=1: return 0,0
    y=(K*v-s)/(K+b)
    if y<=0 or y>=v: return 0,0
    x=y*u/(a*(v-y))
    xi=int(x)
    best=(0,0)
    for xx in range(max(1,xi-3), xi+4):
        yy=out_amt(xx,rin_a,rout_a,fee_a)
        zz=out_amt(yy,rin_b,rout_b,fee_b)
        if zz-xx>best[0]: best=(zz-xx,xx)
    return best
# also compare same pair across factories
rows=[]
for m,ps in pairmap.items():
    if len(ps)<2: continue
    tok,sym,dec,bname=m
    (baddr,bdec)=BASE[bname]
    ps_sorted=sorted(ps)
    p1,p2=ps_sorted[0],ps_sorted[1]
    d1=by[(tok,sym,dec,bname)]; r01,r11=d1[p1]; r02,r12=d1[p2]
    # identify base side for each pool
    def orient(p,r0,r1):
        t0=t0map.get(p)
        return (r0,r1) if t0==baddr.lower() else (r1,r0)
    ub,um=orient(p1,r01,r11); sb,sm=orient(p2,r02,r12)
    pr1,x1=optimal(ub,um,sm,sb)
    pr2,x2=optimal(sb,sm,um,ub)
    if pr1>=pr2: pr,x,dirn=pr1,x1,"p1->p2"
    else: pr,x,dirn=pr2,x2,"p2->p1"
    if pr<=0: continue
    rows.append((pr/(10**bdec), x/(10**bdec), sym,bname,dirn,p1,p2,ub,um,sb,sm,dec))
rows.sort(reverse=True)
print("common pairs:",len(rows),"positive:",len(rows))
for r in rows[:25]:
    pr,x,sym,bname,dirn,p1,p2,ub,um,sb,sm,dec=r
    print(f"{sym:>16}/{bname:<4} profit={pr:.8f} {bname} in={x:.6f} {bname} pools={p1[:10]}/{p2[:10]} reserves_base/mid A={ub},{um} B={sb},{sm}")
