import os, sys, json, time, urllib.request, urllib.parse
from web3 import Web3
from dotenv import load_dotenv
load_dotenv("/home/ubuntu/mev/.env")
API="https://aggregator-api.kyberswap.com/ethereum/api/v1"
HDR={"User-Agent":"curl/8.5.0","Content-Type":"application/json"}
T={
"WETH":("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",18,1500),
"USDT":("0xdAC17F958D2ee523a2206206994597C13D831ec7",6,1),
"USDC":("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",6,1),
"WBTC":("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",8,45000),
"DAI":("0x6B175474E89094C44Da98b954EedeAC495271d0F",18,1),
}
ERC20=[{"name":"approve","type":"function","stateMutability":"nonpayable","inputs":[{"name":"s","type":"address"},{"name":"a","type":"uint256"}],"outputs":[{"name":"","type":"bool"}]},{"name":"balanceOf","type":"function","stateMutability":"view","inputs":[{"name":"a","type":"address"}],"outputs":[{"name":"","type":"uint256"}]}]
def kyber_get(ti,to,amt):
    u=f"{API}/routes?"+urllib.parse.urlencode({"tokenIn":T[ti][0],"tokenOut":T[to][0],"amountIn":str(int(amt))})
    with urllib.request.urlopen(urllib.request.Request(u,headers=HDR),timeout=15) as r:
        return json.load(r)["data"]["routeSummary"]
def kyber_build(rs,sender,recipient,slippage=20,deadline_sec=90):
    body={"routeSummary":rs,"sender":sender,"recipient":recipient,"slippageTolerance":slippage,"deadline":int(time.time())+deadline_sec,"source":"mev-bot"}
    req=urllib.request.Request(f"{API}/route/build",data=json.dumps(body).encode(),headers=HDR,method="POST")
    with urllib.request.urlopen(req,timeout=20) as r:
        return json.load(r)["data"]
def approve_data(w3, token, spender, amount):
    return w3.eth.contract(address=Web3.to_checksum_address(token),abi=ERC20).functions.approve(Web3.to_checksum_address(spender),int(amount))._encode_transaction_data()
def build_plan(w3, abi, executor, symA, symB, amount_in, amount2, min_profit, deadline, b1, b2):
    steps=[
        {"target":Web3.to_checksum_address(T[symA][0]),"value":0,"data":approve_data(w3,T[symA][0],b1["routerAddress"],amount_in)},
        {"target":Web3.to_checksum_address(b1["routerAddress"]),"value":0,"data":b1["data"]},
        {"target":Web3.to_checksum_address(T[symB][0]),"value":0,"data":approve_data(w3,T[symB][0],b2["routerAddress"],0)},
        {"target":Web3.to_checksum_address(T[symB][0]),"value":0,"data":approve_data(w3,T[symB][0],b2["routerAddress"],amount2)},
        {"target":Web3.to_checksum_address(b2["routerAddress"]),"value":0,"data":b2["data"]},
    ]
    plan={"profitToken":Web3.to_checksum_address(T[symA][0]),"minProfit":int(min_profit),"bribeWei":0,"deadline":int(deadline),"unwrapWethForBribe":False,"steps":steps}
    c=w3.eth.contract(address=Web3.to_checksum_address(executor),abi=abi)
    return c.functions.executeMorphoFlashArb(Web3.to_checksum_address(T[symA][0]),int(amount_in),plan)
def load_abi():
    return json.load(open("/home/ubuntu/mev/contracts/out/AtomicArbExecutor.sol/AtomicArbExecutor.json"))["abi"]
if __name__=="__main__":
    rpc=sys.argv[1]; executor=sys.argv[2]
    A=sys.argv[3]; B=sys.argv[4]; notional=float(sys.argv[5]); send=(len(sys.argv)>6 and sys.argv[6]=="send")
    w3=Web3(Web3.HTTPProvider(rpc,request_kwargs={"timeout":60}))
    abi=load_abi(); wallet=Web3.to_checksum_address(os.getenv("wallet_address"))
    amt=int(notional/T[A][2]*10**T[A][1])
    rs1=kyber_get(A,B,amt); out1=int(rs1["amountOut"])
    rs2=kyber_get(B,A,out1); out2=int(rs2["amountOut"])
    profit=out2-amt; gas_est=int(rs1["gas"])+int(rs2["gas"])
    print(f"quote {A}->{B}: {amt} -> {out1} | {B}->{A}: {out1} -> {out2} | profit={profit} ({profit/amt*1e4:.2f}bps) gas~{gas_est}")
    if profit<=0: print("not profitable"); sys.exit(0)
    b1=kyber_build(rs1,executor,executor); b2=kyber_build(rs2,executor,executor)
    print("build1 out",b1["amountOut"],"gas",b1["gas"],"router",b1["routerAddress"],"len",len(b1["data"]))
    print("build2 out",b2["amountOut"],"gas",b2["gas"],"router",b2["routerAddress"],"len",len(b2["data"]))
    blk=w3.eth.block_number; deadline=blk+10
    fn=build_plan(w3,abi,executor,A,B,amt,out1,int(sys.argv[7]) if len(sys.argv)>7 else 0,deadline,b1,b2)
    tx=fn.build_transaction({"from":wallet,"gas":6_000_000,"maxFeePerGas":w3.to_wei(1,"gwei"),"maxPriorityFeePerGas":w3.to_wei(0.01,"gwei"),"nonce":w3.eth.get_transaction_count(wallet),"chainId":1})
    try:
        ret=w3.eth.call(tx,w3.eth.block_number)
        print("eth_call success, profit returned:",int.from_bytes(ret[:32],'big'))
    except Exception as e:
        print("eth_call REVERT:",str(e)[:600]); sys.exit(1)
    if send:
        pk=os.getenv("wallet_private_key"); pk=pk if pk.startswith("0x") else "0x"+pk
        signed=w3.eth.account.sign_transaction(tx,pk)
        h=w3.eth.send_raw_transaction(signed.rawTransaction)
        rc=w3.eth.wait_for_transaction_receipt(h,timeout=90)
        print("tx",h.hex(),"status",rc.status,"gasUsed",rc.gasUsed,"block",rc.blockNumber)
        tok=w3.eth.contract(address=Web3.to_checksum_address(T[A][0]),abi=ERC20)
        print("executor",A,"balance:",tok.functions.balanceOf(executor).call())
