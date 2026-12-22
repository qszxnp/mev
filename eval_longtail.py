import os, json, math, time
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
w3=Web3(Web3.HTTPProvider(os.getenv("RPC_HTTP_URL"),request_kwargs={"timeout":30}))
WETH="0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
UNIV2F=Web3.to_checksum_address("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f")
SUSHIF=Web3.to_checksum_address("0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac")
ABI=[{"name":"getPair","type":"function","stateMutability":"view","inputs":[{"name":"a","type":"address"},{"name":"b","type":"address"}],"outputs":[{"name":"","type":"address"}]}]
PABI=[{"name":"getReserves","type":"function","stateMutability":"view","inputs":[],"outputs":[{"name":"r0","type":"uint112"},{"name":"r1","type":"uint112"},{"name":"ts","type":"uint32"}]},{"name":"token0","type":"function","stateMutability":"view","inputs":[],"outputs":[{"name":"","type":"address"}]}]
tl=json.load(open("data/uniswap_tokenlist_mainnet.json"))
by_sym={t["symbol"].lower():(t["address"],t["decimals"]) for t in tl}
syms="ANKR DPI 1INCH MATIC SHIB FARM LUSD SNX METIS COTI IMX BAND RARI".split()
eth_usd=1500.0
def out_amt(x,rin,rout,fee=30):
    return rout*x*(10000-fee)//(rin*10000 + x*(10000-fee))
def optimal(rin_a,rout_a,rin_b,rout_b,fee_a=30,fee_b=30):
    a=(10000-fee_a)/10000; b=(10000-fee_b)/10000
    u,v,s,t=float(rin_a),float(rout_a),float(rin_b),float(rout_b)
    K=math.sqrt(a*t*b*s/(u*v))
    if K<=1: return 0,0
    y=(K*v-s)/(K+b)
    if y<=0 or y>=v: return 0,0
    x=y*u/(a*(v-y))
    xi=int(x); best=(0,0)
    for xx in range(max(1,xi-5),xi+6):
        yy=out_amt(xx,rin_a,rout_a,fee_a); zz=out_amt(yy,rin_b,rout_b,fee_b)
        if zz-xx>best[0]: best=(zz-xx,xx)
    return best
for sym in syms:
    if sym.lower() not in by_sym: print(sym,"not in list"); continue
    addr,dec=by_sym[sym.lower()]
    A=Web3.to_checksum_address(addr); W=Web3.to_checksum_address(WETH)
    info={}
    for name,fac in [("uni",UNIV2F),("sushi",SUSHIF)]:
        f=w3.eth.contract(address=fac,abi=ABI)
        try:
            p=f.functions.getPair(A,W).call()
            if int(p,16)==0: continue
            pc=w3.eth.contract(address=p,abi=PABI)
            r0,r1,_=pc.functions.getReserves().call(); t0=pc.functions.token0().call()
            if t0.lower()==WETH.lower(): wres,tres=r0,r1
            else: wres,tres=r1,r0
            info[name]=(p,wres,tres)
        except Exception as e: pass
    if len(info)<2:
        print(sym,"missing pair",info.keys()); continue
    (p1,w1,t1),(p2,w2,t2)=info["uni"],info["sushi"]
    # direction: buy token on cheaper venue (price = w/t smaller), sell on other
    if w1/t1 < w2/t2:
        buy,sell=(w1,t1), (w2,t2)
    else:
        buy,sell=(w2,t2), (w1,t1)
    # buy pool: WETH in -> token out (w_buy -> t_buy); sell pool: token in -> WETH out (t_sell -> w_sell)
    profit_weth, x_weth = optimal(buy[0],buy[1],sell[1],sell[0])
    # also reverse direction
    profit2, x2 = optimal(sell[0],sell[1],buy[1],buy[0])
    if profit2>profit_weth: profit_weth,x_weth,dirn=profit2,x2,"reverse"
    else: dirn="forward"
    print(f"{sym:>8} uni_w={w1/1e18:.4f} uni_t={t1/10**dec:.2f} sushi_w={w2/1e18:.4f} sushi_t={t2/10**dec:.2f} | {dirn} bestProfit={profit_weth/1e18:.6f} WETH (${profit_weth/1e18*eth_usd:.4f}) inWETH={x_weth/1e18:.4f}")
