# 合约做多网格（栈式对冲）策略 — 设计计划

> 状态：已按用户口径修订（等比间距：向上 ×(1+p)、向下 ÷(1+p) / 对冲卖价必须高于栈顶成本）
> 目标：新增内置 Rust 策略 `stack_long_grid_futures`
> 范围：只新增 `ricow_strategies` 一个模块 + 注册表一行；引擎/CLI/接口层零改动。

---

## 一、目标

USDT-M 合约只做多网格：可选启动价触发市价建仓 N 格并拆成 N 条入栈（LIFO）；每次成交后以成交价为中间价，上方挂对冲卖单（对栈顶那一条，卖价必须高于栈顶买入价）、下方挂一格买入单（均为 maker）；栈空即结束。可选「盈利留仓」，每格对冲只卖回本金额，涨幅留作多头持仓、永不卖出。

---

## 二、规则

- **启动价格**（`start_price`）：`0` = 不设置，立即市价建仓；`>0` 时严格 `price < start_price` 才建仓，开始后不回退。
- **中间价**：最近一笔成交价。
- **价格**：
  - 对冲卖价 = `max(中间价, 栈顶买入价) × (1 + up_spacing_pct)`；保证卖价一定高于栈顶买入价，不会亏钱卖。
  - 向下买入价 = `中间价 ÷ (1 + up_spacing_pct)`（等比；买在 M/(1+p)、卖回 M 时往返收益恰为 p）。
  - Maker 夹取：卖价 `< 卖1` 取卖1；买价 `> 买1` 取买1（盘口取 `ctx.orderbook(pair)`；无盘口用公式价）。
- **订单**：仅首次建仓为市价（taker），其余全为 GTC 限价；不用 Replace、不用 GTX/post-only。
- **每格金额**（`grid_quote`）：名义 USDT，设多少买多少，不管保证金。策略初始资金 = `(initial_buy_grids + dip_buy_grids) × grid_quote`。
- **格数池（首次买入 + 下跌加仓预留）**：`initial_buy_grids` = 开始时买入的格数；`dip_buy_grids` = 额外预留用于下跌加仓的格数；总格数上限 = 两者之和。栈里每多一条（下跌买入成交）就少一格可用；每弹出一条（对冲完成）就多一格可用，可再挂新的下跌买单。下跌买单仅在 `栈深 < initial_buy_grids + dip_buy_grids` 时挂出，即使账户有余额也不多买。
- **栈**：首次建仓成交累计到订单终态后按 `initial_buy_grids` 等分 N 条入栈（每条价 = 成交量加权均价 VWAP）；下跌买单每笔成交入栈 1 条。
- **对冲数量**（栈顶）：
  - `keep_profit_position=true`（默认）：数量 = `(grid_quote − 该格已卖名义) ÷ 卖价`；该格累计卖出名义达 `grid_quote`（或剩余应卖名义 `< min_notional`）即弹栈，剩余股票转入留仓 `accum_qty`，不卖。
  - `keep_profit_position=false`：数量 = 栈顶剩余数量，卖完弹栈，利润落为 USDT。
- **成交后**：中间价 = 本次成交价；返回 `[CancelPending(pair), 新卖单, 新买单]`（旧单号先清空，旧单 Canceled 回执忽略）。
- **结束**：栈空 → `Finished`，只返回 `CancelPending`，不再产单；留仓不卖；不置 `halted`。
- **盈利留仓**：只记 `accum_qty`，价值按当前中间价现算（`accum_qty × 中间价`），不维护成本。
- **只做多**：`position_mode="one-way"`，卖单 `reduce_only=true`。
- **对账**：策略自记移动加权平均成本，`stat_realized_pnl` 按该口径与引擎已实现盈亏对账。
- **状态机**：`WaitingStart → Entering → Active → Finished`；`on_tick` 只做启动价闸门、缺失挂单补挂、拒单退避、停摆计数，主逻辑在 `on_fill`。
- **`CLOSE-` 成交**：先扣栈顶、再扣 `accum_qty`，不重挂，置 `Finished`。

---

## 三、参数

| 界面名 | key | 类型 | 默认 | 必填 | 说明 |
|:--|:--|:--|:--|:--|:--|
| 交易对 | `pair` | string | — | 是 | USDT-M 合约交易对 |
| 启动价格 | `start_price` | float | `0` | 否 | 价格低于它才开始建仓；0 = 立即开始 |
| 向上间距（%） | `up_spacing_pct` | float | `0.10` | 否 | 对冲卖价 = max(中间价, 栈顶买入价) ×(1+该值)；下跌买价 = 中间价 ÷(1+该值) |
| 每格金额（USDT） | `grid_quote` | float | `5.2` | 否 | 每格名义金额 |
| 首次买入格数 | `initial_buy_grids` | int | — | 是 | 开始建仓时买入几格；建仓金额 = 该数 × 每格金额 |
| 下跌加仓预留格数 | `dip_buy_grids` | int | — | 是 | 额外预留用于下跌加仓的格数；与首次买入合计为总格数上限 |
| 盈利留仓 | `keep_profit_position` | bool | `true` | 否 | 开：每格只卖回本金额，涨幅留作持仓且不卖；关：整格卖完 |

- 代码兜底默认与 manifest 默认一致；参数键不撞引擎保留键。
- 校验（`on_init` 非法 → `[FATAL]` + `halted=true`）：`initial_buy_grids ≥ 1`、`dip_buy_grids ≥ 0`、`grid_quote > 0`、`up_spacing_pct ∈ (0, 1)`、`start_price ≥ 0`。
- manifest：`market="futures"`、`position_mode="one-way"`、`default_leverage=1.0`，中英文齐全，`[backtest]` 段按合约默认费率与 `min_notional=5.0`。

---

## 四、实现步骤（TDD；不自动 commit）

每步先写失败测试 → 跑失败 → 最小实现 → 跑过。

1. **设计档案**：`specs/changes/082-stack-long-grid-futures/design.md` 收录本文件第二/三/五节。
2. **模块与注册**：新建 `crates/ricow_strategies/src/stack_long_grid.rs`（参数、策略结构、`manifest()`、`create()`、空壳回调）；`lib.rs` 加 `pub mod stack_long_grid;`；`registry.rs` 的 `BUILTIN` 加一行。测试 `test_manifest_params`。
3. **参数解析与校验**：读取（未配置/0 用默认）、校验与 `halted`。测试 `test_effective_params_defaults_and_validation`。
4. **栈与持久化**：`StackEntry { entry_px, qty, sold_qty, sold_notional }`、`accum_qty`、单号/序号/统计的 `state_snapshot/state_restore`（恢复时清空单号）。测试 `test_state_roundtrip`。
5. **启动价与首次建仓**：`WaitingStart → Entering`；首次市价单成交累计到终态后 N 等分入栈、`middle = VWAP`、进 `Active`。测试 `test_start_price_gate_and_initial_split`。
6. **成交重挂**：`rehang()` 返回 `[CancelPending, 卖, 买]`；卖价基准取 `max(中间价, 栈顶买入价)` 再乘 `(1+up_spacing_pct)`，买价 = 中间价 ÷ `(1+up_spacing_pct)`；两条限价做 maker 夹取；`on_fill` 按单号角色路由；部分成交只扣栈顶；每次成交更新中间价。测试 `test_sell_price_qty_and_keep_profit_residual`、`test_hedge_sell_never_below_stack_top_entry`、`test_maker_clamp_and_keep_profit_false`、`test_dip_buy_push_and_rehang`。
7. **盈利留仓与格数上限**：`keep_profit_position=true` 按每格金额卖、余量转 `accum_qty`、弹栈；剩余应卖名义 `< min_notional` 直接收格；`false` 整条卖完；下跌买单仅在 `栈深 < initial_buy_grids + dip_buy_grids` 时挂出，弹栈释放一格可再挂。测试 `test_slot_cap_blocks_dip_buy_and_pop_frees`、`test_slot_pop_frees_and_initial_does_not_refund`。
8. **结束与续接**：栈空 `Finished` + `CancelPending`；`CLOSE-` 扣栈与 `accum_qty`；`on_tick` 看门狗/退避/停摆；`state_restore` 后首 tick 重挂。测试 `test_close_at_end_clears_stack_and_accum`、`test_state_roundtrip`。
9. **统计与对账**：`on_stop` 导出 `stat_eff_*`（含 `stat_eff_keep_profit_position`）、`stat_buy_fills`、`stat_sell_fills`、`stat_hedge_count`、`stat_fees`、`stat_realized_pnl`、`stat_accum_qty`、`stat_accum_value`、`stat_stack_max`、`stat_stack_end`、`stat_stall_bars`、`stat_mid_price`；`take_logs` 取走清空。测试 `test_stats_exported`、`test_backtest_end_to_end_report`。
10. **门禁**：`cargo test -p ricow_strategies stack_long_grid`、`cargo test -p ricow_strategies --test manifest_guard`、`cargo test -p ricow_strategies registry::tests`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`、`bash scripts/ci_grep_gates.sh`；只对新模块做 `rustfmt --check`（不跑 `cargo fmt --all`）；同步 `specs/architecture.md` 内置策略清单。

---

## 五、风险与开放问题

- **盈利留仓是永续多头敞口**：每格涨幅留仓、永不卖出；网格结束后持仓保留，由用户自行处置。写入 manifest `unsuitable`。
- **5.2 USDT 贴近最小名义 5 USDT**：数量按步长取整后可能被拒；策略做挂前名义检查与退避，不自动放大资金。
- **等比间距**：上/下都按 (1+p) 比例；10 格预留覆盖约 `(1+p)^10` 倍下跌，跌满后满格不再加仓。
- **格数池**：策略初始资金 = `(initial_buy_grids + dip_buy_grids) × grid_quote`；栈深上限 = `initial_buy_grids + dip_buy_grids`，占用一格少一格、弹栈多一格可用；满格不挂下跌买单，即使账户有余额也不动用。
