# ricow Rust 库 API 契约（070）

> 本文件是**策略开发者与界面开发者的唯一接口依据**。ricow 自 070 起不再内置 Web UI 与
> Lua 脚本体系；界面由独立开发者链接本 API 构建。承诺：本契约面内的类型与方法在
> 语义兼容前提下演进（新增方法/字段不破坏，破坏性变更须升 minor 并在此登记）。

## 〇、crate 地图与依赖方向

```
ricow_core        基础类型(Decimal/Kline/OrderRequest/OrderFill/Position/Market/CoreError) + Exchange trait
ricow_binance     币安现货/合约适配 (impl Exchange)
ricow_strategy    契约层: Strategy / Context / StrategyResolver trait + 配置(StrategyConfig/BacktestToml)
                  + 回测上下文(BacktestContext) + 指标库(indicators_api) + 数据库(db)
ricow_strategies  内置策略库: StrategyManifest 类型 + 工厂注册表 Registry + 各策略实现
ricow_engine      引擎: 回测(backtest_runner) / 实盘与DryRun(command::Engine) / 状态持久化 / 订单护栏
ricow (bin)       CLI 壳 (run/backtest/daemon/…)；**不可被链接**，界面开发者勿依赖
```

依赖方向：`ricow_strategies → ricow_strategy ← ricow_engine`，`ricow_engine → ricow_core ← ricow_binance`。
引擎不感知具体策略：装载经 [`StrategyResolver`] 注入（进程装配见 §四.3）。

## 一、Strategy trait（策略生命周期）

定义于 `ricow_strategy::strategy`。所有方法有默认空实现；`Send + Sync`。

| 方法 | 时机 | 契约 |
|:--|:--|:--|
| `on_init(&mut self, ctx)` | 实例化后一次（`state_restore` 之后） | 读配置、`need_klines` 声明数据需求；不得下单 |
| `on_tick(&mut self, ctx) -> Vec<OrderRequest>` | 每根主时钟 bar 开盘 | 决策入口；返回订单立即提交 |
| `on_fill(&mut self, ctx, fill) -> Vec<OrderRequest>` | 每笔成交**入账后** | 事件模型：可返回订单立即派发；新成交再次触发本回调，**有界递归**（深度上限 `MAX_FILL_DECISION_DEPTH`=8，超限订单回传 `on_order_update(Cancelled)`）。勿写"成交即反手"循环 |
| `on_order_update(&mut self, ctx, update)` | 订单终态（拒/撤/过期） | 感知"没成"，防停摆 |
| `on_stop(&mut self, ctx)` | 停机/回测收尾 | 撤单平仓清理；同时实现 `has_on_stop() -> true` |
| `state_snapshot(&self) -> Vec<(String,String)>` | 成交后/停机时引擎取走落库 | 断点续接（030）；键自定，值字符串 |
| `state_restore(&mut self, items)` | `on_init` **之前** | 注回上次快照 |
| `halted(&self) -> bool` | 引擎轮询 | **Rust 策略必须实现**：爆仓(LIQ-)等致命条件置 true → 引擎派发 halted 通知并停止产单 |
| `stall_bars(&self) -> Option<u64>` | 引擎轮询 | **Rust 策略必须实现**：连续无法挂单的 tick 数 → stall 通知 |
| `take_logs(&mut self) -> Vec<String>` | 报告/详情生成时 | **take 语义**（取走并清空）；策略自检日志透出 |

> 原 Lua 约定（全局 `fatal=1` / `_RICOW_STATE`）已废除；Rust 策略以上述方法为唯一契约。

## 二、Context trait（策略运行时环境）

定义于 `ricow_strategy::context`。三端实现（回测 BacktestContext / DryRun / 实盘）语义同源。
数值一律 `rust_decimal::Decimal`。

- 行情：`price(pair)` / `orderbook(pair)` / `klines(pair)`（已收盘序列，无前视）/
  `tf_klines(pair, tf)`（高周期重采样）/ `now_utc()`
- 账户：`position(pair)` / `position_directional(pair, side)` / `balance(asset)` /
  `wallets_total()` / `pnl() -> &PnlTracker` / `equity()` 语义经 balance+position 组合
- 交易：`place_order(OrderRequest) -> CoreResult<OrderAck>` / `cancel_order(pair, id)` /
  `record_fill` / `drain_fills()`（回测撮合回读）
- 配置：`config() -> &StrategyConfig`（按名读 `params`：`get_f64/get_i64/get_str/get_bool`，
  未配置返回 0/空——**必须自带代码兜底默认**，与 manifest 一致）
- 数据声明：`need_klines(role, tf, min_bars)`（回测预热/尾窗化契约）
- 理财（现货）：`earn_balance/subscribe/redeem`（不支持端返回 None/false，策略须降级）
- 通知：`emit_event(kind, build)`（运行事件流落库，界面可订阅）
- 指标：**不在 Context 上**——用 `ricow_strategy::indicators_api`（EMA/ATR 等，ta crate）
  对 `klines`/`tf_klines` 序列计算；高周期缓存见 `tf_cache_ref`

## 三、配置模型与三层合并

- `StrategyConfig`（ricow_strategy::config）：`name/strategy_type/enabled/exchange/params/
  market/position_mode/backtest(Option<BacktestToml>)/dry_run_started_at/live_enabled`。
  `from_toml` 解析实例 TOML（`[strategy]` + `[strategy.params]`）。
- `BacktestToml` 字段：`fee_maker_bps/fee_taker_bps/fee_side/min_notional/slippage_bps/
  initial_cash/leverage/max_leverage/mmr_pct/funding_rate_8h/margin_mode`（全 Option）。
- **三层合并**（低→高）：策略 manifest `[backtest]` 默认 ← 实例 TOML / `resolve_builtin` 回填 ←
  CLI/界面单次覆盖（`BacktestParams::resolve` + `apply_backtest_overrides`）。
  合并语义 = 只填未声明键，显式值优先；`fee_side`/`min_notional` 为交易所相关项，
  实盘启动时被交易所实际值覆盖（查询失败 WARN 保留声明值）。

## 四、注册表与装载

1. `ricow_strategies::manifests() / ids() / find(id)` —— 策略目录（id 全局唯一）。
   `StrategyManifest`：`id/name/name_en/market/summary/…/params(Vec<ManifestParam>)/
   position_mode/default_leverage/backtest`；`ManifestParam`：`key/name/name_en/ty/desc/
   desc_en/default/required/options/group`（group = 表单分组，声明顺序即顺序）。
2. `ricow_engine::load_strategy(&config)`：`strategy_type == "lua"` 走 Lua（过渡期，070 后删除）；
   其余 type 查全局 resolver。
3. 进程装配（一次性，main 或界面启动处）：
   `ricow_strategy::set_resolver(&ricow_strategies::Registry);`
   界面若自带策略集，注入自己的 `impl StrategyResolver` 即可。

## 五、回测入口

```rust
let report: BacktestReport = ricow_engine::backtest_runner::run_backtest(
    config, initial_balance, &klines, &mut strategy, close_at_end,
);
```
- K 线获取：`ricow_strategy::db`（本地缓存 ricow.db）→ 缺失段 REST 补齐（`ricow_binance`）。
- `BacktestReport`：概览 A1-A7 + 成交统计（specs/backtest.md §〇 口径）+ `strategy_stats`
  （策略 `state_snapshot` 的 `stat_*` 透传）；fills/equity/params 导出四件套见 CLI `--export-dir`。
- 报告数字确定性：同数据同参数逐位可复现（订单 UUID 字段除外）。

## 六、实盘 / Dry Run

```rust
let engine = ricow_engine::Engine::new();
engine.run_live(config, exchange, ...).await   // 实盘
engine.run_dry_run(config, ...).await          // Dry Run(虚拟撮合)
```
- 实盘两步确认：`live_enabled` 门禁 + 交互短语（`ricow run --live`）；界面方须实现同等确认流。
- 断点续接：引擎在成交后/停机时取 `state_snapshot` 落 `ricow.db`（runs/state 表），
  重启时 `state_restore` 注回；界面方经 db API 或 CLI 查看。
- 并发模型：**多进程隔离**——每策略实例独立进程，daemon（supervisor, TCP 协议 `proto.rs`）
  负责监管/重启退避/日志轮转。界面方按此模型设计，不得假设共享内存。
- 事件流/通知：`emit_event` 落库可查；`notify_webhook` 等配置键由引擎出站（缺省关闭）。

## 七、错误与降级

- 统一 `ricow_core::CoreError`（Network/Api/InvalidArgument/…）；策略侧下单被拒 =
  `OrderAck::Rejected`（资金/护栏），**不抛错**，`on_order_update` 感知。
- 交易所查询失败（费率/理财/行情）：引擎吞错 + WARN 降级，策略不得假设外部调用必成功。

## 八、新增策略检查清单（DoD）

新增一个 Rust 策略 = ① `ricow_strategies` 新模块（实现 `Strategy` + 声明 `manifest()`）
② `registry.rs` 的 `BUILTIN` 加一行。**除此之外引擎/CLI/守卫/界面适配层零改动**
（有 dummy 策略编译期测试钉死）。必须做到：

- [ ] 实现 `halted/stall_bars/take_logs/has_on_stop/state_snapshot/state_restore` 语义；
- [ ] manifest id 全局唯一；market ∈ {spot, futures}；
- [ ] 参数键**不撞引擎保留键**（leverage/mmr_pct/initial_cash/notify_*/margin_mode/
      fee_side/min_notional 等，以 `ricow_strategy/tests/architecture_guard.rs` 保留名单为准）；
- [ ] 参数代码兜底默认 = manifest default（一致性单测兜底）；
- [ ] `stat_*` 导出遵循 specs/backtest.md §〇 C（策略适配义务）；
- [ ] 交易逻辑经 testnet（币安 demo）真实调用验证，禁 mock。
