import os, json, asyncio, aiohttp, math
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
RPC=os.getenv("RPC_HTTP_URL")
w3=Web3()
QUOTER="0x61ffe014ba17989e743c5f6cB21bF9697530B21e"
V3="0x1F98431c8aD98523631AE4a59f267346ea31F984"
UNIR="0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D"
SUSHIR="0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F"
CURVE3="0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7"
T={
"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18,1500.0),
"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6,1.0),
"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6,1.0),
"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8,45000.0),
"DAI":("0x6B175474E89094C44Da98b954EedeAC495271d0F",18,1.0),
"LINK":("0x514910771AF9Ca656af840dff83E8264EcF986CA",18,7.7),
"UNI":("0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984",18,4.3),
"AAVE":("0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9",18,92.0),
"wstETH":("0x7f39c581f595B53c5cb19bD0b3f8dA6c935E2Ca0",18,1200.0),
"rETH":("0xae78736Cd615f374D3085123A210448E74Fc6393",18,1300.0),
"ARB":("0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1",18,0.10),
"PEPE":("0x6982508145454Ce325dDbE47a25d4ec3d2311933",18,0.0),
}
# ABI encoders via web3
QUOTER_ABI=[{"name":"quoteExactInputSingle","type":"function","stateMutability":"nonpayable","inputs":[{"name":"params","type":"tuple","components":[{"name":"tokenIn","type":"address"},{"name":"tokenOut","type":"address"},{"name":"amountIn","type":"uint256"},{"name":"fee","type":"uint24"},{"name":"sqrtPriceLimitX96","type":"uint160"}]}],"outputs":[{"name":"amountOut","type":"uint256"},{"name":"sqrtPriceX96After","type":"uint160"},{"name":"initializedTicksCrossed","type":"uint32"},{"name":"gasEstimate","type":"uint256"}]}]
ROUTER_ABI=[{"name":"getAmountsOut","type":"function","stateMutability":"view","inputs":[{"name":"amountIn","type":"uint256"},{"name":"path","type":"address[]"}],"outputs":[{"name":"amounts","type":"uint256[]"}]}]
CURVE_ABI=[{"name":"get_dy","type":"function","stateMutability":"view","inputs":[{"name":"i","type":"int128"},{"name":"j","type":"int128"},{"name":"dx","type":"uint256"}],"outputs":[{"name":"","type":"uint256"}]}]
q=w3.eth.contract(address=Web3.to_checksum_address(QUOTER),abi=QUOTER_ABI)
unir=w3.eth.contract(address=Web3.to_checksum_address(UNIR),abi=ROUTER_ABI)
sushir=w3.eth.contract(address=Web3.to_checksum_address(SUSHIR),abi=ROUTER_ABI)
curve=w3.eth.contract(address=Web3.to_checksum_address(CURVE3),abi=CURVE_ABI)
def hexaddr(a): return a.lower()

async def rpc_batch(session, reqs, chunk=10):
    out={}
    for i in range(0,len(reqs),chunk):
        sub=reqs[i:i+chunk]
        payload=[{"jsonrpc":"2.0","id":k,"method":"eth_call","params":[{"to":to,"data":data},"latest"]} for (k,to,data) in sub]
        for attempt in range(4):
            async with session.post(RPC,json=payload) as r:
                txt=await r.text()
            try:
                j=json.loads(txt)
            except Exception:
                print("bad resp",txt[:200]); await asyncio.sleep(1); continue
            if isinstance(j,dict):
                print("rpc err",str(j)[:200]); await asyncio.sleep(1.5); continue
            for item in j:
                if isinstance(item,dict) and "id" in item:
                    out[item["id"]]=item.get("result")
            break
        await asyncio.sleep(0.15)
    return out

async def main():
    tokens=[k for k in T if k!="PEPE"]
    # one notional: $1000
    reqs=[]; calls=[]  # (kind, ti, to, venue, fee, token)
    cid=0
    for ti in tokens:
        for to in tokens:
            if ti==to: continue
            # use approx price for token in; compute amount for $300
            amt=int(300/T[ti][2]*10**T[ti][1])
            if amt<=0: amt=10**T[ti][1]
            # V3 fee tiers
            for fee in [100,500,3000,10000]:
                data=q.functions.quoteExactInputSingle((Web3.to_checksum_address(T[ti][0]),Web3.to_checksum_address(T[to][0]),amt,fee,0))._encode_transaction_data()
                reqs.append((cid,QUOTER,data)); calls.append(("v3",ti,to,fee,None,amt)); cid+=1
            # V2 routers
            path=[Web3.to_checksum_address(T[ti][0]),Web3.to_checksum_address(T[to][0])]
            data=unir.functions.getAmountsOut(amt,path)._encode_transaction_data()
            reqs.append((cid,UNIR,data)); calls.append(("univ2",ti,to,0,None,amt)); cid+=1
            data=sushir.functions.getAmountsOut(amt,path)._encode_transaction_data()
            reqs.append((cid,SUSHIR,data)); calls.append(("sushi",ti,to,0,None,amt)); cid+=1
            # Curve 3pool only for DAI/USDC/USDT pairs
            if ti in ("DAI","USDC","USDT") and to in ("DAI","USDC","USDT"):
                idx={"DAI":0,"USDC":1,"USDT":2}
                data=curve.functions.get_dy(idx[ti],idx[to],amt)._encode_transaction_data()
                reqs.append((cid,CURVE3,data)); calls.append(("curve3",ti,to,0,None,amt)); cid+=1
    print("total calls",len(reqs))
    async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=120)) as s:
        res=await rpc_batch(s,reqs)
    edges={}
    for k,(kind,ti,to,fee,_,amt) in zip(range(len(calls)),calls):
        r=res.get(k)
        if not r or r=="0x": continue
        try:
            b=bytes.fromhex(r[2:])
            if kind=="v3":
                out=int.from_bytes(b[0:32],'big')
            elif kind in ("univ2","sushi"):
                # amounts array: offset 32, len, [0]=in,[1]=out
                out=int.from_bytes(b[64+32:64+64],'big')
            else:
                out=int.from_bytes(b[0:32],'big')
        except Exception: continue
        if out<=0: continue
        # rate out per in
        rate=(out/10**T[to][1])/(amt/10**T[ti][1])
        key=(ti,to)
        edges.setdefault(key,[]).append((rate,kind,fee,out,amt))
    # print best edge per pair
    print("=== best rate per directed pair ===")
    for ti in tokens:
        row=[]
        for to in tokens:
            if ti==to: continue
            es=edges.get((ti,to))
            if not es: continue
            best=max(es,key=lambda x:x[0])
            # only show if reasonable
            row.append(f"{to}:{best[0]:.6f}({best[1]}{best[2]})")
        print(f"{ti:>7}: "+" ".join(row))
    # find cycles length 2..4 using best edge rate
    best_edge={k:max(v,key=lambda x:x[0]) for k,v in edges.items()}
    cycles=[]
    def dfs(start,cur,path,rate,visited,maxlen):
        if len(path)>1 and cur==start:
            cycles.append((rate,list(path)))
            return
        if len(path)>=maxlen: return
        for to in tokens:
            if to==cur: continue
            if to!=start and to in visited: continue
            e=best_edge.get((cur,to))
            if not e: continue
            visited.add(to); path.append(to)
            dfs(start,to,path,rate*e[0],visited,maxlen)
            path.pop(); visited.discard(to)
    for start in ["WETH","USDT","USDC"]:
        dfs(start,start,[start],1.0,{start},4)
    cycles.sort(key=lambda x:-x[0])
    print("\n=== top cycles (using best edge rates at ~$300 notional, negative fee included in quotes) ===")
    seen=set()
    for rate,path in cycles[:25]:
        k=tuple(path)
        if k in seen: continue
        seen.add(k)
        print(f"{rate:.6f}  {' -> '.join(path)}")
    # JSON dump for refinement
    json.dump({"edges":{f"{a}->{b}":[[r,k,f,str(o),str(am)] for r,k,f,o,am in v] for (a,b),v in edges.items()}},open("/home/ubuntu/mev/data/quote_edges.json","w"),indent=1)
asyncio.run(main())
