# 轻量级 MEV 套利研究与监控脚手架（4C / 8G 无全节点版）

本项目针对 **不自建以太坊全节点、借力外部低延迟 RPC + 私有订单流** 的 solo searcher 学习与开发场景搭建。

> **安全铁律：**
> - 默认 `DRY_RUN=true`，所有监控脚本均为 **只读 / 影子模式**，不发送任何链上交易。
> - **切勿将真实钱包私钥发送给任何 AI 对话、网页或提交到 Git。** `.env`、`.key`、`keystore/` 已在 `.gitignore` 中忽略。
> - 上主网前，请先在 **Anvil 本地 Fork** 或测试网完整演练；如需实盘，仅使用你自己本机管理的极小额专用热钱包。

---

## 目录结构

```text
/home/ubuntu/mev/
├── analysis_0x5738.md                 # 链上目标合约 0x5738C66F... 逆向与交易还原报告
├── contract_0x5738_bytecode.hex       # 0x5738 原始字节码快照
├── impl_0xd09b_bytecode.hex           # 其 DELEGATECALL 实现合约 0xd09b 字节码快照
├── push4_selectors.json               # 提取的 PUSH4 函数选择器
├── .env.example / .env                # 配置模板与本地配置（默认 DRY_RUN=true）
├── requirements.txt                   # Python 依赖（aiohttp, python-dotenv, eth-account）
├── contracts/
│   ├── foundry.toml                   # Solc 0.8.28 + Cancun (EIP-1153) 配置
│   ├── src/AtomicArbExecutor.sol      # 原子套利执行器骨架（Morpho 闪电贷 + TLOAD/TSTORE + Coinbase 贿赂）
│   ├── src/LiquidationExecutor.sol    # Morpho Blue 原生回调清算 + Aave V3 闪电贷清算执行器
│   ├── script/DeployLiquidation.s.sol # Foundry 部署脚本（配合 keystore/硬件钱包使用）
│   └── test/                          # Foundry 单元测试（10/10 通过）
└── bot-rs/                            # Rust 版 MEV 套利与清算引擎（推荐，DRY_RUN 默认 true）
    ├── Cargo.toml                     # tokio + reqwest(rustls) + alloy-primitives/sol-types/consensus
    └── src/
        ├── main.rs                    # CLI 入口（pool-monitor / arb-bot / mev-share / liq-monitor / liq-bot）
        ├── config.rs                  # 读取 .env（强制 DRY_RUN 默认 true）
        ├── abi.rs                     # sol! 宏合约 ABI（AtomicArbExecutor / LiquidationExecutor / Morpho / Aave / UniV2）
        ├── math.rs                    # 纯 U256 整数恒定乘积最优套利 & Morpho Blue LIF 数学（含单元测试）
        ├── rpc.rs                     # 异步 JSON-RPC 批量客户端（带重试、block tag、base fee/余额查询）
        ├── bundle.rs                  # Flashbots eth_sendBundle + EIP-1559 签名客户端（支持多 Relay，默认 dry-run）
        ├── pool_monitor.rs            # UniV2 vs SushiSwap 跨池价差与最优套利利润监控（只读）
        ├── arb_bot.rs                 # 端到端跨池原子套利（最优输入→eth_call 模拟→Bundle，DRY_RUN 默认）
        ├── mev_share.rs               # Flashbots MEV-Share 实时 SSE 订单流监听（只读）
        ├── liquidation_monitor.rs     # Aave V3 / Morpho Blue 清算监控（只读，含 RPC 回退容错）
        └── liquidation_bot.rs         # Morpho Blue 端到端清算执行器（监控→报价→模拟→Bundle）
└── bot/                               # 旧版 Python 原型（保留作对照，默认只读）
```

---

## 快速使用（Rust 主力版）

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /home/ubuntu/mev/bot-rs
# 运行单元测试 & 编译 release 二进制
cargo test && cargo build --release
```

### 0. 运行 Aave V3 / Morpho Blue 清算监控与端到端 dry-run
```bash
cd /home/ubuntu/mev
# 监控 Aave V3 + Morpho Blue 风险仓位
./bot-rs/target/release/mev-bot liq-monitor --once
# 端到端 Morpho Blue（监控 + KyberSwap 实时退出路径与净利测算，默认 DRY_RUN=true）
./bot-rs/target/release/mev-bot liq-bot --once --check-near --max-quotes 6
```
输出会列出接近或跌破 `HF = 1.0` 的借款仓位、负债/抵押品规模、Morpho Blue 精确 LIF 清算奖励（以及 Aave V3 按保守 4.5%–10% 奖励区间估算），并统计最近区块真实发生的清算次数。

### 1. 运行只读 DEX 跨池价差与最优套利监控
```bash
cd /home/ubuntu/mev
./bot-rs/target/release/mev-bot pool-monitor --once
# 持续轮询（默认每 12 秒一次）
./bot-rs/target/release/mev-bot pool-monitor --interval 12
```
你可以编辑 `bot-rs/src/pool_monitor.rs` 中的 `PAIRS` 列表，把监测目标替换为你想研究的长尾代币对，或将 `.env` 中的 `RPC_HTTP_URL` 换成 Arbitrum / Base / Optimism / BSC 的 RPC。

### 1.1 端到端原子套利（新块轮询 → 精确最优输入 → 模拟 → 多 Relay Bundle）
```bash
cd /home/ubuntu/mev
# 默认 DRY_RUN=true：只做本地最优解 + eth_call 模拟（若配置了执行器地址），不签名不发交易
./bot-rs/target/release/mev-bot arb-bot --once
# 持续运行，每 1 秒检查一次新块（检测到新块才扫描，4C8G 资源占用极低）
./bot-rs/target/release/mev-bot arb-bot --interval 1 --min-profit-eth 0.0005 --bribe-ratio 0.5
```
- 自动通过链上 `token0()` 解析池子代币顺序，避免手写顺序错误。
- 与 `pool-monitor` 不同，`arb-bot` 会把净利润拆分为 `gas + min_keep + builder bribe`，并在 `eth_call` 预演通过后才签名提交。
- 实盘前必须在 `.env` 配置 `ARB_EXECUTOR_CONTRACT_ADDRESS` 与执行器/私钥，并把 EOA 加入合约 `executors` 白名单。
- 详细 4C/8G 无全节点方案见 [DESIGN_4C8G.md](DESIGN_4C8G.md)，目标地址分析见 [analysis_0x1D042c.md](analysis_0x1D042c.md)。

### 2. 监听 Flashbots MEV-Share 实时私有订单流
```bash
cd /home/ubuntu/mev
# 默认仅打印命中主流 DEX / 借贷协议的 hint
./bot-rs/target/release/mev-bot mev-share
# 查看全部 hint，限时 30 秒
./bot-rs/target/release/mev-bot mev-share --all --duration 30
```

### 3. 编译与测试智能合约（Foundry）
```bash
export PATH="$HOME/.foundry/bin:$PATH"
cd /home/ubuntu/mev/contracts
forge test -vv
```

### 4. 本地 Fork 主网回放 / 模拟交易（零风险）
```bash
export PATH="$HOME/.foundry/bin:$PATH"
anvil --fork-url https://ethereum-rpc.publicnode.com
```
然后在另一终端用 `cast` 查询状态或在本地测试网部署 `AtomicArbExecutor` 做完整回测，无需花费真 ETH。

---

## 从研究走向实盘前的自查清单

1. **升级节点基础设施：** 将 `.env` 中默认的公共 RPC 替换为付费低延迟 HTTP/WSS 节点（如 Alchemy / QuickNode / Chainstack 等）。
2. **明确细分方向：** 避开主网 WETH/USDC 顶级内卷池子，优先聚焦长尾池子、清算、小众 DEX、或 L2（Base/Arbitrum/Optimism）。
3. **补全本地模拟：** 在 `bundle_client.py` 真正发送 Bundle 之前，必须先用 `eth_call` 或 `revm` / `anvil` 对目标区块做完整交易模拟，确认扣除 **手续费 + Gas + Builder 贿赂** 后净利为正。
4. **严格风控：** 每次执行必须携带 `deadline = block.number` 与 `minProfit > 0`；多钱包并发时使用独立小额 executor 地址并保留 `owner` 紧急 `setPaused(true)` 权限。
5. **保密私钥：** 仅在你本人掌控的终端里编辑 `.env` 或使用硬件钱包/加密 keystore。

---

## 9. 本次实盘化实现与实测结论（2026-12-22）

### 9.1 新增代码

- `contracts/src/ArbExecutorV2.sol`：优化后的无状态原子套利执行器
  - 沿用目标合约 `0x5738C66F...` 的核心设计：Morpho Blue 0 费闪电贷、任意 `CallStep[]`、`minProfit + deadline`、直接向 `block.coinbase` 支付 Builder 贿赂、不写持久化存储；
  - 新增 `probe(...)` 只读探针：在 Morpho 闪电贷回调内执行完整套利步骤后主动 `revert ProbeResult(balance)`，通过 `eth_call` 即可零成本、零状态变更地精确测量当前区块状态下每条路径的真实成交额（可识别 RFQ/聚合器报价虚高与 leg1 对 leg2 的价格冲击）。
- `execute_arb.py`：单条 KyberSwap 跨场所循环（A→B→A）的构建、模拟、发送脚本（含限速与滑点保护）。
- `probe_hunter.py`：基于 `probe` 的持续套利猎手：
  1. 先用 KyberSwap 路由报价筛选潜在正收益循环（报价是上界）；
  2. 用 `probe` 实测 leg1 与完整两段循环在最新区块状态下的真实输出；
  3. 仅当实测净利覆盖 Gas 后，才构造 `execute()` 交易并通过 Flashbots/Titan/Beaver/rsync 私有 Bundle 提交下一区块。
- `onchain_arb_scan.py`：不依赖第三方 API 的链上精确报价扫描器（Uniswap V3 全费率档 + UniV2 + Sushi + Curve 3pool，Multicall3 批量 Quoter）。
- `scan_longtail.py`：基于 Uniswap 官方 Token List 的长尾池跨场所价差扫描（UniV2 / Sushi / V3 各费率档）。

### 9.2 已部署合约（Ethereum Mainnet）

| 合约 | 地址 | 说明 |
| --- | --- | --- |
| `AtomicArbExecutor` | `0x88F75b4ecb877A3DaD6Be5Ad7AF9f13bE48Dd3Ab` | 基础执行器（owner = 当前钱包） |
| `ArbExecutorV2` | `0x14D43152d16fBA84D3591773109b7A731667bC8D` | 带 `probe` 的优化执行器（owner = 当前钱包） |

### 9.3 实测结论（重要）

1. **主网静态价差已被专业 Bot 抹平**：在 12 个主流币种 × V3 全部费率档 / UniV2 / Sushi / Curve 3pool 的精确链上扫描中，$1k–$50k 规模下最好的循环收益率为 `0.9998`（仍亏双边手续费），没有任何可直接成交的正收益循环；
2. **长尾池同样无有效机会**：对 Uniswap 官方列表 488 个主网 Token 的 UniV2/Sushi/V3 扫描，流动性 >$500 的池子中价差均低于手续费+Gas；488 个 Token 中唯一略有价差的 ANKR/DPI 等池子，最优套利毛利仅 `$0.001` 级别；
3. **聚合器 RFQ 报价存在系统性虚高**：KyberSwap 聚合的 `*-prop`（Bebop/Goliath/Kipseli 等）报价相对实际链上成交虚高约 **3–7 bps/腿**。仅按聚合器报价计算的“正收益循环”，经 `probe` 在最新区块实测后几乎全部转为亏损（例如报价 +$1.39、实测 −$19.13）；
4. **正确用法**：必须用 `probe_hunter.py` 这类“实测后执行”流程，或接入私有订单流（MEV-Share 回跑 / RFQ 直连）并在下一区块用私有 Bundle 抢占，才可能在扣除 Gas 与 Builder 贿赂后获得正收益。`DRY_RUN` 与 `minProfit` 保护仍然有效，未发生任何亏损交易。

### 9.4 如何运行套利猎手

```bash
cd /home/ubuntu/mev
# 前台持续运行（Ctrl+C 停止）；默认无限循环，发现并实测确认机会后自动发私有 Bundle
.venv/bin/python probe_hunter.py

# 只运行 10 分钟，且要求预估净利不低于 $0.50
.venv/bin/python probe_hunter.py --duration 600 --min-net-usd 0.50
```

运行时会明确打印以下阶段：

1. `[扫描] 第 N 轮开始/结束 ...`：持续扫描套利路线组合；
2. `[发现候选机会] ... 开始链上 probe 实测验证 ...`：聚合器报价出现正收益候选；
3. `[验证结果] 实测不可行 ... 放弃` 或 `[发现机会] 链上实测确认盈利 ... 开始执行套利`：只有链上 `eth_call` probe 实测为正且覆盖 Gas 才会执行；
4. `[套利执行] eth_call 模拟通过 / 开始提交私有Bundle ...`：发送前二次模拟并提交 Flashbots/Titan/Beaver/rsync；
5. `[套利结果] ✅ 套利成功! 交易哈希=... 区块=... GasUsed=... 毛利润=...`：成功后会打印结果，并自动把执行合约中的利润提回钱包（WETH 会自动解包为 ETH）；
6. 若 Bundle 未被打包会打印 `⏳ ... 未花费Gas，重新扫描`；若回滚会打印 `❌ ... 损失Gas`。

运行日志同时保存在 `logs/arb_run.log`。**注意：该脚本是实盘程序，满足条件会自动签名发交易；请确认 `.env` 中 `wallet_private_key` 对应的是你愿意承担风险的小额专用钱包。**

---

## 10. Rust 清算套利（Morpho Blue + Aave V3）实盘版

### 10.1 已部署合约（Ethereum Mainnet）

| 合约 | 地址 | 说明 |
| --- | --- | --- |
| `LiquidationExecutor` | `0x3B526BadC96799B66Dd20824Ee3da7984AE18233` | owner = 当前钱包；已 `setRouterApproved(KyberRouterV2, true)`；预留 `0.0008 ETH` 用于非 WETH 利润时的 Builder 贿赂 |

### 10.2 主要改进

- `liquidation_monitor.rs`：
  - 所有批量查询改用 **Multicall3.aggregate3**，一轮扫描从数十秒降到数秒；
  - 日志发现支持分块（`LOG_RPC_URL` + `LOG_CHUNK_BLOCKS`），watchlist 可持续更新；
  - Morpho 清算数量改为精确复现 `repaidShares -> seizedAssets` 公式（`toAssetsDown().wMulDown(LIF).mulDivDown(1e36, price)`），避免全额清算时的舍入回滚；
  - 新增完整 **Aave V3** 候选采集：`getConfiguration` 解包 liquidationBonus / protocolFee / eMode，支持 eMode 类别奖励与精确抵押品计算（含 protocol fee 和 0.01% 安全余量）。
- `liquidation_bot.rs`：
  - 发现 `HF < 1.0` 后先构建 KyberSwap 退出 calldata，再用 `eth_call` 以 `minProfit=0` 做**零成本真实利润 probe**；只有当链上实测利润覆盖 Gas + 门槛（默认 `$0.50`）并二次模拟通过，才签名发送；
  - 同时提交 Flashbots / Titan / Buildernet 三个 Relay；
  - 成功后自动把利润币从执行合约提回钱包，WETH 自动解包为 ETH；
  - 全程打印 `[清算扫描]`、`[发现清算机会]`、`[清算模拟]`、`[清算执行]`、`[套利结果]`。
- `bundle.rs`：修正 Flashbots 鉴权签名（对 `0x` 前缀的 keccak hex 文本签名），Relay 列表更新为 Flashbots / Titan / Buildernet。

### 10.3 运行

```bash
cd /home/ubuntu/mev
./bot-rs/target/release/mev-bot liq-bot --once                # 只模拟，扫一个区块
./bot-rs/target/release/mev-bot liq-bot --once --check-near   # 给接近清算的仓位报价，检查整条链路
```

`DRY_RUN` 和 `LIQ_DRY_RUN` 都是 `false` 才会真正发交易。长期运行：

```bash
sudo cp deploy/liq-bot.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now liq-bot
journalctl -u liq-bot -f
# 切换实盘：把服务文件里两个 DRY_RUN 都改成 false，再 daemon-reload 和 restart
```

- 高风险 Morpho 仓位来自 Morpho 官方接口（`MORPHO_API_URL`，该 GraphQL 接口计划 2027-01-31 关闭），新借款人来自链上日志。
- Aave 没有类似接口，只能从日志发现程序运行期间借过款的人；`--lookback` 可以多读历史，但需要归档节点（`LOG_RPC_URL`）。
- 奖励低于 `--min-net-usd` 的小仓位每 50 个区块才查一次；每行日志末尾显示该区块用了多少次 RPC 请求，可用来估算额度。
- 只处理 Aave 预言机有报价的借款币，避免垃圾币市场的假利润。
- 利润是 WETH 时由合约直接付给 builder；其他币种用钱包的 ETH 付小费，成交后利润提回钱包。

### 10.4 同时运行 ABA 与清算程序

```bash
cd /home/ubuntu/mev
./run_both.sh      # 后台同时启动 Rust 清算套利 + Python ABA 套利猎手

tail -f logs/liq_run.log   # 查看清算套利日志
tail -f logs/arb_run.log   # 查看 ABA 套利日志
./stop_both.sh             # 停止两个程序
```

---

## 11. Rust 多跳套利 `cycle-bot`（仿 `0x5738...`）

借出一种币，经 2～4 个池子换回同一种币。使用已部署的 `AtomicArbExecutor`（`ARB_EXECUTOR_CONTRACT_ADDRESS`），不需要重新部署合约。

```bash
cd /home/ubuntu/mev/bot-rs && cargo build --release && cd ..
./bot-rs/target/release/mev-bot cycle-bot --once      # 只扫一个区块
./bot-rs/target/release/mev-bot cycle-bot             # 持续运行，是否发送由 DRY_RUN 决定
```

覆盖范围：

- 普通池子：Uniswap V2/V3/V4、SushiSwap V2/V3、PancakeSwap V2/V3、Aero Slipstream、Curve、Fluid、Metric、Bancor V2/V3。
- 固定汇率兑换：Sky PSM（USDC⇄DAI/USDS）、DAI⇄USDS、stETH⇄wstETH、sUSDS/sDAI/scrvUSD 存取、sUSDe 存入、rETH 赎回、Lido ARM。
- 起步的币：WETH、USDC、USDT、wstETH、DAI、USDS、WBTC、cbBTC、weETH、PYUSD，取决于 Morpho 当时能借多少。
- 代币：48 个主要代币两两组合，加上 Uniswap 默认列表里约 490 个小币对 WETH/USDC/USDT。
- V4 池子来自常见费率组合和 DexScreener；`DEXSCREENER_URL=off` 可关闭后者。

启动时要先查找池子，约一分钟；之后约每 6 小时重新查找一次。

- 每个区块：读取全部池子状态 → 本地闭式解初筛 → 按真实流动性或抽样报价精算 → 链上精确报价 → 模拟真实交易 → 提交私有 Bundle。
- 验证通过的机会记录在 `logs/cycle_opps.jsonl`，DRY_RUN 时也会记录，可用来评估策略。
- 常用参数：`--max-hops`、`--min-profit-eth`、`--bribe-ratio`、`--top-k`、`--tokens-file`。
- 省 RPC 额度：`--no-long-tail`（不看小币）、`--max-pools 500`、`--skip-venues metric,bancor2`（名称见启动时的“交易场所”一行）。
- 不要与 `probe_hunter.py` 或 `liq-bot` 用同一个钱包同时实盘，nonce 会冲突。
- 启动时会检查私钥、钱包地址、余额、合约白名单等；实盘模式下有问题直接退出。
- 累计 3 笔交易上链后回滚会自动停止（`--max-reverts`）。每 300 个区块打印一行 `[统计]`。
- 利润以借出的那种币留在执行合约里（`[统计]` 会列出），不会自动转回钱包；Gas 从钱包扣。
- 给 builder 的钱从利润里出；借的不是 WETH 时，会先把一部分利润换成 ETH。

长期运行用 systemd（崩溃或重启服务器后自动拉起）：

```bash
sudo cp deploy/cycle-bot.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cycle-bot
journalctl -u cycle-bot -f
# 切换实盘：把服务文件里的 DRY_RUN=true 改成 false，再 daemon-reload 和 restart
```

- 尚未支持：Ekubo、Balancer、1inch 限价单、同一跳拆单、跟随内存池里的大单。

## 12. 新 V4 hook 池套利 `hook-bot`

直接从 Uniswap V4 的建池事件里找带 hook 的新池子（不依赖代币名单），和其他池子组成循环套利。只做经过至少一个 hook 池的路线，其余部分（闪电贷、模拟、贿赂、Bundle）和 `cycle-bot` 共用，用的也是同一个 `AtomicArbExecutor`，不用重新部署合约。

```bash
cd bot-rs && cargo build --release && cd ..
# 只模拟，不发交易（不带 --live 时，即使 .env 里 DRY_RUN=false 也不会发）
./bot-rs/target/release/mev-bot hook-bot
# 实盘：.env 里 DRY_RUN=false，并且加 --live
./bot-rs/target/release/mev-bot hook-bot --live
```

- 第一次启动会读最近 3 天（`--lookback 21600`）的建池记录，存到 `logs/hook_pools.json`，之后接着读。历史记录走 `LOG_RPC_URL`，读不了时改用 `RPC_HTTP_URL`。
- 新池子刚建好时往往没有流动性，所以在建池后第 0、3、10、40、150、600 个区块各检查一次，每 1800 个区块全部重查一次。
- 每个改动兑换价格的 hook 都会先单独试报价并限制 Gas；报价可以但兑换失败的池子会停用，每次失败停用时间翻倍。
- 需要额外 `hookData` 或只允许指定地址兑换的 hook 不支持，会被自动跳过。
- 代币名后面的 `~1a2b` 是地址开头，表示不在名单里；名字谁都可以随便起。

- 经过合约中转的每一步都要求按报价足额到账，少一点就整笔回滚。否则恶意 hook 可以报价给足、成交少给，差额由合约里已有的利润补上，而最终利润检查看不出来（`cycle-bot` 同样已修）。
- 最低利润按 Gas 上限计算，hook 在链上多烧 Gas 也不会让成交的交易亏钱。

看结果：`logs/hook_windows.jsonl` 每行是一个模拟通过的机会，`blocks` 是它持续了几个区块。大多数只有 1 个区块，说明要拼速度；经常超过 5 个区块，才说明确实没人做。`logs/hook_opps.jsonl` 是逐次的模拟结果。

同一个钱包同一时间只能有一个 Rust 程序跑实盘；模拟模式可以和其他程序一起跑。
