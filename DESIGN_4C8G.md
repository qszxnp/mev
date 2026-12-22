# 4C / 8G 无全节点 MEV 套利方案设计

本方案面向你的机器：**4 核 CPU / 8GB 内存 / 无自建以太坊全节点**，目标是做 **原子套利（DEX 跨池） + 清算（Morpho Blue / Aave V3）** 的 solo searcher。

---

## 1. 总体原则

1. **本地只做轻计算，重状态查询外包给低延迟 RPC**
   - 4C/8G 不跑 geth/erigon/reth，也不长期维护 revm 本地状态；
   - 本地 Rust 进程负责：批量 `eth_call` 拉池子储备/仓位、纯 U256 整数最优解计算、构造 calldata、`eth_call` 模拟、签名、多 Relay 并发提交。
2. **默认影子模式（DRY_RUN=true）**
   - 先长期只读运行，验证信号、延迟和命中率，再考虑小额实盘；
   - 任何真实签名/发送前必须通过 `eth_call` 预演与 `minProfit` 校验。
3. **链上执行器极薄、零本金常驻**
   - 套利用 Morpho Blue 0 费率闪电贷；
   - 清算用 Morpho 原生回调或 Morpho 闪电贷 + Aave 清算；
   - 合约不存执行状态，`TLOAD/TSTORE` 重入锁，`executors` 多 EOA 白名单，`paused` 熔断，`deadline + minProfit + bribeWei`。

---

## 2. 架构

```text
                  ┌─────────────────────────────────────────────┐
                  │        付费低延迟 RPC (HTTP + WSS)          │
                  │  Alchemy / QuickNode / Chainstack / DRPC    │
                  │  主备双节点，失败自动切换                    │
                  └───────────────┬─────────────────────────────┘
                                  │ batch eth_call / eth_getLogs / baseFee
                                  ▼
┌────────────────────────────────────────────────────────────────────┐
│                     4C8G 本机 Rust 进程 (mev-bot)                   │
│                                                                    │
│  [arb_bot]                                                         │
│   新块轮询(1s) → batch getReserves → U256 精确最优输入              │
│   → 扣除 gas + min_keep + bribe → 构造 executeMorphoFlashArb       │
│   → eth_call 模拟 → 本地签名 → 多 Relay 并发 eth_sendBundle          │
│                                                                    │
│  [liquidation_bot]                                                 │
│   watchlist(日志/Subgraph 维护) → batch 查 Aave HF / Morpho 仓位    │
│   → 计算 LIF/可清算规模 → Kyber 报价 → 构造清算 calldata            │
│   → eth_call 模拟 → Bundle                                         │
│                                                                    │
│  [mev_share] 只读监听私有订单流 hint（可选，用于发现新机会）         │
└────────────────────────────────────────────────────────────────────┘
                                  │ signed bundle
                                  ▼
        Flashbots Relay / Titan / Beaverbuild / bloXroute / rsync
                     (多 Relay 同时发送，谁打包算谁)
                                  │
                                  ▼
                    链上执行器合约 (AtomicArbExecutor / LiquidationExecutor)
                    - onlyExecutor 多 EOA 白名单
                    - EIP-1153 瞬态重入锁
                    - Morpho Blue 0 费闪电贷
                    - block.coinbase 贿赂
                    - deadline + minProfit + paused
```

---

## 3. 为什么 4C/8G 足够，以及瓶颈在哪

| 资源 | 占用估算 | 说明 |
| --- | --- | --- |
| CPU | < 0.5 核（常驻峰值 1 核） | 每块 ~几十次 U256 运算 + JSON 解析；批量化后毫秒级 |
| 内存 | ~30–80 MB | Rust release + watchlist/token cache，无需本地状态库 |
| 磁盘 | < 100 MB | 日志/缓存；不需要区块数据 |
| 网络 | 每块 2–4 次 HTTP 请求 | 批量 `eth_call` 把几十上百个调用塞进 1 个 HTTP batch |

**真正的瓶颈不是本机算力，而是：**

1. **RPC 延迟与稳定性**：必须换成付费低延迟节点（主备），公共 RPC 只适合开发与只读观察；
2. **新块到达速度**：优先用提供 WSS `newHeads` 的节点；当前实现以 1s 轮询 `eth_blockNumber` 作为无 WSS 依赖的保底方案；
3. **竞争**：主网头部池子由专业团队把持，solo 应从长尾池、L2、清算 watchlist 入手；
4. **模拟准确性**：`eth_call` 基于 `latest` 状态，竞争交易会导致目标块状态变化；要留足利润缓冲并设置 `minProfit`。

---

## 4. 策略优先级（建议按顺序推进）

### 阶段 A：L2 长尾 UniV2 类跨池套利（最适合起步）
- 链：Base / Arbitrum（Gas 极低，失败成本小）；
- 池：UniV2 分叉 / Sushi / 长尾 token 的小池子；
- 本仓库已实现：`arb-bot` 支持按链上 `token0()` 自动对齐储备顺序、U256 最优输入、扣除 gas/bribe、`eth_call` 模拟、多 Relay dry-run；
- 注意把 `PAIRS` 替换为 L2 地址，并同步修改 `.env` 的 `CHAIN_ID`、RPC、合约地址与执行器合约部署。

### 阶段 B：Morpho Blue / Aave V3 清算（收益上限更高）
- 维护 **借款人 watchlist**：
  - 日志增量发现（当前实现 `discover_from_logs` 已修复为按时间顺序保留最近 600 条）；
  - 历史回填建议用 Morpho/Aave Subgraph 或分批 `eth_getLogs`（公共 RPC 对区块范围有限制，付费节点可放宽）；
- 每块用 batch `eth_call` 查询 `getUserAccountData`（Aave）与 `position/market/oracle.price`（Morpho），计算 HF、LIF、预计可没收抵押品；
- 只对 HF < 1（或接近 1）的仓位做 Kyber/链上 Quoter 报价，模拟通过后发 Bundle；
- 非 WETH 利润币种：合约用预存的 ETH 余额支付 Coinbase 贿赂（`unwrapWethForBribe=false`），当前 `liq-bot` 已按 ETH/USD 换算并受合约 ETH 余额上限约束。

### 阶段 C：主网长尾池 / MEV-Share 监听
- 主网长尾 UniV2 仍可跑 `arb-bot`，但需付费 RPC + 多 Relay，预期利润薄、竞争激烈；
- `mev-share` 仅作只读信号发现，不要盲目跟单；严禁做三明治攻击，只做原子套利与清算。

---

## 5. 基础设施与配置清单

### 5.1 RPC
- 选择支持 **HTTP batch + WSS + debug/trace（可选）** 的付费节点；
- 配置 `RPC_HTTP_URL` / `RPC_WSS_URL`；
- 公共节点仅用于 `DRY_RUN` 研究和 fork 演练。

### 5.2 Relay
- `.env` 中配置 `RELAY_URLS`（逗号分隔），`bundle.rs` 会并发提交到所有 Relay；
- 常见入口：Flashbots Relay、Titan Builder、Beaverbuild、bloXroute 等（以各平台最新官方地址为准）；
- 用 `FLASHBOTS_AUTH_KEY` 做请求签名（仅需一个无资金的鉴权 key）。

### 5.3 合约部署与权限
1. 用 Foundry 在测试网或本地 fork 部署 `AtomicArbExecutor` / `LiquidationExecutor`（构造参数：Morpho、WETH、Aave Pool）；
2. 用离线/硬件钱包作为 **owner**，执行 `setExecutor(EOA, true)` 把交易 EOA 加入白名单；
3. 为 `LiquidationExecutor` 调用 `setRouterApproved(KyberRouter, true)` 等白名单路由；
4. 主网自动买入/套利不需要合约本金；清算贿赂需要给合约预存极少量 ETH（或让利润为 WETH 时自动 unwrap 支付）；
5. 第一次实盘前 `setPaused(true)` 演练，确认 emergency stop 生效。

### 5.4 密钥与风控
- `EXECUTOR_PRIVATE_KEY` 只放在本机 `.env`（权限 600），绝不上传/不进 Git/不发聊天；
- 热钱包只放够 Gas 的极小额 ETH（例如 0.05–0.2 ETH），用完即补；
- 每个 EOA 独立 nonce；需要多 EOA 并发可复制多把 key，配置 `EXECUTOR_ADDRESS` 对应白名单；
- `MAX_GAS_PRICE_GWEI` 防极端 Gas 时被反撸；
- 合约 `minProfit` 必须覆盖 `gas + bribe + 最小保留利润`；`deadline = targetBlock` 防止过期 Bundle 被恶意延迟打包。

---

## 6. 本地模拟与上线流程

1. **Dry-run 观察（1–2 周）**：
   ```bash
   ./mev-bot arb-bot --interval 1
   ./mev-bot liq-bot --check-near --max-quotes 6 --interval 12
   ```
   记录：机会出现频率、预估毛利、`eth_call` 成功率、RPC 延迟。
2. **本地 Fork 回放**：
   ```bash
   anvil --fork-url <付费节点> --fork-block-number <区块>
   # 部署合约、写入 executors、用 cast 回放具体区块状态
   ```
3. **测试网/L2 小额实盘**：先用 Base Sepolia / Arbitrum Sepolia 或 L2 极小额度验证签名、Bundle、Coinbase 贿赂流程。
4. **主网极小额度**：`DRY_RUN=false`，只开一个机会类型、一个池子、一个 EOA，确认链上盈亏与 Gas 账单。
5. **逐步扩展**：增加池子 / 借款人 watchlist / 多 EOA / 多 Relay，监控告警与自动暂停。

---

## 7. 当前代码已落实的改进

- 新增 `arb-bot`：端到端跨池套利（新块检测 → 精确最优输入 → 费用/贿赂拆分 → `eth_call` 模拟 → 多 Relay Bundle，默认 `DRY_RUN=true`）；
- 修复代币顺序依赖：启动时用链上 `token0()` 自动判断 UniV2/Sushi 储备方向；
- RPC：请求重试、batch 错误日志、支持指定 block tag、`baseFee` / 余额查询；
- Bundle：多 Relay 并发提交；
- 清算：
  - 修复 watchlist 使用 `BTreeSet` 导致按字典序随机淘汰、丢失活跃借款人的 bug；
  - 用币种 USD 价格 + ETH/USD 正确换算非 WETH 利润与 Gas；
  - 按 `seizedAssets` 精确清算，避免 Kyber 报价金额与回调实际没收数量不一致；
  - 非 WETH 利润由合约预存 ETH 支付贿赂（带余额上限），WETH 利润按比例拆 `bribe + minProfit`；
- 合约安全：
  - `AtomicArbExecutor` 强制 `loanToken == profitToken`，WETH 贿赂不得超过本笔利润，禁止对非 WETH 利润走 `unwrapWethForBribe`；
  - `LiquidationExecutor` 同样限制贿赂不得侵蚀合约原有 WETH；
  - Foundry 测试扩展到 12 个用例全部通过，Rust 单元测试 10 个全部通过。

---

## 8. 现实预期与风险提示

- 主网简单套利机会稀缺且瞬间被专业机器人吃掉，**不要指望 4C/8G + 公共 RPC 稳定盈利**；
- 清算竞争同样激烈，优势在于 watchlist 质量、RPC 延迟、是否提前模拟和贿赂比例；
- 所有交易都可能因竞争/状态变化失败，Bundle 失败本身通常不花 Gas，但一旦上链回滚会损失 Gas；`eth_call` 预演和 `minProfit` 是最后防线；
- 本方案只做 **原子套利 + 清算**，不做三明治/抢跑等伤害普通用户的策略。
