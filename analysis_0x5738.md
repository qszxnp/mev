# 以太坊 MEV 套利合约分析报告

> 分析时间（链上快照区块）：`26,676,692`  
> 数据来源：公开以太坊 JSON-RPC (`ethereum-rpc.publicnode.com`)、Sourcify v2、OpenChain 签名库  
> 本地保存文件：
> - [contract_0x5738_bytecode.hex](file:///home/ubuntu/mev/contract_0x5738_bytecode.hex)（代理/调度合约字节码，6,960 bytes）
> - [impl_0xd09b_bytecode.hex](file:///home/ubuntu/mev/impl_0xd09b_bytecode.hex)（实现/执行合约字节码，13,043 bytes）
> - [push4_selectors.json](file:///home/ubuntu/mev/push4_selectors.json)（`0x5738` 合约全部 `PUSH4` 选择器）

---

## 1. 两个目标地址的基本身份

| 地址 | 类型 | 余额 (ETH) | Nonce | 字节码大小 | 备注 |
| --- | --- | --- | --- | --- | --- |
| `0x1D042c727D3F0b228a7438378e531773d1D8E353` | **EOA（外部账户）** | `0.997046` | `22,417` | 0 bytes | 无合约代码，是一个高频交易的外部钱包地址。在 `0x5738` 最近 5,000 个区块（约 16.6 小时）的抽样调用方中未出现。 |
| `0x5738C66F84532b084F682086283DF098172d9329` | **未开源智能合约** | `0.000000` | `1` | 6,960 bytes | 活跃的原子套利代理/调度合约（不留存闲置资金），最近 5,000 个区块产生 99 条事件日志、78 笔独立交易。 |

---

## 2. `0x5738C66F...` 的合约架构（字节码分析）

该系统采用 **双合约模块化架构**（均由 **Solidity `0.8.28`** 编译，未在 Sourcify 开源验证，全部自定义函数选择器在 OpenChain / 4byte 均无公开记录）：

```mermaid
flowchart LR
    EOAs["15+ 轮换调用方 EOA<br/>(避免 nonce 冲突)"] -->|0x7cfa3c2d / 0x672decb4| Proxy["Proxy / Dispatcher<br/>0x5738C66F...<br/>(6,960 B, solc 0.8.28)"]
    Proxy -->|DELEGATECALL slot4| Impl["Execution Engine<br/>0xd09bc19f...<br/>(13,043 B, solc 0.8.28)"]
    Impl -->|闪电贷 / 多跳兑换| Venues["Morpho Blue / UniV4<br/>UniV3 / 1inch V6 / Bancor"]
    Impl -->|COINBASE 贿赂| Builder["Block Builder<br/>(block.coinbase)"]
```

### 2.1 Proxy / 调度合约 (`0x5738C66F84532b084F682086283DF098172d9329`)
- **硬编码开发/管理员地址（EOA）：** `0x6e44c7fd93d7631328ffabb1ce5b083903147d5a`（余额约 `0.5328 ETH`，在字节码中出现 10 次）
- **关键存储槽：**
  - `slot 3` = `4`
  - `slot 4` = `0x0000000000000000000000d09bc19ffbcff8d8566a0a3b185369d11fbf0d5200`（打包存储实现合约地址 `0xd09bc19ffbcff8d8566a0a3b185369d11fbf0d52` + 1 字节状态标志位 `0x00`）
- **关键操作码：** `CALL: 2`、`STATICCALL: 3`、`DELEGATECALL: 1`、`SLOAD: 26`、`SSTORE: 10`、`SELFBALANCE: 3`
- **字节码中提取的短 Revert 标签：** `ndev`（非开发者）、`zero`（零地址/零值）、`nplan`（无效计划）、`berr`（贿赂转账失败）

### 2.2 实现/执行合约 (`0xd09bc19ffbcff8d8566a0a3b185369d11fbf0d52`)
- **字节码大小：** 13,043 bytes（同样为 `solc 0.8.28`）
- **核心设计特征：**
  1. **EIP-1153 瞬态存储（Transient Storage）：** 使用 `TLOAD`（1 次）、`TSTORE`（2 次），在交易执行期间做超低 Gas 的重入/回调校验锁，且执行过程 **`SSTORE: 0`**（不写持久化存储，极致省 Gas）。
  2. **Builder 直接贿赂（Coinbase Bribe）：** 使用 `COINBASE`（1 次）配合 `SELFBALANCE`（3 次）直接向出块者支付 ETH 小费（包含 `bribe` / `berr` 错误检查）。
  3. **WETH 结算核心：** 硬编码 `WETH` (`0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2`) 出现 18 次，利润以 WETH 回收后 `withdraw` 成 ETH 用于支付小费/保留收益。
  4. **单条 `LOG0` 摘要日志：** 每笔交易结束 emit 一条无 topic 的 32 字节 `LOG0` 事件记录。
- **字节码中提取的 Revert 标签（直接揭示风控逻辑）：**
  - `self` / `nexec` / `ndel`：调用身份与回调权限校验
  - `paused`：紧急暂停开关
  - `late`：区块高度/截止时间校验（防止过期交易上链）
  - `nbase` / `plen` / `nopath`：套利路径/基础代币/计划长度校验
  - `short` / `nrat` / `ncvt`：最低输出/汇率/利润转换不足校验
  - `bribe` / `berr`：Builder 贿赂转账校验

### 2.3 活跃入口选择器与轮换 EOA 集群
在抽样的最近 **40 笔**成功交易中：
- **高频调用选择器仅 2 个：**
  - `0x7cfa3c2d`：29 笔（72.5%，同时存在于 Proxy 与 Impl 字节码）
  - `0x672decb4`：11 笔（27.5%，仅存在于 Impl 字节码，经 Proxy `DELEGATECALL` 转发）
- **调用方 EOA 轮换：** 40 笔交易来自 **15 个不同的 EOA 地址**（典型 MEV 工程做法：多钱包并行提交 Bundle 到不同 Builder，防止 nonce 冲突阻塞）。

---

## 3. 真实链上套利交易还原（3 个典型案例）

> 注：下述利润为**合约收到的毛利润（未扣除 `block.coinbase` 贿赂和 Gas）**，Gas 成本按 `gasUsed × effectiveGasPrice` 计算。

### 案例 1：Morpho Blue 零手续费闪电贷 + 多跳套利
- **Tx Hash:** `0xc522653ff27c840c8203c435aeb134f9bb65f5dda15c2eacfda3433b1a7b5238`（Block `26,671,739`）
- **路径：**
  1. 从 **Morpho Blue** 闪电贷借出 `0.223030 WETH`
  2. `WETH` → `1,816.500596 BNT` → `43.642000 LINK` → `347.085601 USDC` → `0.223114 WETH`
  3. 归还 `0.223030 WETH` 给 Morpho Blue
- **收益与成本：**
  - 毛利：`0.000084 WETH`
  - Gas：`728,695 × 0.0664 gwei` ≈ `0.0000484 ETH`
  - **扣除 Gas 后剩余（含贿赂前）：约 `0.0000356 ETH`**（极薄利润）

### 案例 2：1inch V6 限价单/RFQ + 多跳套利
- **Tx Hash:** `0x4fbc94c9859cc879099401d13f3099f4173d86454fa983ae85207fb5bc7e2673`（Block `26,671,810`）
- **路径：**
  1. `375.492761 LINK` → `3,017.039493 USDC` → `1.923000 WETH`
  2. 在 **1inch V6** (`0x111111125421ca6dc452d289314280a0f8842a65`) 成交订单支付 `1.920639 WETH`
- **收益与成本：**
  - 毛利：`0.002361 WETH`
  - Gas：`538,091 × 0.1065 gwei` ≈ `0.0000573 ETH`
  - **扣除 Gas 后剩余（含贿赂前）：约 `0.0023037 ETH`**

### 案例 3：Uniswap V4 闪电记账（Flash Accounting）+ 分片路由套利
- **Tx Hash:** `0x0de1bbbc9576f593761758d5190ea2ade434b248e82a8951c776a0d72e2d6b2f`（Block `26,672,140`）
- **路径：**
  1. 从 **Uniswap V4 `PoolManager`** 闪电借出 `1.373281 WETH`
  2. 分片兑换为 USDC：`0.035000 WETH → 53.877600 USDC` + `1.338281 WETH → 2,060.516784 USDC`（合计 `2,114.394384 USDC`）
  3. 经两个 Uniswap V3 池：`USDC → 中间代币 → 0.045459 WBTC`
  4. 分片兑换回 WETH：`0.004208 WBTC → 0.127111 WETH` + `0.041251 WBTC → 1.246322 WETH`（合计 `1.373434 WETH`）
  5. 归还 `1.373281 WETH` 给 `UniV4.PoolManager`
- **收益与成本：**
  - 毛利：`0.000131 WETH`
  - Gas：`728,953 × 0.0993 gwei` ≈ `0.0000724 ETH`
  - **扣除 Gas 后剩余（含贿赂前）：约 `0.0000586 ETH`**

---

## 4. 关键工程启发

1. **真实 MEV 套利几乎不需要本金锁定在合约里：** 主要依赖 Morpho Blue（零费用闪电贷）和 Uniswap V4 `PoolManager`（闪电记账），合约本身常年保持 0 ETH。
2. **核心门槛在链下而非链上合约：** 链上合约只是一个极精简的原子执行器（不存状态、校验滑点、用 `TLOAD`/`TSTORE` 防重入、给 `block.coinbase` 付费）。真正的护城河是：
   - 实时池子状态同步与微秒级本地 EVM 模拟（通常用 Rust + `revm`）
   - 多 DEX（UniV2/V3/V4、Curve、Bancor、1inch 订单簿等）跨池最优分片路由算法
   - 与主流 Block Builder（Titan / Beaverbuild / Flashbots）直连提交私有 Bundle
   - 多 EOA 并发调度与竞价策略
3. **利润极薄、竞争极其激烈：** 如案例 1、3 所示，即使成功上链，扣除 Gas 后的剩余利润也只有 `0.00003 ~ 0.00006 ETH` 量级（几美分），其中大部分通常还要作为 Builder 贿赂交出。
