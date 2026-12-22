# 目标地址 `0x1D042c727D3F0b228a7438378e531773d1D8E353` 与链上 MEV 行为分析

> 核查时间：2026-12-22，链上快照区块 `26,682,561`（Ethereum Mainnet），数据源为公开 JSON-RPC `https://ethereum-rpc.publicnode.com`。
> 说明：DeBank 网页为前端渲染且有反爬/风控，直接抓取页面拿不到持仓与交易明细；以下是直接读链上状态 + 对其实际调用的套利合约做交易/字节码分析得到的事实，并与 [analysis_0x5738.md](analysis_0x5738.md) 的逆向结果互相印证。

## 1. 地址本身

| 项目 | 链上实测值 |
| --- | --- |
| 类型 | EOA（`eth_getCode` 为空，无合约代码） |
| ETH 余额 | `0.9988636560084024 ETH` |
| Nonce | `22,592` |
| 结论 | 高频操作钱包/费用钱包类账户，本身不部署合约 |

## 2. 关联的套利执行合约

该地址所在集群实际使用的执行合约是 `0x5738C66F84532b084F682086283DF098172d9329`（详见 `analysis_0x5738.md`）：

- 合约字节码 6,960 bytes，余额恒为 `0 ETH`（资金不留在合约里）；
- 采用 **Proxy → DELEGATECALL 实现合约** `0xd09bc19ffbcff8d8566a0a3b185369d11fbf0d52`（13,043 bytes）；
- 最近 500 个区块（约 100 分钟）：
  - 产生 14 条日志、10 笔独立交易；
  - 调用方来自 7 个不同 EOA（`0x1716...`、`0x67bb...`、`0x8e31...`、`0x523e...`、`0x6cd3...`、`0x0297...`、`0x6950...`）；
  - 入口选择器只有 `0x7cfa3c2d` 与 `0x672decb4`；
  - `0x1D042c...` 不在最近 500 个区块的调用方列表中（属于更早轮换/资金层地址，而不是当前高频执行 EOA）。

## 3. 他们具体怎么赚钱（还原结论）

1. **链上只做原子执行**：不押本金，靠 **Morpho Blue 零手续费闪电贷** 或 **Uniswap V4 Flash Accounting** 借出 `WETH`，在 2~4 跳之间完成跨 DEX / RFQ 套利后归还本金；合约只保留 `profitToken` 与 `minProfit`、`deadline`、`bribeWei` 校验。
2. **结算以 WETH/ETH 计价**：利润换成 WETH，需要给 Builder 付费时 `withdraw` 成 ETH 直接转给 `block.coinbase`（Coinbase 贿赂）。
3. **极省 Gas 的合约设计**：只读计划参数、执行期 `SSTORE = 0`，用 EIP-1153 `TLOAD/TSTORE` 做瞬态重入锁；交易结束只 emit 一条 `LOG0`。
4. **多 EOA 轮换提交**：15+ 个 EOA 并行向 Builder 发 Bundle，避免 nonce 冲突与单钱包被抢跑/封禁；owner 为独立的 `0x6e44...` 管理员地址。
5. **真正的护城河在链下**：实时同步池子状态、在本地算多跳最优输入、与 Titan / Beaverbuild / Flashbots 等 Builder 直连；链上合约只是最薄的执行壳。
6. **利润极薄**：抽样案例扣 Gas 前毛利约 `0.000084 ~ 0.00236 WETH`，扣 Gas 后常常只剩几美分到几美元。

## 4. 对当前 4C/8G 方案的启示

- 不要去卷主网 WETH/USDC 等顶级池子的简单三角套利（对手有专线/共置服务器和自建节点）；
- 可行切入点：**长尾 UniV2 类池子**、**L2（Base/Arbitrum）低成本环境**、**Morpho/Aave 清算 watchlist + 批量 eth_call**；
- 基础设施上把有限预算花在 **付费低延迟 HTTP/WSS RPC + 多 Relay**，而不是尝试在本机跑全节点；
- 合约上沿用对方验证过的模式：闪电贷原子执行、多 EOA 白名单、TLOAD 锁、`minProfit/deadline`、Coinbase 贿赂、执行期零 SSTORE。
