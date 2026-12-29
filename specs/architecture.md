# ricow 架构文档 v5.1(现状, Rust 原生策略执行工具)

> 状态: ✅ 已实施(070 重大转向落地: 策略改 Rust 原生实现, Lua/AI/Web 删除; 进度见 specs/roadmap.md)
> 职责: 本文描述**当前实际架构**(与代码逐份复核, 2026-12-07; 2026-12-27 精简: 删除已下线体系的历史叙述)。产品定位见 specs/product.md, 里程碑见 specs/roadmap.md。
> 策略/界面接口契约唯一权威见 specs/strategy-api.md(原 Lua 契约 lua-api.md 已随 070 删除); 回测口径唯一权威见 specs/backtest.md。

---

## 一、目标架构

CLI 单入口直连同一引擎与同一下单路径, 安全模型一致(confirm + 固定下单频率护栏 + Dry Run 默认); 界面由他人基于 Rust 库 API 开发(strategy-api.md), bin 不可被链接:

```
ricow CLI (clap)  ·  第三方界面(链接库 API; bin 不可被链接)
      │
      ▼
ricow_engine (headless 核心: 回测 / 实盘与 DryRun / 状态持久化 / 护栏; 装载策略经 StrategyResolver 注入)
      │                        ▲
      ▼                        │ ricow_strategies: 内置 Rust 策略 + 工厂注册表(由调用方装配注入)
ricow_strategy (契约层: Strategy/Context/StrategyResolver trait + 配置 + 回测上下文 + 指标库 + SQLite)
      │
      ▼
ricow_core: Exchange trait ─► ricow_binance
                                    └─ 美股数据源: Nasdaq 官方 API(免 key; 仅日线, 供信号轨/交易日历)
```

依赖方向: `ricow_strategies → ricow_strategy ← ricow_engine`, 无环; 引擎不依赖 ricow_strategies、不感知具体策略(进程装配: `ricow_strategy::set_resolver(&ricow_strategies::Registry)`)。

## 二、Workspace(7 crate)

| Crate | 角色 |
|:--|:--|
| ricow_core | 核心类型(Order/Position/Balance/Kline…)+ Exchange trait |
| ricow_binance | Binance 现货 REST/HMAC/WS (place_order/cancel/account) + USDT-M 公共数据源 (`FuturesDataClient`: fapi K 线 / 首档 MMR 表) + **fapi 签名交易客户端 `FuturesClient`** (下单/账户/持仓/杠杆/双向持仓, 2026-09-04 testnet 联调新增; 域名 RICOW_BN_BASE_URL / RICOW_FAPI_BASE_URL 可配 demo 测试网) |
| ricow_strategy | 契约层: `Strategy`/`Context`/`StrategyResolver` trait + 配置(`StrategyConfig`/`BacktestToml`)/ 回测上下文 / 指标(ta)/ PnL / SQLite / **固定工程护栏 `order_guard` = 下单频率 100 单·秒⁻¹ + 单笔名义 ≤ 报价资产权益×10**(两条都是固定常量不进配置面; 只拦数量级笔误不拦"策略就是要重仓"。2026-09-16 019-R5 删除原 `risk.rs` 四条静态限额与装配器; **名义上限为 057-P0-D 新增, 只在 Dry Run 与实盘装配 —— 回测无实时权益基准故不装**; 原 Lua 沙箱 `lua.rs`/`mlua`/exec 注册已于 070 整体删除) |
| ricow_strategies | ★ 070 新 crate: 内置策略库 —— `StrategyManifest` 类型 + 工厂注册表(`registry.rs` 的 `BUILTIN`: id → manifest + 构造器)+ Rust 策略实现（**当前 1 个: `pmm_simple_futures`**（`pmm_simple.rs`, 081）; 2026-12-14 旧内置全部下线）; 新增策略 = 新模块 + 注册表加一行(引擎/CLI/守卫零改动, 有 dummy 策略扩展性测试钉死) |
| ricow_engine | headless 核心: Engine 命令分发 / backtest_runner(单标的 + 组合) / loader(经全局 `StrategyResolver` 路由, 070 删 `"lua"` 分支)/ market / **美股层 `nasdaq`(Nasdaq 日线客户端) / `us_tickers`(bStock↔美股映射, 70 只快照) / `market_class`(bStock 现货池识别, 通用能力保留: 当前无内置消费者)**(原 `confirm.rs` preview 机制随 070 删除, 实盘确认走 `ctrl.rs` 内联短语) |
| ricow | 二进制 `ricow`: clap 子命令分发 + 单一配置文件读写 `commands/config_file.rs`(070 起未知段忽略 + WARN; 老配置 `[ai]`/`[ui]` 段照常解析不报错) + `strategies/catalog.rs`(注册表薄视图, 仅 id 清单)。**原 AI 助手 `ai/` 与 Web UI `web/` 模块已于 070 整体删除**(界面由他人基于库 API 开发, 契约见 strategy-api.md; bin 不可被链接) |
| ricow_web | 本地网页工作台 binary(14fb2d9): bind 127.0.0.1 + 一次性 token(启动打印链接); 页面与 `GET /api/overview`、`/api/instances`、`/api/klines` 只读本地 SQLite/台账, `POST /api/create`、`/api/control` 经 daemon 控制通道启停(实盘须逐字 `确认实盘 <名>`); 资产 `include_str!` 内嵌; 不连接交易所 |

## 三、进程模型 (008 已实施)

常驻进程管理器 `ricow daemon`(pm2 模型, 零新增依赖; 见 `specs/changes/008-platform-process-model/`):

```
ricow CLI ──本机 TCP(127.0.0.1:随机端口 + token)──▶ ricow daemon (持 N 个子进程)
                                                        │
            stdin 管道(stop 指令 / EOF) ────────────────┼──▶ ricow run <name> (stdout/err → logs/<name>.log)
            try_wait(存活) / 台账 run/<name>.json ───────┘
```

- daemon 退出即中止全部子进程; daemon 被强杀时子进程靠 stdin 管道 EOF **自愈退出**(不依赖 OS 带走子进程)
- 停机 = 向子进程 stdin 写 `stop`(跨平台一致, 不依赖信号语义); 等待上限 30s, 超时如实报错且**不静默强杀**
- 实例视图 = daemon 运行中实例 ∪ 台账(`run/<name>.json`, 含上次退出码/原因) ∪ 已部署清单(`strategies/*.toml`)
- 启动方式: `std::process`(实测 `tokio::process` 在启动器退出时会带走子进程); daemon 自后台化用 `process_group(0)`(unix) / `creation_flags(DETACHED_PROCESS|CREATE_NO_WINDOW)`(windows), 均在 `forbid(unsafe_code)` 下可用
- 不注册 OS 服务(systemd/launchd/SCM), 无开机自启(`packaging/locus@.service` 已删除)。
  **注意区分两件事**: 这里说的是"不由 OS 拉起进程"; **进程内**的崩溃自动重启是 038 P1-C 的 `[supervisor].restart_policy`(默认 `none` = 不重启, 见 §六 / §七), 由 daemon 自己按退出码决定是否重拉, **不是开机自启**
- 运行状态与数据落本地 SQLite(`ricow.db`); 日志落 `logs/<name>.log`(启动时 >10MB 轮转 `.log.1`)
- 实盘运行器已落地(011, 2026-09-13): `Engine::run_live` 与 `run_dry_run` **并列**(账户事实源与停机语义不同, 不合并); 启动装配账户快照 + 交易所过滤器 + 时钟预检 → 双流(盘口 + 用户流) → 成交回写落库 → 停机清理(停消费 → `on_stop` → 撤单兜底 → 可选平仓 → 残留复查, 幂等)
- 合约实盘已落地(012, 2026-09-13): `BnFuturesExchange` 实现 `Exchange`(REST + `fstream` WS 盘口/用户流), 引擎按 `market` 分派装配与持仓语义(one-way / hedge), 停机兜底平仓按市场传 `reduceOnly` / `positionSide`; 时钟预检按市场取数(现货/合约服务器时间不同步, 实测差 1.5~1.9s)
- 盘口流为**增量 diff**(合约与现货 `@depth` 一致): 按价格合并、`size=0` 删档, 严禁覆盖式替换(会缺档致 `price()` 为 None)

## 四、策略层(Rust, 070 起)

- 策略 = `Strategy` trait 的 Rust 实现(`ricow_strategy::strategy`): 5 回调 `on_init/on_tick/on_fill/on_order_update/on_stop`, `on_tick` / `on_fill` 返回订单 Vec; ctx 为 `&dyn Context` 只读快照。原 Lua 5.4 沙箱(mlua)已于 070 整体删除, 契约与接口面见 `specs/strategy-api.md`。
- **事件驱动决策(034, 2026-09-26)**: 成交**立即入账**后派发 `on_fill`(不受主时钟节流); `on_fill` 可返回订单, 引擎"下单 → 撮合 → on_fill"有界递归闭环(深度上限 8 + WARN, 防"成交即市价反手"病态逻辑)。三路径同语义: 回测单标的/组合走统一 `settle_orders` 辅助(成交先于决策入账的 032 时序保持不变), dry-run 走 `handle_dry_fill`(逐笔落库/通知/状态持久化后递归), 实盘 Fill 分支 on_fill 返回订单立即提交、新成交经用户流天然闭环。不返回订单的 on_fill = 旧行为, 决策等下一次 on_tick。
- **实盘静默期兜底心跳(035, 2026-09-26)**: 实盘 `on_tick` 原本仅由 quote 事件驱动, 流**未断但静默**时(低流动性/交易所节流)策略零决策、重挂无限推迟 —— 流断开已有保护(Quote(None) → StreamEnded 停机), 静默无兜底。035 在实盘主循环加固定 30s 心跳(`QUOTE_HEARTBEAT_SECS` 常量): 用**最后一次** orderbook 调 `on_tick` 并走与 Quote 分支**同一条**决策出口(`live_decision_tick`); 启动后从未收到 quote(orderbook 为空)时跳过, 不虚构行情事实(不 `tick_kline`、不计 ticks)。参照 Hummingbot 事件+轮询混合模式; 回测/dry-run 语义不变(034 D3 口径)。
- **ctx API**(Rust 方法调用): 行情 / 持仓余额 / 配置参数(config_f64 等)/ 指标(ta 模块, 基于已收盘 K 线, 无前视)/ 时间 `now()`(2026-09-11 新增, 供"每日固定时刻动作"的盘中策略)/ 收益 `earn_*`(070 新增, 仅实盘与 Dry Run, 回测调用即报错)
- **数据供给与分层纪律(030, 2026-09-24 策略/引擎分层收敛)**:
  - **分层铁律(最高约束)**: 引擎(`ricow_engine`)/ CLI(`ricow/src/commands`)/ 契约层(`ricow_strategy` 的 `context.rs`)**零策略参数名** —— 策略参数(如 `atr_interval`/`regime_ema_period`/`atr_mult`)只能由策略自己读(070 起即 `ctx.config()`); 上述各层不得出现策略参数名字面量, 由 `crates/ricow_strategy/tests/architecture_guard.rs` 机械锁死(注入即红, 反向验证通过; 070 新增"注册表加一行即可装载新策略"的 dummy 策略扩展性测试)。
  - **声明式取数**: 策略在 `on_init` 用 `ctx.need_klines(role, tf, min_bars)` 声明数据需求(`primary` = 主时钟驱动逐 bar / `aux` = 辅助周期供指标), 引擎按声明拉取/重采样供给 —— 对标 QuantConnect `AddEquity` / Freqtrade `informative_pairs`; 引擎不猜 tf、不猜根数。
  - **Time Frontier(无前视)**: 策略永远读不到当前时间点之后的数据 —— 回测由引擎逐 bar 推进 + 可见前缀裁剪, 实盘由引擎按声明预装后逐 tick 供给; 可见性由引擎单方控制, 策略无法绕过。
  - **回测/实盘对称**: 同一份策略代码在回测与实盘零改动可运行, 两路径都走「声明 → 供给 → 读」, 不允许为任一路径在引擎里硬编码。
  - **on_init 幂等约定**: 声明阶段(`on_init` 里的 `need_klines`)只依赖 config, 不依赖 balance/K 线; 回测装配会先跑一次 `on_init` 收集声明再拉数, 故 `on_init` 必须可重复调用。
- 内置策略当前含 **2 个**: `pmm_simple_futures`(合约纯做市, `ricow_strategies/src/pmm_simple.rs`, 081 迁移自 hummingbot `pmm_simple`) 与 `stack_long_grid_futures`(合约做多栈式对冲网格, `ricow_strategies/src/stack_long_grid.rs`, 082)(Rust 代码编译期进二进制, 注册表 = `crates/ricow_strategies/src/registry.rs` 的 `BUILTIN`; `crates/ricow/src/strategies/catalog.rs` 为注册表薄视图; 新增策略 = 新模块 + 注册表加一行; 策略说明文档见 `specs/strategies/`)
  - **2026-12-14 旧内置策略全部下线**: `neutral_grid_futures` / `shannon_one_way_grid_futures` / `shannon_two_way_grid_futures` / `lock_grid_futures` 因实现缺陷整体清理, 注册表清空; 070 前的 Lua 时代内置策略与 `exec.*` 执行组件一并删除(历史见 git)。
  - **内置清单的必填参数无默认值** —— 直接跑内置策略前先看该策略注册表 manifest 的 `params` schema; 缺必填会 `[FATAL]` 停机 0 成交。
- 用户策略: `<项目根>/strategies/<name>.toml`(实例配置, 机制 070 保留; `type` 填内置策略 id, 参数值写在 `[strategy.params]`)。原 Lua 源码 + `.toml` 清单的"用户自带脚本"通道已于 070 删除。
- **单一配置文件**(019 D31, R4 修订; 070 更新): `$RICOW_ROOT/ricow.toml`(权限: **Unix 0600 / Windows 无 POSIX 权限位**, 写入时尽力收紧为仅当前用户 ACL —— 对外展示口径统一取 `commands/config_file.rs::permission_summary`, 不得无条件写"0600"; 进 `.gitignore`)—— `[exchange]`(demo_key / demo_secret / binance_key / binance_secret)与 `[market]`(show_all_pairs)同文件; 该文件**即界面**(无 `ricow keyring` / `ricow setup` / 写凭据命令), 已知段内未知键硬失败, **未知顶层段(含历史遗留 `[ai]` / `[ui]` / `[[ai_key]]`)070 起忽略 + WARN**(老配置照常解析不报错)。
  **文件可写**: `commands/config_file.rs::set_values` 按行外科替换/缺键插入(**保留注释**、原子写 + 0600), 白名单 7 键(原 ai 两键随 070 删除), 白名单外一律拒绝 —— 入口是首次向导 `commands/onboard.rs`(对话内 `/keys` `/market` 入口随 AI 于 070 删除), 仍无独立"写凭据命令"。
  目录顺序: `RICOW_ROOT` env > 当前目录(含 `ricow.db`/`strategies/`)> 平台数据目录。

## 五、CLI

命令集(**以 `ricow --help` 实测为准**, 2026-12-07; 原 `create` / `new` / `approve` / `deploy` / `ai` / `agent-kit` / `web` 已于 070 删除):
`start [--demo]` / `stop [--close-all]` / **`kill [--close-all]`**(057-G4: **紧急按住全部** —— 停止所有运行中实例但 **daemon 继续活着**; 与 `Request::Shutdown` 严格区分(那个停完连 daemon 一起退)、与 `stop --close-all` 分工不同(那个平单个实例的仓, 本命令按全部实例); 串行逐个 `self.stop`, `close_all` 默认 false, 确认走逐字短语 `确认停止全部` / `确认停止全部并平仓` —— 裸 `y` 不认; `stopped == 0` **不套"已全部停止"头衔**) / `restart`(056: **先判后停** —— 调闸不过就不动现有实例, 避免被拒策略"先停掉再拒绝启动"、带未平仓敞口静默下线) / `list` / `status [name]` / `info` / `fills` / **`exposure`**(037) / **`align`**(038) / `logs` / `run [--live|--demo]` /
`backtest` / **`optimize`**(C8: 多维参数寻优) / `ticker` / `orderbook` / `pairs [--market] [--all]` / `db` / `daemon {start|stop|status|run}`; `mcp` **不做**(2026-09-15 定案)。

**裸入口**: `ricow` 不带子命令 → 打印帮助(070 起; 原 019 R4 的"直接进对话"随 AI 助手删除 —— 曾为 `commands::chat` REPL + 对话内 `/keys` `/market` 斜杠命令, 首次向导 `commands::onboard` 保留)。

> **070(2026-12-07): 内置 Web UI 与 AI 助手已整体删除**(`web/`/`ai/` 模块、`ricow web`/`ricow ai`/`agent-kit` 命令、axum/rig 依赖; 界面由他人基于库 API 开发, 契约见 `specs/strategy-api.md`)。025~052 的 Web UI / 密钥管理页 / 主题 / 图表 / 实时行情 / 策略视图拆分 / 配置断层等设计档案已清理(见 `specs/roadmap.md` 2026-12-27 注)。本地网页工作台现由独立 binary `ricow_web` 提供(见 §二)。

- ~~策略创建(002, 写操作不得一步落盘): 提交 → 编译门禁 → 沙箱回测 → preview → `ricow approve`(一次性 token) → 部署~~ —— **070 整体删除**: 策略由开发者用 Rust 编写并测试(内置于 `ricow_strategies`), 用户只做配置与运行; `create`/`new`/`approve`/`deploy` 命令、preview 机制与 `ricow_engine/src/confirm.rs` 一并下线。改运行态的写操作(实盘启动/一键全平/改交易开关)仍须交互终端逐字确认(裸 `y` 不认, stdin 非终端即拒绝; 对话渠道确认词随 AI 于 070 删除, 只剩终端单渠道)。
- 首次使用风险确认(018, product.md §十): 实盘启动前一次性确认 —— 未确认时**拒绝启动**并打印披露要点(仅供学习/无止损与选品责任/先 Dry Run + 子账号小额/不代管资金密钥)与确认方式; `--accept-risk` 确认一次后记入 `$RICOW_ROOT/risk_ack.json`(带 schema 版本, 披露实质变更可递增触发重新确认)。判定顺序: **风险确认 → Dry Run 时长门禁 → 时钟预检**(未确认时零交易所往返); Dry Run/回测不受影响
- 交易对视野(019 R4/D5): `ricow pairs [--market spot|futures] [--all]` —— 默认视野 = bStock 现货(`<base>BUSDT`, XxxB × EQUITY 白名单交叉)+ 股票永续(`<base>USDT`, TRADIFI_PERPETUAL); `--all` 见全量。免 key 公共端点, 进程内 TTL 缓存 + 输出截断并报告总数(对话内 `/market` 与 L0 工具入口随 AI 于 070 删除)
- Dry Run 虚拟本金可配(016): `params.initial_cash`(缺省 100000) —— 用小资金同口径预演, Dry Run 的权益口径才与实盘可比; 非法值报错不静默回落; 启动打印本金额
- Dry Run 起点与实盘时长门禁(002): 首次 Dry Run 启动时把 `dry_run_started_at`(ISO8601)写入策略 TOML;
  实盘启动要求 Dry Run 累计 ≥ `params.min_dry_run_hours`(默认 24 小时, 设 0 关闭), 不足则**拒绝启动**(不降级)

- 进程管理: `daemon start`(自后台化) / `daemon stop`(优雅停全部策略) / `daemon status`;
  `start|stop|restart <name>` 经 daemon 控制通道; `list|status` 为总览(daemon ∪ 台账 ∪ 部署清单), `status <name>` = 详情;
  `info <name>` 运行信息 + 成交统计; `fills [name] [--limit N]` 按 `strategy_id` 过滤; `logs <name> [-f] [--lines N]`
- 组合敞口(037 P0-C): `ricow exposure [--pair P] [--mode live|demo|dry_run] [--detail] [--limit N]` —— **只读**聚合本地库
  `positions` / `orders`, 逐 `(标的 × 模式)` 给出净头寸 / 多空合计 / 总名义(**按开仓均价估算**)/ 未终结挂单数 / 活跃策略数;
  `--detail` 下钻到"策略 × 标的 × 模式"。**只展示不拦截 · 不直连交易所(不需要密钥) · 绝不跨模式相加**; 无写路径、无新确认面。
- 实盘/回测对齐(038 P1-E): `ricow align <策略名> [--card <路径>] [--mode live|demo|dry_run] [--limit N]` —— **只读**把
  同一对照窗口内的**回测指标**(来自该策略最新一张 run card, 缺省)与**实盘成交**(来自本地库)放在一张表里, 让偏差自己暴露。
  窗口由 run card 还原(终点 = `end_ms` 缺省取 `generated_at`; 起点 = 终点 − 根数 × 周期步长, 未知周期硬报错不猜)。
  **三条诚实性硬约束**: ① 口径差异显式印出(回测是虚拟撮合; 实盘只覆盖本进程落库的成交); ② 窗口内实盘 0 笔时**直说"无从对比"**, 不给一张看起来完整的空表; ③ 期货下净现金流**不是盈亏** —— 一律叫"现金净流入"。不写库、不落盘、不连交易所、无新确认面。
- 前台调试: `ricow run <name>`(Dry Run; 进程内监听 stdin `stop` / 管道 EOF / Ctrl-C 优雅停机, 不被 daemon 管理)
- 回测: `ricow backtest --strategy <名|类型> [--pair] [--days] [--interval] [--script] [--param k=v] [--market spot|futures] [--position-mode one-way|hedge] [--fee/--fee-maker/--fee-taker/--slippage-bps/--cash/--leverage/--max-leverage/--mmr-pct/--funding-rate] [--limit-fill-penetration-bps N]`(杠杆默认上限 10x,超限须 --max-leverage 显式放宽;MMR 默认按 symbol 内置首档表, 表外 1.0%)
  - `--limit-fill-penetration-bps`(038 P1-A): 限价单**穿透**门槛, 默认 `0` = 与加这个参数之前**一字不差**(触及即成交);
    给正值后限价单要"穿过限价 N bps"才算成交 —— 这是**收紧乐观假设**的手段, 既有回测数字与断言零变化
  - 数据缺口校验(038 P1-D): 取数后按周期步长扫 `open_time` 连续性, 有缺口即**硬报错**(列前 5 处 + 如实说明"另有 N 处未列出"),
    不再拿稀疏 K 线静默回测出一份看着正常的报告
  - 数据源按市场分支: 现货走交易所 REST; 合约 (futures) 走 fapi 公共数据源 (K 线; MMR 按 symbol 内置首档表,表外回落 1.0%)
  - 直跑模式: `--strategy <内置 id>` — 经 `ricow_strategies` 注册表 manifest 回填 `market`/`position_mode`/杠杆与参数默认值(bin 侧 `commands/mod.rs::resolve_builtin`; 原 `|lua` 分支与 `resolve_builtin_script` 注入 Lua 源码已随 070 删除); 内置 id 清单见 `ricow_strategies::ids()`(2026-12-14 旧内置全部下线, 2026-12-17 起含 `pmm_simple_futures`)
  - 实例配置模式: `--strategy <name>` 命中 `strategies/<name>.toml` 加载(`type` 填内置策略 id, 参数值在 `[strategy.params]`; 原 `script_path`/内嵌 `script` 的 Lua 通道已随 070 删除)
- 启动: `ricow start <name>`(经 daemon 后台运行) / `ricow run <name>`(前台调试; 默认 Dry Run, TOML `enabled=false` 拒绝启动)
- ~~选币: `ricow scan …`~~ —— **已于 2026-09-15 删除**(020-platform-scope-trim: 选币/研究入口与"运行策略的平台"定位正交; 用户拍板删除, 不留废弃代码)

## 六、数据布局

- `RICOW_ROOT`(数据目录, 决策 D4): 显式覆盖 > 当前目录已有 `ricow.db`/`strategies/` 时沿用现状 > 平台标准目录
  (Windows `%APPDATA%\ricow` / macOS `~/Library/Application Support/ricow` / Linux `$XDG_DATA_HOME|~/.local/share`+`/ricow`)
- `RICOW_DB`(默认 `RICOW_ROOT/ricow.db`): SQLite, **共 11 张表** — `klines`(交易所 K 线缓存, **主键含 `market` 维度**隔离现货/合约)/ `fills`(成交, 含 `strategy_id`)/ `strategy_state`(策略断点续接状态)/ `pnl_snapshots`(盈亏快照)/ `previews`(写操作预览; preview 机制已于 070 删除, 表仅留在 schema)/ `us_klines`(美股 Nasdaq 日线, 信号轨与交易日历; **缓存不回源, 需手工增量补最后若干天**)/ `funding_fees`(资金费流水, `tran_id` 幂等)/ `web_sessions` + `web_messages`(025: 会话与对话流水, 外键级联删除; **Web UI 已于 070 删除, 两表仅留在 schema, 无写入方**)/ `orders` + `positions`(026: 订单与当前持仓, 各带 `mode`)
  > 表清单以 `crates/ricow_strategy/src/db.rs` 的**基线建表块**为准(共 **11 张表**; 该块内 `CREATE TABLE IF NOT EXISTS` 语句 11 条 —— 注意文件里第 12 处同名文字是**注释**, `grep -c` 会多数一条)
  > **schema 版本化(035, 2026-10-03)**: 迁移由 `PRAGMA user_version` 驱动(`SCHEMA_VERSION` 常量)。
  > `migrate()` 分两步: ① **幂等基线建表**(全新库直接建出最新结构); ② **版本迁移**(仅 `v < SCHEMA_VERSION` 时执行并推进版本号)。
  > **版本已最新时零写事务直接返回** —— 这消除了旧实现"每次 `open` 都重跑全量建表"在多连接池同库并发下的偶发 `SQLITE_BUSY`;
  > `Database::open` 另加**锁错误**(`SQLITE_BUSY=5` / `SQLITE_LOCKED=6`)线性退避重试(用 `tokio::time::sleep`, 阻塞式 sleep 会卡死 current_thread 运行时把上一池的 `close()` 收尾一起阻塞)。
  > v0 → v1: `klines` 主键加 `market`, 旧行标 `spot`, 走"建新表 → 搬数据 → 删旧表 → 改名"单事务且幂等可重入。后续"给表加列"这类演进有了正规通道。
- `RICOW_ROOT/run/`: `daemon.json`(daemon pid/端口/token, Unix 0600 / Windows 仅当前用户 ACL)/ `<name>.json`(实例台账: pid/启动时间/模式/上次退出码与原因)/ `<name>/events.jsonl`(035: 该实例的**结构化运行事件流**, 一行一事件、写完即 flush、坏行读取时跳过)/ `backtest/<ts>-<策略>-<pair>.json`(035: 回测 run card, 见 `specs/backtest.md` §六.6)
  > ⚠️ 多进程共享同一 `ricow.db` 的并发写依赖 WAL + `busy_timeout`(sqlx 默认 5s): 实测 3 进程 × 200 事务在 busy_timeout=5s 下全部成功, =0 时失败 83%(`.hermes`→已归档 `specs/research/process-model-probe-2026-09.md` §四)。**不得把 `busy_timeout` 设为 0, 也不得把数据目录放在网络盘/云同步盘**(SQLite WAL 明确不支持网络文件系统)
- `RICOW_ROOT/logs/`: `<name>.log`(策略进程 stdout/stderr 追加日志; 启动时 >10MB 轮转 `.log.1`)与 `daemon.log`
- 密钥: 单一明文配置文件 `ricow.toml`(Unix 0600 / Windows 仅当前用户 ACL; 019 D31/R4; OS Keyring 与 headless 加密文件 fallback 已于 2026-09-14 移除)
  > 段清单(`SECTION_LIST`): `[exchange]` / `[market]` / **`[supervisor]`**(038 P1-C); **070 起未知顶层段(含历史遗留 `[ai]` / `[ui]` / `[[ai_key]]` / `[[exchange_key]]`)忽略 + WARN, 不再硬拒**(已知段内未知键仍硬失败)。`schema_version` 为顶层标量。

### 数据落库与交易可见性(026, 2026-09-19; Web 端点与 AI 工具面已于 070 删除, 落库口径仍有效)

- **落库时点**(引擎侧, 与下单/回报同一处调用): `orders` 在下单提交 / 订单状态变化 / 成交回报时 `upsert_order`; `positions` 在成交后刷新持仓时 `upsert_position`; `pnl_snapshots` 在**每笔成交后**写一条(`insert_pnl_snapshot`), 永久保留。
- **本地库是唯一来源**: 展示与查询只读 `ricow.db`, 不直连交易所; `mode`(`dry_run`/`demo`/`live`)由 `fills.exchange_order_id` ⟕ `orders.exchange_order_id` 带出(`fills` 不加列; 历史缺 `orders` 行的成交如实显示"未知", 不猜)。

### 组合敞口只读视图(037, 2026-10-06)

- **只读聚合**: 算法在 `ricow_engine/src/exposure.rs::aggregate_with`(纯函数, 无 IO), 展示在 `commands/exposure.rs`。
  回答的是多策略场景下的盲区: "合起来我到底押了多少" —— 单看任一策略都正常, 合起来可能是自相对冲(白付两遍手续费)。
- **聚合键 = `(标的, 模式)`**: `dry_run` / `demo` / `live` **分开成行, 绝不相加** —— 模拟持仓混进实盘敞口会造出一个
  看似精确、实则错误的"总敞口", 那比不给数字更危险。
- **口径**: 净头寸 = Σ 带符号 `size`(多 − 空, 跨策略反向持仓相互抵消; `size` 由 `command::position_row_of` 落库时算好);
  总名义 = `Σ|头寸| × 开仓均价` —— 是**规模估算**, 本地库没有实时价; 有头寸但 `entry_price = 0` 时该行名义标 `*`
  并注脚**被低估**(不假装数字完整); **刻意不跨交易对汇总**(不同交易对报价资产未必一致, 相加无意义 —— 宁缺勿错)。
- **未终结判据单一来源** = `ricow_engine::is_open_status`(`open` / `partially_filled`) —— 挂单视图与敞口视图共用。
  此前各写一份白名单, 漂移的后果是"敞口视图说有挂单、挂单视图说没有"。
- **只展示, 不拦截**(守宪法"平台不做投资判断"): 无写路径、无新确认面、不直连交易所(因此不需要密钥, 也不会因网络问题给不出答案)。
  挂单数只覆盖传入的那段订单 —— 触到 `--limit` 时如实打印"更早的挂单可能未计入", 不把"没看到"说成"没有"。
- **已无敞口的组合不进表**(头寸全 0 且无挂单答不了"押了多少"), 但**不静默丢弃**: 如实报出漏了多少个, `--detail` 可见。

### 工程健壮性加固(038 P1, 2026-10-06)

六项**互不耦合**的加固, 共享同一条底线: **默认行为零变化**, 新能力一律"新增开关 / 新增端点 / 新增子命令"。

- **回测限价成交去乐观(P1-A)**: 此前限价单"K 线触及即全成", 是最容易被高估的一环。新增
  `limit_fill_penetration_bps`(CLI `--limit-fill-penetration-bps` / 策略 TOML `[backtest]` 段, 默认 **0** = 保持原行为),
  给正值后买单价压到 `limit × (1−bps)`、卖单抬到 `limit × (1+bps)`, 成交价仍按**原始限价**记账(穿透是门槛, 不是价格)。
  回测报告"成交笔数"之后单列 **限价单成交 N 笔(占全部成交 X%; 穿透 N bps — 乐观提示 / 已要求穿透)**, 让乐观假设自己可见。
- **数据缺口检测(P1-D)**: 见 §五 回测条目。算法在 `ricow_strategy/src/gaps.rs::find_gaps`(纯函数, 输入须按 `open_time` 升序;
  乱序可能报假缺口, 已在文档写明前提)。判定用 `delta <= step` 跳过 / `missing = round(delta/step) − 1`, 容忍毫秒级抖动。
- **下单延迟度量(P1-F)**: `ricow_engine/src/latency.rs::summarize`(纯函数, 分位数用 nearest-rank: `ceil(n × p).max(1)`,
  **不碰 `Instant`** —— 见 CI 红线 5)。实盘主循环与停机兜底平仓两处下单点计时, 收尾计入 `RunOutcome.order_latency` 并打印
  p50 / p95 / p99 / max。**只测 `place_order` 往返**(不含行情推送与策略计算, `report_line` 里写明了这一点) —— 标签比指标本身更重要。
- **崩溃自动重启(P1-C)**: `ricow.toml` 新增 `[supervisor]` 段(`restart_policy = "none"(默认) | "on-failure"` /
  `max_retries` 默认 3 / `backoff_secs` 默认 5, 线性退避 `base × N`)。**默认 `none` = 行为与加这段之前一字不差**;
  非法策略名 / 类型写错 / 读文件失败一律**硬拒并降级为不重启**(安全方向: 少做一次动作)。
  判定是纯函数 `restart_decision`(非零退出码或被杀才算异常, `retries_done < max`); 跑满 60s 视为健康、计数清零。
  **主动停机结构性不会被顶回来**: `stop_all` 先把 `children` 整体 drain, 监控循环根本看不到这些实例。
  重启走既有 `Server::start` —— 于是自动重启同样会过**启动挂单接管**(§七), 不会绕过 037 定的资金安全前置。
- **实盘/回测对齐工具(P1-E)**: 见 §五 `align` 条目。
- **顺带修掉的真 bug**: `check_keys` 的类型表漏了 `[supervisor]` 的两个整数键 —— 用户照模板写 `max_retries = 3`
  会被回一句"必须是字符串"。校验写错的后果和配置写错一样糟(都指向一个说不通的结论)。

### 实盘执行链路极速化 v4 — 主循环异步化 + WS 交易通道(2026-12-11, 代码完成 + demo client 级实测通过; 引擎级 demo 实跑与 WS↔REST A/B 待干净网络环境)

计划: `.trae/documents/realtime-market-making-engine-speed.md`。本节记录已落地的引擎改动与其时序语义差异。

- **交易主路径迁至合约 WS API**(`ricow_binance/src/ws_api.rs`, `wss://ws-fapi.binance.com/ws-fapi/v1`):
  长连接 + `session.logon` 会话认证(logon 后免逐笔签名), 请求 uuid 关联、响应 oneshot 路由, 并发多路复用;
  断线指数退避重连 + 重新 logon(复用 `ws.rs::backoff_delay`)。`FuturesClient::place_order/cancel_order` 内部
  **单一出口** WS 优先、REST 兜底, `Exchange` trait 零改动。开关 `[exchange] trade_channel = auto|ws|rest`(默认 auto,
  兼作 A/B 延迟测量开关); 建连失败 30s 退避窗口内直接走 REST, 不逐笔试连。
  **demo 环境无交易 WS API**(2026-12-11 实测, specs/testnet.md v4 探针): `ws_api_base_for` 对 demo 返回 None →
  auto 干净退化 REST; 主网 ws-fapi 协议可达性与帧结构已实测确认。
- **兜底纪律(双下单防线)**: WS 错误按「是否确定未发出」分类 —— `CoreError::Network` = 未发出 → 下单可安全退化
  REST 重发; 已发出后超时/断线 = **结果未知**(Exchange 口径)→ 下单**禁止** REST 重发, 原样上抛交 OrderRegistry
  按未知处置。撤单幂等无此约束(任何 WS 失败都可退化 REST)。logon 前请求排队(上限 128, 超限按未发出拒绝)。

- **下单不再阻塞主循环**: live 路径 `on_tick`/`on_fill` 产单 → `LiveContext::prepare_order`(本地: cid 打戳 /
  过滤器对齐 / 工程护栏, 无网络)→ `tokio::spawn` 后台提交 → 结果经 **`LiveEvent::OrderResult`** 回灌主循环统一处置
  (登记 / 落库 / 拒单回传 / 乐观持仓更新)。慢下单注入下 ticks 照常推进(量化验收项)。
- **撤单指令保持同步**(`CancelPending` → `cancel_owned_orders` 归属撤单, 只撤本实例前缀单; **禁用 cancelAll**, v4 拍板),
  结果同样走 `OrderResult` 通道统一入账。
- **ack 即时成交 → 乐观推进本地净仓**(`LiveContext::apply_ack_fill`, 复用 Dry Run 净仓算法)替代旧同步 REST
  `refresh_positions`; 用户流成交回报与 5 分钟 Reconcile 仍是权威事实源。hedge / 现货 ack 推导不出两侧仓与现金腿 →
  回退 REST 刷新(低频路径, 保正确)。
- **并发护栏**: 在途上限默认 16(策略 params `max_inflight_orders`), 超限排队、结果回灌后 drain。定位是失控护栏非交易所限流。
- **停机排空**: 主循环退出后等在途结果回灌(超时 5s)才做停机清理; 超时未回的按「结果未知」逐笔入账(与传输失败同口径),
  排队未提交的单从未发往交易所、只记数不列未知。
- **Dry Run 不异步化, 只对齐接口**: 本地撮合无网络阻塞保持同步; ack **延迟一拍**经统一回灌通道送达(时序口径:
  策略在"产单 tick 之后、下一拍决策之前"看到 ack)。回测执行时序零改动(bar 回放保持同步)。
- **订单原语(v4)**: `OrderRequest` 增 `time_in_force: Option<TimeInForce>`(GTC/IOC/FOK/GTX, None=GTC 旧数据零破坏)
  与 `replace: Option<ReplaceParams>` + `OrderAction::Replace`(拆字段保 `OrderAction` 的 `Copy`, 全仓按值比较使用)。
  换单经 `Exchange::replace_order` 默认方法(仅合约 WS `order.modify` 覆写, `cancelReplaceMode=STOP_ON_FAILURE`;
  REST 原子端点存在性待探针, **不拆撤+下两步**)。现货 GTX 如实拒绝(现货 post-only 是 LIMIT_MAKER 订单类型)。
- **回测/Dry Run 护栏**: 本地撮合只实现 GTC/Place 语义 —— 遇 `TIF≠GTC` 或 Replace **显式报错**(防静默失真),
  错误文案指回实盘/回测立项。
- **行情提速(v4)**: `Exchange::subscribe_book_ticker` 默认不支持(Err → 引擎记日志沿用盘口流), 现货/合约覆盖为
  `@bookTicker` 实时顶价流(守护重连, 每帧完整快照无需快照重建); `LiveContext` 增 `best_bid/best_ask` 直读缓存。
  **coalesce**: 主循环把行情流重泵入本地通道(避免 `now_or_never` 排空污染 select! 的 waker), 盘口帧全部合并进
  book 后每批只决策一次, bookTicker 帧只保留最新一帧。
- **TradFi 适配(v4)**: 交易对签署(≤36)与下单/对账链路复用既有实现(`inject_prefix` 已保证 36 上限);
  `parse_perp_symbol` 透传 symbol 元数据的可选 `maxLeverage`(2026-12-11 实测: exchangeInfo **无**此字段,
  上限判定走 `leverageBracket`); 启动预配置 `BnFuturesExchange::prepare` 先查 `leverageBracket` 上限,
  超限**报错绝不静默降杠杆**(上限查询失败只记日志, 交交易所拒绝兜底)。
  **下单前置**: TradFi 单须先签 `POST /fapi/v1/stock/contract` 协议(-4411, 2026-12-11 demo 实测) →
  `prepare` 启动自动签署(幂等, 失败不阻断); `commissionRate` 对 TradFi 返回 `*CommissionRate` 字段名 → 双口径兼容;
  实盘 `get_exchange_info` 放行 `TRADIFI_PERPETUAL`(否则启动被"交易所列表未含交易对"挡)。
  交易对视野: TRADIFI_PERPETUAL 已在既有 EQUITY 池口径内(默认视野可见, 不受 show_all_pairs 过滤影响)。
- **时钟根治(v4 补)**: `FuturesClient::set_clock_offset_ms` 签名 timestamp 偏移(单一出口 `add_timestamp_and_sign`);
  `Exchange::apply_clock_skew` 默认 no-op, 合约覆写。demo 模式预检基准改**主网服务器**(demo 集群时钟互差实测
  秒级且漂移, 拿它判"本机快"是误伤), 预检后另测 demo 口径 skew 注入签名偏移 —— 根治运行中间歇 -1021。
- **观测口径变更(038 P1-F 修订)**: 下单往返 = 交易所提交→ack(计时在 spawn 任务内, **不再含**本地对齐/护栏);
  本地拒单不计样本。新增**决策延迟**(行情帧到达 → on_tick 完成)P50/P99, 与下单往返分列 —— 混在一起会让提交提速被
  决策开销掩盖。

### 网络请求重试与限流(035, 2026-10-03)

- 单点定义在 `ricow_binance/src/retry.rs`(`send_with_retry` / `status_error`), 现货 / 合约 / fapi 公共数据三处客户端共用。
- **按请求语义分档**是安全红线: `Read`(K 线/行情/查询)可重试传输错误 + 429/418/408/5xx;
  `Write`(下单/撤单/改杠杆等改账户状态)**仅连接层失败**(`is_connect` = 请求确定未送达)可重试 ——
  响应超时/5xx 可能"其实已成交", 重放 = 重复下单。
- 退避 = 指数 + ±20% 抖动(默认 300ms 起、上限 8s); 429/418 优先尊重响应 `Retry-After`(仅秒形式, 上限 30s 防挂起)。
- 429/418 最终仍失败时由 `status_error` 归一为 **`CoreError::RateLimit`**(此前是**死变体**, 全仓无一处构造)。

### 运行可观测性与事件流(035, 2026-10-03)

- 结构: `ricow_strategy/src/events.rs` —— `RunEvent`(一行一 JSON)+ `EventWriter`(`create(root, name)` → `run/<name>/events.jsonl`)+ `read_events`(坏行跳过)。
- 事件种类: 实例级 `started` / `stopped`(引擎埋点); 订单级 `order_placed` / `order_rejected` / `order_canceled`(上下文埋点, Live 与 Dry Run 都有)。
- **不反压主循环**: `emit` **永不返回错误** —— 锁毒化用 `into_inner`, 写失败只提醒一次; 观测能力缺失不该阻断交易。
- 与 run card 同源(2.3): 两者都是"旁路产物", 落盘失败只 warn, 不回滚主流程。

### 错误归一(035, 2026-10-03)

- 新增 `CoreError::Db(String)`(与 `Exchange` 分开: 数据库故障不是交易所故障, 上层可按变体区分)。
- `SqlxResultExt::core()` 在存储边界把 `sqlx::Error` 一次归一到 `CoreError`; 上层不再手工 `map_err(|e| CoreError::Exchange(e.to_string()))` 猜错误种类(约 16 处已替换)。
- 长跑服务的锁毒化面(`multiframe.rs` / `web/backtest_jobs.rs`, 后者已随 070 删除)改 `lock_or_recover` —— 单点 panic 不再级联成"后续请求全失败"。

## 七、安全模型

- 写操作强制确认(070 口径): 策略创建/部署链(提交 → 编译门禁 → 沙箱回测 → preview → approve → 部署)随 Lua/AI 体系删除; 改运行态的写操作(实盘启动 / 一键全平 / 改交易开关)仍须交互终端逐字长短语确认(裸 `y` 不认)
- Dry Run 时长门禁(002): 实盘启动额外要求该策略 Dry Run 累计 ≥ `params.min_dry_run_hours`(默认 24 小时 = 覆盖三个交易时段的一个完整日周期;
  设 0 关闭)。起点由首次 Dry Run 启动写入 TOML `dry_run_started_at`(ISO8601); 不足即拒绝启动, 并给出已运行时长与解除方式。
  Dry Run / 回测 / 沙箱不受此门禁影响。
- **平台不做投资判断**(2026-09-16, 019-R5; 宪法 §安全要求已同步修订) —— 赚赔政策属于策略, 平台只做执行 + 数据 + 门禁 + 状态:
  - **已删除**: `risk.rs` 的四条静态限额规则(最大持仓 / 单日最大亏损 / 最小订单 / 最大滑点)、`RiskSettings` / `RiskEngine` 装配器、`config.rs` 的 `RiskConfig` 与 `validate_risk()`、死模块 `scheduler.rs`; 老策略 TOML 残留的 `[risk]` 段与 `risk_*` 参数被 serde 忽略(**不再生效**, 装载不报错), 不做迁移脚本。
  - 策略自管: 用只读 `ctx.net_pnl()` / `ctx.equity()` 实现止损/回撤/仓位政策(旧内置 `shannon_one_way_grid_futures` 的爆仓即停机为参考写法, 该策略已于 2026-12-14 下线); ~~平台级两级亏损熔断~~ 已于 2026-09-15 删除(020)。
  - **保留**: 固定工程护栏 `ricow_strategy::order_guard` —— 三条 `place_order` 顶部拦截两条规则, **判定顺序刻意 = 先频率后名义**(`guard_check`):
    1. **下单频率上限**: 滑动窗口 1s, 固定 100/s, 计数对全部 pair 共享, 防 bug 风暴下单被交易所限流封禁。**回测 / Dry Run / 实盘三条路径同一装配**。
    2. **单笔名义上限**(057-P0-D 新增): `NOTIONAL_LIMIT_MULTIPLE = 10`, 单笔名义 > 报价资产权益 × 10 即拒。**只拦数量级笔误**(把 1000 当 0.1、漏小数点), **不拦"策略就是要重仓"** —— 那是仓位政策 = 投资判断。权益**只取报价资产余额, 不加持仓市值**(逐仓/全仓/标记价各市场口径不同, 算不准反误拒); **取不到即放行**(没基准时拒单会把正常下单误拒, 比不拦更坏)。
    **装配差异(刻意)**: 名义上限**只在 Dry Run 与实盘生效**, 回测**不装** —— 回测没有实时权益基准, 取不到即放行。这不是漏做。
    两条都是**固定常量、不读任何配置、无配置面**。详见 `specs/changes/057-p0d-notional-guard/`。
  - 被拒请求返回 `Rejected` ack(与资金不足同形)并计入回测报告"拒单次数", 同时 `tracing::warn!(target: "order_guard")` 输出关键数值; 策略循环不中断。详见 `specs/backtest.md` §二.6。
  - > 修正记录(2026-09-12): 004 之前 RiskEngine 的唯一调用点是无消费者的 `StrategyScheduler`, 三条真实下单路径**均未过风控** —— 即四条静态规则当时实际从未生效; 已随 004 接入, 又随 2026-09-16 R5 整体删除。
- Dry Run 默认, 确认后切实盘(011 落地): 门禁**双条件** = TOML `live_enabled=true` **且** 命令行 `--live`(缺一即按 Dry Run 运行并打印原因; `ricow start` 同口径, 台账 `mode` 与实际运行器一致)
- **实盘二次分离**(019 D4/T029-T030): 双条件之外, 每次实盘启动必须在**交互终端逐字输入** `确认实盘 <策略名>`(裸 `y`/空/EOF 一律拒绝, 零副作用);
  确认只发生在父进程 CLI, daemon 协议 `Request::Start.confirmed` 缺失时**明确拒绝**(不静默降级), 子进程由 daemon 注入内部 `--live-confirmed` 不再索要 stdin。
  > **内部通道双条件(019 R4 收敛)**: 子进程认账要求 `--live-confirmed` 标志 **且** 环境变量 `RICOW_DAEMON_SPAWNED`(由 daemon spawn 时经 `cmd.env` 注入)同时成立 —— 单靠标志可被手工构造, 加环境变量后"用户自己敲命令加 flag"不成立, 只剩 daemon 派生链内部可信(`supervisor/procs.rs::DAEMON_SPAWN_ENV` / `spawned_by_daemon()`, 判定与单测在 `commands/run.rs::daemon_confirmation_accepted`)。
  实盘三判据(018 风险披露确认 → 002 Dry Run 时长门禁 → 008 时钟预检)顺序与判据**未改动**。
  > **历史**: 019 R4 / 023 的"对话渠道确认词"随 070 删除 AI 助手一并退出; 终端逐字短语是唯一确认渠道。
- **demo 运行模式**(019 T062): `ricow run|start <name> --demo` —— 真实调用币安**模拟交易(demo)**平台下单接口(无真实资金),
  因此**不适用**实盘三判据, 但仍需 demo 凭据、并按 **demo 服务器**做时钟预检; `--demo --live` 同时给直接拒绝; 台账与 CLI 文案均标注 `测试网模拟盘(demo)`。
- 实盘启动前**时钟预检**: 本机超前交易所服务器 >1000ms 或滞后 >4000ms → 拒绝启动并打印对齐步骤(币安对签名请求超前 >1s 直接拒绝, 见 `specs/testnet.md`); 取数走公共 `/api/v3/time`
- 实盘/demo 凭据(019 D31): 来自单一配置文件 `$RICOW_ROOT/ricow.toml` 的 `[exchange]` 段 —— `binance_key/binance_secret`(实盘)与
  `demo_key/demo_secret`(币安模拟交易 demo)**两套独立槽位, 永不跨套回落**; 缺失即拒绝启动并**点名键名与文件路径**, 不静默用空凭据发请求。
  旧方案(env `RICOW_BN_*` / OS Keyring / `ricow keyring` / `credentials.toml`)已于 2026-09-14 全部移除 —— 不保留回退(keyring 在本机不可用)。
- 实盘下单参数由引擎按交易所过滤器**自动对齐**(数量按 `step_size` 向下取整 / 限价取"不劣于意图"的一侧 / 不足 `min_qty`·`min_notional` 拒单并如实报错); 订单号统一带 `<策略名>-` 前缀, 停机撤单**只撤本实例归属**的单, 非归属单只上报不撤
- **启动接管遗留挂单**(037 P0-A, 资金安全): 实盘/demo 启动时先按**归属前缀**切分交易所该交易对的挂单(`live::split_owned`) ——
  本实例归属逐个**撤销**(逐笔落事件流 `orphan_canceled` + 写 `outcome.orphan`, 不静默), 非归属单(用户手工/其他实例)**只上报不撤**(沿用既有 `plan_cleanup` 口径);
  撤销后**复查**: 仍有本实例残留 **或** 枚举本身失败 → **live 拒绝启动**(错误带残留单号 + 手工撤单指引 + "撤销后重启"), demo 只警告继续。
  理由与"时钟预检拒绝启动"同口径 —— **无法建立安全前置时不进实盘**。**不提供 `orphan_policy` 配置面**(固定工程不变量, 与 `order_guard` 同口径:
  安全不变量不接受配置)。修的是"进程崩溃/强杀/断电后重启, 遗留挂单仍挂在交易所而策略 `on_init` 再下一张同样的单 → 敞口翻倍"。
- **引擎级最小订单登记**(037 P0-B, 资金安全): `ricow_engine/src/oms.rs` 的 `OrderRegistry` 记录**本次会话**提交的每张单及其生命周期
  (`open` / `partially_filled` / `filled` / `canceled` / `rejected` / **`unknown`**)。三条口径:
  ① **传输失败 = `Unknown`** —— 交易所可能已收到并挂单, 也可能没有; 单独入账、收尾**醒目提示用户手工核对交易所**, 不谎报结论;
  ② **重复单号检测** —— 同一 `client_order_id` 在**非终态**时被再次提交 = 策略 bug 信号(计数 + warn), 终态后的复用不算(交易所允许);
  ③ 会话账目(`submitted` / `live` / `filled` / `canceled` / `rejected` / `unknown` / `duplicates` / `unresolved`)计入 `RunOutcome`, CLI 收尾打印。
  纯内存、无 IO、无 await; 一切失败**如实降级不抛出**(与事件流同一旁路哲学 —— 交易比观测重要)。**策略侧看不到它**(策略仍只经 `ctx` 的既有只读查询)。
  增量/累计两个成交口径分开: `OrderFill.fill_size` 是**增量**(用加), `OrderUpdate.filled_size` 是**累计**(用取大), 不可互相套用。
- **崩溃自动重启**(038 P1-C): `[supervisor].restart_policy` 是**唯一**能"在无人看屏幕时自动拉起实盘进程"的开关 ——
  因此默认 `none`(与加这项之前一字不差), 且它的读取**只降级不放大**: 非法值/类型错/读失败一律当"关闭"并 warn,
  绝不"猜用户想开"。**重启不绕过任何实盘前置**: 走既有 `Server::start`, 于是风险确认 / Dry Run 时长门禁 / 时钟预检 /
  启动挂单接管(037 P0-A)**一条不少**; 只多一层"这是第 N 次自动重启"的计数与线性退避(`base × N`)。
  主动停机**结构性**不会触发(见 §六 038 小节)。这条开关**不进 Web 可写面**的理由与 `ai.allow_custom_base_url` 相同 —— 改文件即人工确认(070 后 Web/AI 面已下线, 此纪律仍指"改配置文件即人工动作")。
- 网络: 仅交易所 API + 美股行情(Nasdaq 官方); 无遥测、无自动更新

## 八、已删除模块(2026-09 ~ 2026-12)

- **选币 `ricow scan`**(020, 2026-09-15 删除): 命令 + `ricow_engine::scan`/`indicators` 删除; 美股数据层 `nasdaq`/`us_tickers`/`market_class`、组合回测路径与 `build_interval_ticks` 作为通用能力保留。
- **Lua 策略体系**(070, 2026-12-07 删除): mlua 沙箱、`strategies/*.lua`、exec 组件、`create`/`new`/`approve`/`deploy` 部署链与 `specs/lua-api.md`。
- **内置 Web UI 与 AI 助手**(070 删除): `ricow web`/`ricow ai`/`agent-kit`、`web/`/`ai/` 模块、axum/rig 依赖; 变更档案 025~052 已清理。

## 九、测试策略

- 交易流程: BN testnet(demo 环境)真实调用, 禁 mock Exchange 替身、禁假 token、禁主网下单(宪法 原则三; 见 `specs/testnet.md`)
- 纯逻辑(指标 / 参数校验 / 撮合记账 / Rust 策略状态机): 单元测试, 已知向量
- 门禁(CI 同口径): `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets --locked -- -D warnings` / `cargo test --workspace --locked` / `bash scripts/ci_grep_gates.sh` / `architecture_guard` 用例
- 测试基线数字以每次 `cargo test --workspace` 实跑为准, 本文不再维护历史基线(见 git 历史与 `specs/roadmap.md`)
- 实盘链路真实验证(011 demo 现货 / 012 demo 合约): 用户流订阅 → 真实下单 → 成交回写落库 → 停机撤单兜底/平仓 → 交易所侧零残留, 记录见 `specs/testnet.md`
- 账目类数字(SQLite `SUM`)须在 Rust 侧用 `Decimal` 聚合: SQL 的 INTEGER 兜底可击穿 f64 解码(崩溃), REAL 往返会污染小数(012 实测)

## 十、技术选型

| 组件 | 选型 |
|:--|:--|
| CLI | clap v4 |
| 异步 | tokio + reqwest + tokio-tungstenite |
| 存储 | SQLite(sqlx 0.8) |
| 指标 | ta 0.5 |
| 数值 | rust_decimal(金额/价格) |
| 密钥 | 单一配置文件 `ricow.toml`(明文; Unix 0600 / Windows 仅当前用户 ACL; 取舍理由见 §七 与 README) |

> rustls crypto provider 进程启动时显式安装保留(依赖图内 aws-lc-rs 与 ring 并存时, 用户数据流 WS 会在建 TLS 时 panic)。

## 十一、历史遗留说明

- 2026-09 各轮 CLI 残留 / 文档-实现缺口清单(008~017、002 等)均已随对应变更清理落地, 历史明细见 git 历史。
- `ricow_engine` 仍 `pub use` 组合回测三函数(`run_portfolio_backtest` / `build_daily_ticks` / `build_interval_ticks`) —— 当前仅被单测(`backtest_runner.rs` 内)使用, 属明确保留的通用能力(见 roadmap "已终止的探索"), **不按死代码删除**; 暂无内置策略消费者。
