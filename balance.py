import os, sys
from web3 import Web3

RPC = os.getenv("RPC_URL", "https://ethereum-rpc.publicnode.com")
ADDR = Web3.to_checksum_address(sys.argv[1])

USDT = "0xdAC17F958D2ee523a2206206994597C13D831ec7"  # 以太坊主网 USDT 合约
ABI = [{"name": "balanceOf", "type": "function", "stateMutability": "view",
                "inputs": [{"name": "a", "type": "address"}],
                "outputs": [{"name": "", "type": "uint256"}]}]

w3 = Web3(Web3.HTTPProvider(RPC))
print("当前区块:", w3.eth.block_number)

eth = w3.eth.get_balance(ADDR)
print("ETH :", w3.from_wei(eth, "ether"))

usdt = w3.eth.contract(address=USDT, abi=ABI).functions.balanceOf(ADDR).call()
print("USDT:", usdt / 1e6)   # USDT 是 6 位小数
