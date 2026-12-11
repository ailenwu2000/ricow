# 合约中性网格 `neutral_grid_futures` — 设计文档

> 状态: 2026-12-10 自 079 删除状态整体恢复(代码 = 删除前终版, 含 073b/074 修正)。
> 实现: `crates/ricow_strategies/src/neutral_grid.rs`。

## 一、定位

USDT-M 合约 **one-way 单向持仓**(可多可空)的币安式固定金额双向网格。启动不建仓、不预测方向,
以现价为中心上下各挂一格限价单, 靠震荡低买高卖收割; 用**配对栈 + 投资额硬封顶**把仓位钉在中性附近。
适合震荡市双向收割; 不适合极低波动(间距低于成本门槛自动停机)与单边不回头的行情(触顶后停摆只报警)。

## 二、核心机制

### 1. 网格与事件模型
- 中间价 `ref`: 启动 = 首根 bar 现价(不建仓)。
- 挂单: 买单挂 `ref − 买间距`、卖单挂 `ref + 卖间距`, 每笔数量 = `order_amount / 挂单价`(USDT 名义, 买卖统一)。
- 任一成交 → 成交价即新 `ref`, **全撤重挂两侧**(on_fill 直接返回撤单+新挂单, 不等下一根 bar)。

### 2. 间距(波动自适应)
- `间距 = max(atr_mult × ATR(atr_interval, atr_period), min_spacing_pct × 价格)`。
- 下限防低波动期手续费磨损; 负数 = 禁用下限(纯 ATR)。
- **成本门槛自检**(启动一次): 生效间距 < 4×单边费率×价格 → FATAL 停机。

### 3. 配对栈(LIFO, 073b 一笔成交语义)
- 同向成交入栈(记录币数/USDT 额/价格)。
- 栈非空时, 与栈顶**反向**的那条腿直接按栈顶 lot 量挂单:
  净多积累(栈顶买单)→ 卖单挂该 lot 币数; 净空积累(栈顶卖单)→ 买单挂该 lot USDT 额/挂单价。
- 该腿成交即弹出栈顶 —— **一笔成交同时完成收割与减仓**, 配对盈亏(含亏损配对)如实记录。
- 跳空/量差按 min 配对: lot 有剩回推栈顶, 成交有剩按成交价入栈。
- 同向积累腿用 `order_amount` 且受敞口闸门; 配对腿是减仓方向, 不受冻结限制。

### 4. 投资额封顶(冻结闸门)
- `invest_amount` = **净名义敞口上限**(已含杠杆语义, 非保证金预算)。
- 判定: `|net_qty| × ref + order_amount > invest_amount` → 冻结趋势侧(加重净敞口的一侧)挂单并报警,
  另一侧照常; 敞口回落自动解冻。保证金占用 ≈ 敞口/杠杆(10x 下 1 万投资额最多压 1000 保证金)。

### 5. 方向 flag(仅观测)
- 买 −1 / 卖 +1 连击计数, 换向重置为 ±1; LIQ-/CLOSE- 不计。
- 074 裁决后 flag **不参与间距放大**, 只作观测导出。

### 6. 风控与可观测性
- **爆仓守卫**: 引擎 `LIQ-` 强平 fill → 记 `stat_liq_pnl` → 停机不再产单(之后仍正常记账)。
  默认全仓(cross), 组合权益判定清算; 距爆仓阈值告警只提示不动作。
- **停摆监控**: 距上次成交 ≥1 天 WARN; `stat_stall_bars` 按主时钟 bar 对齐计数(实盘/回测同口径)。
- **账本核对**: `net_qty` vs 引擎真实净仓, 误差应为 0; 首次挂单前与引擎对账(实盘重启场景以引擎为真值)。
- **断点续接**: 持久化 ref/net_qty/flag/成本锚/配对栈/统计计数; 恢复后强制重挂。
- **拒单回传**: rejected → 重挂防停摆。

## 三、盈亏口径

- 已实现/未实现用**成本法**(锚定净仓加权均价 `anchor_cost`): 反向成交先按均价记已实现,
  同向加仓加权均价, 反手重置成本。
- 网格低买高卖使成本法与引擎"先平后开"口径对同一净仓成本认定不同 —— 两口径并列导出
  (`stat_realized_cost` / `stat_realized_engine`), 引擎口径为报告主账。
- 资金费 = 残差法(现金变化 − 引擎已实现 + 引擎费用), 与引擎 `funding_net` 逐分一致。

## 四、参数清单(manifest)

| 组 | 键 | 默认 | 说明 |
|---|---|---|---|
| 基础配置 | `pair` | 必填 | 合约对(如 SOLUSDT) |
| 基础配置 | `interval` | 1h | 主时钟(回测建议 1m 提升撮合粒度) |
| 资金与杠杆 | `invest_amount` | 1000 | 净名义敞口上限(USDT, 含杠杆语义) |
| 资金与杠杆 | `order_amount` | 100 | 每格交易金额(USDT 名义, 买卖统一) |
| 网格间距 | `atr_mult` | 1.5 | 间距 = atr_mult × ATR |
| 网格间距 | `atr_interval` | 1h | ATR 计算周期 |
| 网格间距 | `atr_period` | 14 | ATR 回看根数 |
| 网格间距 | `min_spacing_pct` | 0.002 | 间距下限(占价格比; 负数禁用) |
| 风控 | `liq_warn_ratio` | 0.1 | 距爆仓告警阈值(只提示不动作) |

回测段: 杠杆 1~50 默认 10(`max_leverage=50`), margin_mode 默认 cross, fee_side=0.0005, min_notional=5。

## 五、统计导出

`stat_flag` / `stat_flag_max/min`、`stat_pair_count` / `stat_pair_pnl` / `stat_pair_loss_count`、
`stat_stack_len` / `stat_stack_depth_max`、`stat_freeze_count` / `stat_freeze_side`、
`stat_exposure_max`、`stat_net_pos_final`、`stat_ledger_diff_pos`(应为 0)、
`stat_realized_cost` / `stat_realized_engine`、`stat_funding_est`、`stat_liq_pnl` / `stat_liq_dist_min`、
`stat_stall_bars`。

## 六、已知边界

- 单边急涨/急跌触投资额上限后网格停摆(只报警不追单)—— 设计行为, 非缺陷。
- 极端跳空下配对按 min 量成交, 栈与净仓出现设计内的量差残差。
- cross 下单侧爆仓价无定义(pos_liq 显示 "-"), 策略侧该告警通道自动静默。
