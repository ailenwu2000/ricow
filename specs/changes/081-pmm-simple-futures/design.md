# 合约纯做市策略 `pmm_simple_futures` — 设计文档

> 迁移自 hummingbot V2 `pmm_simple` controller（market_making 类），仅保留合约语义。
> 实现: `crates/ricow_strategies/src/pmm_simple.rs`（新模块 + `registry.rs` BUILTIN 加一行，DoD 见 specs/strategy-api.md §八）。
> 原则: 忠于原设计——固定价差双边挂单、无指标、无方向预测、每档独立执行器带三重屏障退出。

## 一、定位

USDT-M 合约 **hedge 双向持仓**的纯做市策略：以中间价为中心，按配置的档位价差在下方挂买单、上方挂卖单，
赚取买卖价差；每笔成交形成一个独立"执行器"（executor），由止盈/止损/限时三重屏障负责退出。
适合有持续波动、价差覆盖成本的震荡市；不适合单边不回头的行情（止损连击 + 冷却导致收入趋零）
与极低波动行情（间距低于成本门槛自动拒跑）。

原策略的仓位再平衡参数（`position_rebalance_threshold_pct` / `skip_rebalance`）**不迁移，且这是忠于原版**：
实源 `market_making_controller_base.py::check_position_rebalance` 明确 "Only applies to spot trading
(not perpetual contracts)"，对 `_perpetual` 连接器直接 `return None`——它本是现货"补齐 base 币以挂卖单"的
库存供给机制，不是"保持零仓"。合约的库存回归由对称网格 + 三重屏障承担。
（2026-12-17 讨论曾考虑以"锁定网格净值"为指标新增合约版阀门，经确认原版即跳过永续，维持不迁移。）

**节奏模型**（与原文逐秒 tick 循环同构）：
- **实盘**：引擎本就按盘口帧驱动决策（每帧触发一次 on_tick，帧合并只取最新价 + 静默期心跳兜底），
  不存在 bar 时钟节流——即"逐个 tick 处理中间价"，与原设计一致。
- **回测**：主时钟 = **1s bar**。fapi K 线端点不支持 1s 周期，1s bar 由 `/fapi/v1/aggTrades`
  逐笔成交离线合成（见 §七.0）。币安 K 线/逐笔均为成交聚合口径，1s bar 的 low = 该秒最低
  **成交**价，故限价单触碰成交模型天然等价于"有成交打印到我的价位才成交"的逐笔语义，
  无需另建 tick 撮合引擎。
- 全部计时参数（刷新/冷却/限时/移动止损）以 **UTC 墙钟时间**为锚（`now_utc`），实盘精确到秒、
  回测精确到 1s bar，两端同一口径。

## 二、核心机制（与原设计逐条对应）

### 1. 报价梯（ladder）
- 中间价 `mid`: 实盘 = 盘口 (best_bid+best_ask)/2（引擎 `ctx:price` 的既有语义，盘口缺失回退最新价）；
  回测 = 当前 1s bar 现价（= 最新成交价，无前视）。**不用 markPrice**（指数法价在薄流动性 bStock 上滞后于盘口）。
  两端口径差 ≤ 半个价差（NVDA 例：book mid 123.115 vs 成交侧 123.11/123.12），远小于档位价差，对挂单定位无影响。
- 间距 = **比例 × mid**（原版 pct 唯一口径；实施期曾加的 abs 绝对间距模式已于对齐轮删除，
  实验需求用 pct 等价换算表达）。
- 买侧第 i 档挂 `mid × (1 − spread[i])`，卖侧第 i 档挂 `mid × (1 + spread[i])`；
  两侧档数 = 各自 spreads 列表长度（原 `order_levels` 语义，买卖可不对称）。
- 每档金额（USDT 名义）= `total_amount_quote × amounts_pct[i] / (Σ买权 + Σ卖权)`（原版口径：
  `total_amount_quote` 为**买卖两侧合计**，对称权重时每侧 = 合计的一半），数量 = 金额 ÷ 挂单价。
- 同一档同一时刻至多一个在途挂单（原策略每档一个 executor 的语义）。

### 2. 执行器生命周期（状态机）
每档每侧一个执行器，状态流转：

```
quoting(挂入场限价单)
  ├─ 入场成交 → holding(挂止盈限价单, 启动止损/限时/移动止损监控)
  │               ├─ 止盈成交 → done(正常收割)
  │               ├─ 触发止损 → 市价平仓 → done → cooldown(冷却计时)
  │               ├─ 触发限时 → 按退出单型平仓 → done → cooldown
  │               └─ 触发移动止损 → 市价平仓 → done → cooldown
  └─ 挂单超龄未成交 → 撤单重挂(按新 mid) → quoting
```

- 入场成交后**立即**在 on_fill 中派发止盈单（事件模型，不等下一根 bar 决策；
  回测中该限价单次 bar 生效，见 §六保真边界）。
- 止损/限时/移动止损在每次 on_tick 按 bar 区间判定，触发即市价平仓（reduce 方向，绑定所属腿）。
- **冷却仅作用于止损离场**（对齐轮修正，源码依据：原版 `get_levels_to_execute` 的占档条件是
  `is_active or (close_type == STOP_LOSS and now − close_timestamp < cooldown_time)`）：
  止盈 / 限时 / 移动止损离场后该档立即回 quoting 重挂。

### 3. 逐单维护（`executor_refresh_time`，对齐轮重写）
原版按执行器独立生命周期管理：只撤"超龄未成交的入场单"，**已持仓档的止盈单挂出后不动**。
实现改用引擎的**原子换单原语**（`OrderAction::Replace`，撤旧单号+下新单一次往返；币安合约
WS listReplace；回测/Dry Run 已补同语义撮合）：
- quoting 档**墙钟年龄** ≥ 刷新周期 → 仅该档 Replace 撤旧重挂（按当前 mid）；未超龄档不撤不动
  （保队列优先级，消灭全撤重铺模式的 1s 空窗与追价重锚）。
- 入场成交回执 → **完全成交**才转 holding 挂止盈单（对齐原版 `open_order.is_filled` 门槛）；实盘
  部分成交期间保留入场余单在途、不撤不铺、不挂 TP（回测 touch=全量成交，逐位不变）。
- 屏障触发 → 仅撤该档止盈单（Replace 载体）+ 市价平仓。
- 止盈/限时/移动止损离场 → 立即回 quoting（下一 tick 重挂）；止损离场 → 冷却后再挂。
- **产单预算**：每决策 tick 最多 80 张（引擎固定工程护栏 100 单/秒），预算内买卖交替扫描，
  超出顺延——防整梯（可达 200 档）同秒到期触发拒单风暴；首铺锚点按档位号错相（stagger）。
- **拒单退避**：连续拒单 ≥5 次后重挂类动作指数退避（5s~300s 封顶），屏障平仓不受影响。

### 4. 退出屏障参数
- `take_profit`: 止盈幅度（相对入场成交价）。`take_profit_order_type=LIMIT`（默认）→ 入场成交即挂
  maker 止盈限价单（买腿 entry×(1+tp)、卖腿 entry×(1−tp)）；`=MARKET` → 改为每次决策判定浮盈达标即市价平仓（taker）。
- `stop_loss`: 价格相对入场成交价逆行 sl → 市价平仓，taker 计费率（0 = 禁用）。
- `time_limit`: 持仓墙钟时长 ≥ 限时 → **市价**平仓（taker）。
- `trailing_stop`（可选，默认关闭）: 浮盈达激活阈值后启动，从峰值回撤 trail_delta → 市价平仓。
- **平仓入账时机**: 屏障触发只置 CLOSING 并出市价单；盈亏、账本扣减与**屏障计数**均在
  **平仓成交回执**按实际 fill_price/fill_size 入账（原因随档位持久化，拒单回退再触发不重复计数；
  冷却窗口同样锚在回执时刻）。CLOSING 在途期间旧止盈单成交照常入账、仅状态迁移避让。
  收割统计（per-executor 成本）与引擎已实现（腿均价成本）在期末有持仓时存在口径分配差，
  数量账本逐分一致为准。

### 5. 持仓与资金
- hedge 双向持仓：买侧执行器全部作用于 long 腿（买开/卖平 long），卖侧执行器全部作用于 short 腿（卖开/买平 short），
  两腿独立记账、互不串扰——这是选 hedge 而非 one-way 的原因：one-way 净仓下反向执行器的平仓单
  会先冲抵另一侧执行器的开仓，逐档配对账本失真（原策略同样默认 HEDGE 示例配置）。
- 全仓(cross)默认：多空腿 UPNL 互抵，做市双边成交天然近似对冲。
- 资金占用由 `total_amount_quote` 与档位权重封顶（单侧全部挂出 = 该侧名义合计 ≤ total_amount_quote），
  原策略无额外库存闸门，不新增。

## 三、风控与可观测性（ricow 框架义务，非原策略内容）

- **爆仓守卫**: 识别引擎 `LIQ-` 强平 fill → **按 fill 指示的腿单独清零**（组合清算可能仅平浮亏侧或逐腿多条 fill）→ 记 `stat_liq_pnl` → `halted=true` 停机不再产单，之后照常记账。
  实盘补强: 交易所强平成交不带本策略前缀、被引擎 is_owned 过滤后不回传 → on_tick 增加**背离兜底**
  （自记账本 > 引擎仓位 = 存在未回传的仓位移除 → 同口径记 liq 并停机）。兜底仅在首建对账完成后
  启用，防重启/续接首 tick 把停机期间的正常成交误判为强平。
- **订单标签**: `pmm-{role}-{leg}-{level}`（role ∈ e/t/c），字符集限字母数字+'-'（币安 clientOrderId 约束）；
  平仓单标签带档位号保证同批次唯一。
- **成本门槛自检**（启动一次）: 最小档间距 < 4×单边费率 → FATAL 拒跑（做市负毛利无意义）。
- **停摆监控**: 连续 ≥1 天无任何挂单在途 → WARN，导出 `stat_stall_bars`（主时钟 bar 对齐口径）。
- **账本核对**: 策略自记两腿数量 vs 引擎 `pos_size(long/short)`，期末误差应为 0，导出 `stat_ledger_diff_long/short`。
- **断点续接**: 持久化全部执行器状态（档位/状态/入场价量/峰值/冷却与计时锚）+ 累计统计；
  恢复后置 built=false，首个 tick 走**引擎真值对账**（同步两腿 + 全撤重铺）；遗留 CLOSING 档
  回退 HOLDING（其平仓单已随重启失效，由屏障再判定重平）。
- **拒单回传**: rejected/cancelled → 该档回 quoting 下轮重挂，防停摆。

## 四、参数清单（manifest）

| 组 | 键 | 类型 | 默认 | 说明 |
|---|---|---|---|---|
| 基础配置 | `pair` | string | 必填 | 合约对（如 SOLUSDT） |
| 基础配置 | `interval` | string | 1s | 主时钟（做市策略，回测固定用 1s；实盘决策按盘口帧驱动，此值仅装配 K 线通道） |
| 报价梯 | `total_amount_quote` | f64 | 1000 | **买卖两侧合计**部署名义（USDT，原版口径），按权重切到全部档位 |
| 报价梯 | `buy_spreads` | string | 0.01,0.02 | 买侧各档距 mid 比例，逗号分隔（原版默认两档 1%/2%） |
| 报价梯 | `sell_spreads` | string | 0.001 | 卖侧各档距 mid 比例，逗号分隔 |
| 报价梯 | `buy_amounts_pct` | string | 1 | 买侧各档金额权重，逗号分隔，归一化使用 |
| 报价梯 | `sell_amounts_pct` | string | 1 | 卖侧各档金额权重，逗号分隔 |
| 刷新与冷却 | `executor_refresh_time` | i64 | 300 | 入场挂单超龄仅该档撤旧重挂（秒，UTC 墙钟计时；原版默认 300） |
| 刷新与冷却 | `cooldown_time` | i64 | 15 | **止损**离场后该档再挂前的等待（秒；其余离场不冷却） |
| 退出屏障 | `take_profit` | f64 | 0.02 | 止盈幅度（相对入场成交价；原版默认 2%） |
| 退出屏障 | `stop_loss` | f64 | 0.03 | 止损幅度（原版默认 3%；0 = 禁用止损） |
| 退出屏障 | `time_limit` | i64 | 2700 | 持仓限时秒数（0 = 禁用） |
| 退出屏障 | `take_profit_order_type` | enum | LIMIT | 止盈单型：LIMIT=maker 挂单 / MARKET=决策判定市价平（仅作用于止盈） |
| 退出屏障 | `trailing_stop_enabled` | bool | false | 移动止损开关 |
| 退出屏障 | `trailing_activation` | f64 | 0.001 | 浮盈激活阈值 |
| 退出屏障 | `trailing_delta` | f64 | 0.0005 | 峰值回撤触发幅度 |

回测段 `[backtest]`: 杠杆 1~10 默认 1（原示例口径，做市靠双边对冲不靠杠杆），margin_mode 默认 cross，
fee_side=0.0002（maker 主导），min_notional=5。

## 五、统计导出（stat_*）

`stat_executors_opened` / `stat_tp_count` / `stat_sl_count` / `stat_timeout_count` / `stat_trail_count`、
`stat_refresh_count`（入场单挂/重挂次数，逐单口径）、`stat_quote_captured`（逐执行器已实现盈亏合计，含费）、
`stat_active_executors` / `stat_active_orders`、`stat_inventory_long/short`（期末两腿名义）、
`stat_liq_pnl`、`stat_stall_bars`、`stat_ledger_diff_long/short`、`stat_funding_est`（残差法）。

## 六、保真边界（与原文行为的已知差异，如实声明）

1. **决策节奏**: 实盘按盘口帧驱动（帧合并，≈10Hz，不低于原策略秒级 tick）；回测按 1s bar 决策，
   计时精度 ≤ 1 秒。两端同一套 UTC 墙钟计时锚。
2. **回测成交模型**: 1s K 线 OHLC 由成交聚合，"bar 触碰即成交"等价于"有成交打印到挂单价才成交"，
   与逐笔语义一致。两个无法消除的残余缺口（逐笔数据同样解决不了前者）：
   - **队列优先级不建模**：成交打印到价位 ≠ 本方挂单排在队首，回测成交率偏乐观；
   - **秒内次序不可分辨**：同一秒内 TP/SL 触发的先后无法还原。
   另有保守项：on_fill 派发的止盈限价单受"次 bar 生效"约束（= 次秒，影响可忽略）；跳空 bar 止损按开盘价成交（引擎既有语义）。
3. **hedge 固定**: 原策略支持 ONEWAY/HEDGE 两模式；本实现只做 hedge（§二.5 的记账理由），不暴露开关。
4. **裁剪项**: 现货再平衡（原版对永续本就跳过，见 §一）、外部价格源、`spread_multiplier`（原版恒 1）、
   order optimization（原 v2 pmm_simple 本就没有）均不迁移。
5. **time_limit 计时锚**: 原版从执行器**创建**（挂单）起算，本实现从**入场成交**起算——差值 ≤ 一个
   刷新周期，且成交口径逻辑上更准确，保留。
6. **杠杆默认 1**（原示例 20）: 资金安全裁量，声明为有意偏差。
7. **部分成交余量**（已对齐）: 入场单完全成交后才转 holding 挂 TP、才纳入止损/移动止损监控；
   部分成交期间保留入场余单在途（不撤不铺），与原版 `is_filled` 门槛一致。回测 touch=全量成交，
   逐位不变。残余微差：部分成交期间原版仍监控 `time_limit`，本实现该档暂不查限时（边缘，回测无影响）。
8. **产单预算与错相**: 引擎 100 单/秒工程护栏决定的实现层节流（§二.3），非原策略概念，属框架义务扩展。
9. **退出屏障盈亏口径**（已对齐）: 止损/移动止损/市价止盈按 **net_pnl_pct**（毛价差 − 入场费/持仓名义）
   判定，与原版一致；fee=0 的交易对自动退化为毛价差，非写死 0 费。LIMIT 止盈为价格目标
   （entry×(1+tp)），与原版同口径。

## 七、实施与验收

0. **引擎侧前置项**（本策略唯一超出"模块+注册表一行"DoD 的改动，属 CLI 数据通道、非撮合逻辑）：
   `crates/ricow/src/commands/backtest.rs` 的 interval 白名单与 bar 时长换算增加 `1s`
   （db 缓存键为字符串天然兼容；撮合循环零改动）。
   **实施期实测修正**：fapi K 线端点不支持 1s 周期（-1120 Invalid interval），逐笔数据源为
   `/fapi/v1/aggTrades` 且时间检索仅开放**最近 2 天**（-4166）→ 1s bar 由 aggTrades 离线合成
   写入 db 缓存（`interval='1s'`），无成交秒补平 bar（OHLC=最近成交价, vol=0；平 bar 仅在价格
   越过挂单价时触发成交，与"该秒无成交打印"语义一致）；回测窗口受此约束最长 2 天（本次 1 天）。
1. 新模块实现 `Strategy` trait（`on_init/on_tick/on_fill/on_order_update/on_stop/state_snapshot/state_restore/halted/stall_bars/take_logs`）+ `manifest()`。
2. `registry.rs` BUILTIN 注册；README/README_zh/website/specs 现行文档同步（此前注册表为空）。
3. 单元测试: 档位定价与金额切分、执行器状态机全路径（TP/SL/限时/移动止损/刷新/冷却）、
   列表参数解析与校验、manifest 默认值=代码兜底一致性、账本恒等式（每笔成交后两腿自记 vs 引擎）。
4. 回测验收: **窗口 1~3 天、`--interval 1s`**（受 aggTrades 近 2 天检索限制，本次实跑 1 天 =
   86400 根；账本交叉核对误差 < 0.01；拉数脚本 `/tmp/pmm_ticks.py` 为一次性中间工具，产物入库
   ricow.db klines 表）。按 specs/backtest.md §〇 回测规范 v1 出全量报告
   （概览 A1-A7 + 成交统计 + 四件套导出）；
   对照组: 关闭全部屏障（纯挂单刷新）验证收割来源为价差而非屏障。
5. 实盘前: 币安 demo testnet 真实调用验证下单/撤单/双腿记账（连接币安前按网络纪律通知用户）。
