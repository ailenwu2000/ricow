# ricow 架构文档 v5.0(现状, Rust 原生策略执行工具)

> 状态: ✅ 已实施(070 重大转向落地: 策略改 Rust 原生实现, Lua/AI/Web 删除; 进度见 specs/roadmap.md)
> 职责: 本文描述**当前实际架构**(与代码逐份复核, 2026-12-07)。产品定位见 specs/product.md, 里程碑见 specs/roadmap.md。
> 策略/界面接口契约唯一权威见 specs/strategy-api.md(原 specs/lua-api.md 已废弃, 仅作历史参考); 回测口径唯一权威见 specs/backtest.md。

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

## 二、Workspace(6 crate)

| Crate | 角色 |
|:--|:--|
| ricow_core | 核心类型(Order/Position/Balance/Kline…)+ Exchange trait |
| ricow_binance | Binance 现货 REST/HMAC/WS (place_order/cancel/account) + USDT-M 公共数据源 (`FuturesDataClient`: fapi K 线 / 首档 MMR 表) + **fapi 签名交易客户端 `FuturesClient`** (下单/账户/持仓/杠杆/双向持仓, 2026-09-04 testnet 联调新增; 域名 RICOW_BN_BASE_URL / RICOW_FAPI_BASE_URL 可配 demo 测试网) |
| ricow_strategy | 契约层: `Strategy`/`Context`/`StrategyResolver` trait + 配置(`StrategyConfig`/`BacktestToml`)/ 回测上下文 / 指标(ta)/ PnL / SQLite / **固定工程护栏 `order_guard` = 下单频率 100 单·秒⁻¹ + 单笔名义 ≤ 报价资产权益×10**(两条都是固定常量不进配置面; 只拦数量级笔误不拦"策略就是要重仓"。2026-09-16 019-R5 删除原 `risk.rs` 四条静态限额与装配器; **名义上限为 057-P0-D 新增, 只在 Dry Run 与实盘装配 —— 回测无实时权益基准故不装**; 原 Lua 沙箱 `lua.rs`/`mlua`/exec 注册已于 070 整体删除) |
| ricow_strategies | ★ 070 新 crate: 内置策略库 —— `StrategyManifest` 类型 + 工厂注册表(`registry.rs` 的 `BUILTIN`: id → manifest + 构造器)+ Rust 策略实现(当前 3 个: `neutral_grid.rs` 合约中性网格 / `shannon_one_way_grid.rs` 合约香农单向持仓策略 / `shannon_two_way_grid.rs` 合约香农双向持仓策略); 新增策略 = 新模块 + 注册表加一行(引擎/CLI/守卫零改动, 有 dummy 策略扩展性测试钉死) |
| ricow_engine | headless 核心: Engine 命令分发 / backtest_runner(单标的 + 组合) / loader(经全局 `StrategyResolver` 路由, 070 删 `"lua"` 分支)/ market / **美股层 `nasdaq`(Nasdaq 日线客户端) / `us_tickers`(bStock↔美股映射, 70 只快照) / `market_class`(bStock 现货池识别, 通用能力保留: 当前无内置消费者)**(原 `confirm.rs` preview 机制随 070 删除, 实盘确认走 `ctrl.rs` 内联短语) |
| ricow | 二进制 `ricow`: clap 子命令分发 + 单一配置文件读写 `commands/config_file.rs`(070 起未知段忽略 + WARN; 老配置 `[ai]`/`[ui]` 段照常解析不报错) + `strategies/catalog.rs`(注册表薄视图, 仅 id 清单)。**原 AI 助手 `ai/` 与 Web UI `web/` 模块已于 070 整体删除**(界面由他人基于库 API 开发, 契约见 strategy-api.md; bin 不可被链接) |

> ⚠️ **070(2026-12-07): AI 助手已整体删除**(`ai/` 模块、rig 依赖与 `ricow ai`/`agent-kit` 命令下线), 以下 AI 相关段落仅作历史叙述保留。
> **内置 AI 助手曾落地**(019-ai-assistant): `ricow ai` 调用用户自配的 LLM(`ricow.toml [ai]` provider+api_key)。
> **LLM 接口统一为 rig 0.42 的 OpenAI 兼容通道**(2026-09-16 重审): 7 个预设(deepseek 首项, 默认模型 `deepseek-flash`; 其余为 OpenAI 兼容的主流厂商)+ custom 自定义 base_url, 供应商差异只收敛在 `ai/provider.rs` 一个文件, 无需 Anthropic 等第二通道; 不支持工具调用的模型如实报错, 不自动降级。
> 写实动作**不作工具注册**(L2), 工具面只有只读(L0, 12 个)与虚拟(L1, 4 个)。**R3/R4(2026-09-16)**: L1 的 `request_write_confirmation` 自身不落盘不起进程, 只渲染确认块并在会话内存登记一条 pending(`Arc<Mutex<Option<PendingAction>>>`, TTL 15min); 用户在**同一交互式 tty REPL** 逐字输入短语(裸 y/yes/ok 不认)后, 由**宿主** `ChatSession` 进程内直调既有引擎内核执行 —— **7 动作**: Deploy / StartDemo / StartLive(仍须原样跑 `ctrl::live_preflight` 三判据) / AckRisk / StopDemo / StopLive / CloseLive, 完整对照表见 019 spec §七 R4。模型输出永远不进入执行分支; 改开关/改参数仍须本人终端; 单次模式/管道/外部 agent 只回终端命令。详见 `specs/changes/019-ai-assistant/spec.md` §七 R3/R4。
> **MCP 不做**(2026-09-15 定案, 修订 product.md D12 修订 2): 单机程序, 用户已有的 agent 可直接调用本机 CLI, 生态入口 = `ricow agent-kit` 手册(019 T045–T047)。
> 原 2026-08-24 决策"无 MCP / 内置 LLM"中**内置 LLM 一项已由 019 修订**; MCP 一项维持不做(GUI 与 Telegram 仍不做)。
> Hyperliquid 适配 crate(`locus_hl`)已于 2026-09-12 全量移除(从未落地, 暂不考虑) —— 见 `specs/changes/009-remove-hyperliquid/`。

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
- ~~**exec.\*** 执行组件(引擎内置 Rust 实现, 加载时注册全局表, 脚本内可覆盖): `levels` / `pullback_triggered` / `detect_quote` / `ticks_per` / `slice_due` / `side_order`~~ —— 070 随 Lua 体系删除(逻辑并入 Rust 策略本体)
- 内置策略当前含 **1 个**: `pmm_simple_futures`(合约纯做市, `ricow_strategies/src/pmm_simple.rs`, 081 迁移自 hummingbot `pmm_simple`)(Rust 代码编译期进二进制, 注册表 = `crates/ricow_strategies/src/registry.rs` 的 `BUILTIN`; `crates/ricow/src/strategies/catalog.rs` 为注册表薄视图; 新增策略 = 新模块 + 注册表加一行):
  - **2026-12-14 旧内置策略全部下线**: `neutral_grid_futures`(合约中性网格, `ricow_strategies/src/neutral_grid.rs`)/ `shannon_one_way_grid_futures`(合约香农单向持仓, `shannon_one_way_grid.rs`)/ `shannon_two_way_grid_futures`(合约香农双向持仓, `shannon_two_way_grid.rs`)/ `lock_grid_futures`(`lock_grid_futures.rs`)因实现缺陷整体清理, 注册表清空; 引擎/框架/清单机制不变; 2026-12-17 `pmm_simple_futures` 重新注册
  - 历史清单(Lua 时代内置, **070 全部删除**, 以下仅作历史叙述): `strategies/spot/linear_position_grid.lua` — 现货线性仓位网格(051); `strategies/spot/smart_position.lua` — 现货智能持仓; `strategies/futures/` 合约网格系列 3 个 `shannon_grid_futures`(纯多头) / `shannon_neutral_grid_futures`(中性) / `shannon_short_grid_futures`(做空)
  - ~~现货 `shannon_spot_grid` / `paired_grid` / `shannon_grid` / `shannon_virtual_grid`~~ — **已于 2026-10-09 删除**(现货只保留 linear_position_grid)
  - **内置清单的必填参数无默认值** —— 直接跑内置策略前先看该策略注册表 manifest 的 `params` schema; 缺必填会 `[FATAL]` 停机 0 成交(旧 `shannon_neutral_grid_futures` 的 `start_price` 即此类; 内置策略下线后暂无清单, 重写时必填项应给默认值或显式提示)。
  - ~~`strategies/builtin/bs_momentum.lua`~~ — **已于 2026-09-11 删除** (真实 bStock 成交轨期望 ≈0:
    spot 91 天 每 bar −0.0198% / futures 220 天 +0.0367%; 七年 R1 数字含幸存者偏误不作证据);
    同批删除的还有 `bs_intraday_top5.lua`(日内 Top5, 成本算术否决)。证据见 specs/research/。
    **其引擎机制保留为通用能力**: 组合回测路径 `run_portfolio_backtest` + 组合信号模式
    (`universe` 键 / `signal_klines` / `SIGNAL_TAIL` 尾窗) + 任意 interval tick 对齐 `build_interval_ticks`,
    暂无内置消费者; 组合回测 CLI 入口随策略一并删除。
- 用户策略: `<项目根>/strategies/<name>.toml`(实例配置, 机制 070 保留; `type` 填内置策略 id, 参数值写在 `[strategy.params]`)。原 Lua 源码 + `.toml` 清单的"用户自带脚本"通道已于 070 删除。
- **单一配置文件**(019 D31, R4 修订; 070 更新): `$RICOW_ROOT/ricow.toml`(权限: **Unix 0600 / Windows 无 POSIX 权限位**, 写入时尽力收紧为仅当前用户 ACL —— 对外展示口径统一取 `commands/config_file.rs::permission_summary`, 不得无条件写"0600"; 进 `.gitignore`)—— `[exchange]`(demo_key / demo_secret / binance_key / binance_secret)与 `[market]`(show_all_pairs)同文件; 该文件**即界面**(无 `ricow keyring` / `ricow setup` / 写凭据命令), 已知段内未知键硬失败, **未知顶层段(含历史遗留 `[ai]` / `[ui]` / `[[ai_key]]`)070 起忽略 + WARN**(老配置照常解析不报错)。
  **文件可写**: `commands/config_file.rs::set_values` 按行外科替换/缺键插入(**保留注释**、原子写 + 0600), 白名单 7 键(原 ai 两键随 070 删除), 白名单外一律拒绝 —— 入口是首次向导 `commands/onboard.rs`(对话内 `/keys` `/market` 入口随 AI 于 070 删除), 仍无独立"写凭据命令"。
  目录顺序: `RICOW_ROOT` env > 当前目录(含 `ricow.db`/`strategies/`)> 平台数据目录。

## 五、CLI

命令集(**以 `ricow --help` 实测为准**, 2026-12-07; 原 `create` / `new` / `approve` / `deploy` / `ai` / `agent-kit` / `web` 已于 070 删除):
`start [--demo]` / `stop [--close-all]` / **`kill [--close-all]`**(057-G4: **紧急按住全部** —— 停止所有运行中实例但 **daemon 继续活着**; 与 `Request::Shutdown` 严格区分(那个停完连 daemon 一起退)、与 `stop --close-all` 分工不同(那个平单个实例的仓, 本命令按全部实例); 串行逐个 `self.stop`, `close_all` 默认 false, 确认走逐字短语 `确认停止全部` / `确认停止全部并平仓` —— 裸 `y` 不认; `stopped == 0` **不套"已全部停止"头衔**) / `restart`(056: **先判后停** —— 调闸不过就不动现有实例, 避免被拒策略"先停掉再拒绝启动"、带未平仓敞口静默下线) / `list` / `status [name]` / `info` / `fills` / **`exposure`**(037) / **`align`**(038) / `logs` / `run [--live|--demo]` /
`backtest` / **`optimize`**(C8: 多维参数寻优) / `ticker` / `orderbook` / `pairs [--market] [--all]` / `db` / `daemon {start|stop|status|run}`; `mcp` **不做**(2026-09-15 定案)。

**裸入口**: `ricow` 不带子命令 → 打印帮助(070 起; 原 019 R4 的"直接进对话"随 AI 助手删除 —— 曾为 `commands::chat` REPL + 对话内 `/keys` `/market` 斜杠命令, 首次向导 `commands::onboard` 保留)。

> ⚠️ **070(2026-12-07): 内置 Web UI 已整体删除**(`web/` 模块、`ricow web` 命令与全部端点/页面下线; 界面由他人基于库 API 开发, 契约见 `specs/strategy-api.md`)。以下 025~052 各段仅作历史叙述保留。

**Web UI 接入点(025)**: `ricow web` 在 `127.0.0.1` 上起内置 axum 服务(端口 0 = 系统分配空闲端口), 启动时生成**一次性 token**(`uuid` v4, 不落盘、不进日志, 进程退出即失效)并把带 token 的 URL 打印到终端, 同时尝试打开浏览器(Windows `cmd /C start` / macOS `open` / Linux `xdg-open`, 打开失败只 warn 不影响服务)。**全部端点(含静态资源)都在 token 中间件之后** —— 无 token 或错 token 一律 `401` 且**响应体不含任何会话内容**(D3 / FR-002); token 走 `Authorization: Bearer` 或 `?token=`, 页面里 `style.css` / `app.js` 的 URL 由服务端按本次请求的 token 回填。**来源门(036)**: 同一道 `require_token` 中间件内, token 校验之后对**写方法**(`POST/PUT/PATCH/DELETE`)加 `Origin`(缺失退 `Referer`)回环白名单 —— 非回环来源一律 `403` 空体(理由: token 因 `EventSource` 限制出现在 URL 查询串, 可能经 Referer 外流, 来源门挡住"别的站点拿着 token 发写请求"); 读方法不设限(curl/脚本可用), 两者都没有 → 放行(非浏览器请求)。

- **与 CLI 同源(D2 / D5)**: 每个会话线程里跑的仍是 `commands::chat::repl`, 助手增量仍由 `provider::ask_stream` 逐段产出 —— 本层只做 HTTP 骨架、线程登记与帧转发, 不复制任何会话/LLM 路径。
- **会话缝的第二个 sink**: `web/sink.rs` 的 `WebSink` 实现 `SessionSink`, 把宿主输出转成 SSE 帧 `delta{text}` / `line{text,sev}` / `secret_prompt{prompt}` / `turn_end` / `closed`; `Severity` 由宿主显式标注, 前端只按级别着色(不做关键字猜测)。`turn_end` 是唯一轮次分界线, `closed` 在 sink 析构时必发。
- **输入侧**: 浏览器一行 → `POST /api/sessions/{id}/input` → 入站通道 → REPL。密钥走**独立通道**(`InputChannel` 的 `awaiting_secret` 标志 + 专用队列), 绕开普通输入路由; 明文密钥**不落库、不进对话流、不写浏览器存储**。
- **会话历史持久化**: `web/store.rs` 把流水落 `ricow.db`(左侧列表可新建/切换/删除), 重开旧会话按写入顺序整屏回放并恢复最近 **20 轮**作 AI 上下文, 单条超 2000 字截断并标注原文长度。
- **前端三件套编译期嵌入**(D4): `index.html` / `app.js` / `style.css` 经 `include_str!` 进二进制, 运行期不依赖工作目录与外部 CDN; 界面**中英双语**, 语言与 CLI 共用 `ricow.toml [ui].lang`; 量化术语点击弹解释由 `web/terms.rs` 静态表提供。
- **不做(D18)**: WebSocket / 公网访问 / 多用户 / 账号体系 / 图表可视化 / 会话导出 / 前端构建链。

**Web UI 工作台化(032, 2026-09-29)**: `ricow web` 从「浏览器内对话工作台」升级为**多视图工作台** —— 左侧导航 + 五视图(对话 / 市场 / 策略 / 运行 / 设置), 视图间用 **hash 路由**(`#chat` / `#markets` / `#strategies[/{id}]` / `#runs` / `#settings`, 刷新恢复)。上列 D18 中的「图表可视化 / 前端构建链」由本变更推翻并按新口径执行, 其余(WSS / 公网 / 多用户 / 会话导出)仍不做。

- **前端脚本拆分(仍无构建链)**: 三件套拆为 `common.js`(API/双语/工具) + `router.js`(hash 路由) + 五视图模块(`chat.js` / `markets.js` / `strategies.js` / `runs.js` / `settings.js`) + `app.js`(装配), 全部 `include_str!` 编译期嵌入; K 线图用 **lightweight-charts UMD 内嵌**(无 CDN 依赖); 每份脚本 URL 仍由服务端按 token 回填。浏览器持久存储依旧零写入(SC-011 静态扫描锁死)。此后新增/变动见下文分节: `keys.js`(**033** 密钥管理页)、`strategies.js` 拆为外壳 + 三份子文件(**042**)、`markdown.js`(**044** 受限 Markdown → DOM 渲染器, 供助手气泡使用)。
- **资产单一清单 + 开发回路(041, 2026-10-07)**: 全部可服务资产收敛为 `web/assets.rs` 的模块级 `const ASSETS`(文件名 / Content-Type / 内嵌副本) —— **运行时路由表与 `--web-assets-dir` 的磁盘白名单都由它派生**, 消除了最后一处手抄点(历史事故: 033 新增 `keys.js` 时三处手写清单**一处都没追加**, 存储红线 / 只读红线 / 首页对齐三项断言**集体漏扫且全绿**)。发布形态不变(**内嵌单二进制**); `ricow web --web-assets-dir <DIR>` 时改从**同一批文件名**热读磁盘 —— 改一行 JS 刷新即见, 免 `cargo build` 全量重编。安全形状: 磁盘寻址一律 `规范化目录.join(编译期常量名)`, **请求里的路径从不参与拼路径** → 无 `..` 穿越、无任意文件读取(结构上不可能, 而非过滤攻击串); 目录在**启动时**校验(存在 / 是目录 / 含 `index.html`), 否则 exit 1 并给可操作文案; 磁盘模式**缺文件 → 500 并点名文件**, **不静默退回内嵌**(同 040 的诚实性口径); `Cache-Control: no-store` **只加在磁盘来源**(内嵌来源行为一字未改, 有意的不对称); 走**同一批路由与同一道 token 门**, 不新开端口 / 不新增放行口。纪律扫描口径不放松 —— 扫描对象仍是内嵌副本, 而磁盘目录按约定就是下一次 `cargo build` 要内嵌的同一批文件。
- **新增只读/写端点**(全部仍在 token 中间件之后; 完整清单以 `web/mod.rs` 的 `.route()/.merge()` 为准): 密钥与配置 `GET/POST /api/config/keys`(密钥静默写入 ricow.toml 只回显尾 4 位; 通用配置走 `updates` 数组 —— 市场视野开关 `market.show_all_pairs` 同端点); 语言/主题 `GET/POST /api/lang`、`GET/POST /api/theme`(settings.rs); 行情 `GET /api/markets`(免 key 公共行情) + `GET /api/markets/{symbol}/orderbook` + `GET /api/markets/{symbol}/klines` + `GET /api/markets/{symbol}/stream`(040: SSE 实时, 见 §五 040 小节); 策略 `GET/POST /api/strategies`(GET = 清单, POST = 创建/覆盖保存: 编译门禁 + 运行中 409 + 保留名/互前缀拒绝; **052** 起可带 `copy_from=<源 id>` —— 复制/模板新建时把源策略的**参数清单**一并派生成副本自己的清单, 与 `overwrite=true` 互斥)、`GET /api/strategies/{id}`(单条详情)、`DELETE /api/strategies/{id}`(**N1**: 删用户策略**本体** —— 实例 TOML + 市场子目录脚本 + 清单 + 同目录 `*.bak`; 候选判据与 CLI/对话的删除**同一份** `commands::strategy_file_candidates`(031 之后脚本在市场子目录, 只删根目录 `.toml` 会留下孤儿文件 —— 这正是旧实现的实际缺陷); 内置 → 409 `reserved`、运行中 → 409 `running`; **回测历史与台账保留**, 前端确认框如实写明)、`GET .../source`(Lua/TOML 原文)、`POST .../ai-edit`(LLM 草稿, 编译失败 400 带行号; **052** 起 `mode:"params"` 改走「自然语言 → 已声明参数的取值」分支, 回 `{params}` 且一行代码都不碰, 缺省仍是 `code`; **N3** 起该分支可带 `history`(**前端持有的纯文本流水**, 后端按 4000 字上限保留最近部分 —— 服务端不引入会话状态), 回包多出 `advice`(为什么这么改 / 逐项理由 / 风险)与 `changed`(键 · 中文名 · 旧→新 · 是否只是清单默认值), `params` 仍是**整组**值; `code` 模式**仍是单轮**, 理由见 `strategy_io::ai_edit_strategy`)、`POST .../ai-assess`(**N3**: 吃"改了什么" + 同一窗口下改前/改后两份 `/api/backtest` 的 `metrics` 原件, 只把**实测**指标讲成人话; **不跑回测、不落盘** —— 回测仍走既有作业端点, 由前端串"跑改前 → 跑改后 → 问影响"三步; 没有改动 / 指标不是对象 / 无任何可比字段一律 400)、`POST .../manifest`(清单参数 schema 编辑, P2-8)、`POST /api/strategies/extract-params`(**052**: 无状态静态扫描 —— 只吃请求体里的 Lua 源码, 回 `{params:[{key,type,default?}]}` 参数骨架, 不读盘/不落盘/不碰 AI)、`POST /api/strategies/ai-name-params`(**N2-C**: 无状态 —— 吃编辑器里的 Lua 草稿, 待命名的**键集合由静态提取决定**(不让模型自己列键 —— 那会多出编造的键), AI 只按脚本文本给这些键起中文名与写一句说明, 代码里看不出用途的必须如实说"看不出"; 不落盘)、`POST /api/strategies/ai-generate`(P0-3: 结构化意图 → AI 生成 → 编译门禁, 不落盘)、**`GET /api/strategies/risk-profiles`**(**054 P2**: 风险档位数字表, 权威定义 `web/strategy_io/risk_profile.rs` **单点**, 前端下拉与后端保存读同一份); 回测 `POST /api/backtest`(202 拿 job_id 后台跑 CLI 同一内核)+ `GET /api/backtest/{job_id}` 轮询 + `POST /api/backtest/sweep`(P2-7 单参数网格)+ `POST /api/backtest/optimize`(C8 多维笛卡尔积, 复用 CLI `ricow optimize` 展开与护栏); 交易面板只读 `GET /api/trades/{fills,orders,positions,pnl}`(026); 运行 `GET /api/runs`、`GET /api/strategies/{id}/status`(单实例状态, **GET**)、`POST /api/strategies/{id}/start`、`POST /api/strategies/{id}/stop`(启停复用 CLI 同一内核 `commands::ctrl`, daemon 自举幂等)、**`POST /api/runs/kill`**(057-G4: 跨实例紧急按住, 回 `{stopped, report}`; 与 CLI `ricow kill` 同一内核, **`confirm` 字段必须逐字匹配** `确认停止全部` / `确认停止全部并平仓`, 裸 `y` 不认); **058 起有 Web 端入口** —— 运行视图表头 `#rn-kill-all` 按钮(`runs.js`), 弹窗内逐字输入同一短语, 勾「同时撤单平仓」后短语变长为 `确认停止全部并平仓` 且输入框清空)、`POST /api/risk-ack`(风险披露确认)、`GET /api/logs`(策略日志清单)、`GET /api/logs/{name}/tail`(尾部快照)、`GET /api/logs/{name}/stream`(SSE 行内日志, 与对话视图各一条独立流); **`GET /metrics`**(038: Prometheus 只读指标, 不新开端口, 见 §六「工程健壮性加固」)。
- **Web 渠道确认规则(宪法 1.2.0, FR-027~029)**: 页面直控写操作的确认 = 页面显式交互(确认对话框/表单提交); live 不降级 —— 启动模态逐字输 `确认实盘 <策略名>`, 首次 live 另须风险披露确认(逐字输 `确认风险`, 落盘 `risk_ack.json`), daemon 侧门禁复用不变。

**密钥管理页(033, 2026-10-02)**: 密钥由「唯一一份生效值」升级为**带别名的密钥环(vault)** —— 左侧导航新增第 6 个一级视图「密钥」(`#keys`, 位于「运行」与「设置」之间), 视图脚本 `web/assets/keys.js`(仍 `include_str!` 编译期嵌入, 无构建链)。

- **数据模型(唯一配置文件 `ricow.toml`)**: 生效值仍是 `[ai]` / `[exchange]` 两段(**字段一字未改**); 新增两个数组表存密钥环 —— `[[ai_key]]`(别名 `alias` · `provider` · `model` · `base_url` · `api_key`)、`[[exchange_key]]`(别名 `alias` · 环境 `env ∈ {live,demo}` · `key` · `secret`)。块级**行式编辑**(不整文件重写): 插入/替换/删除只动目标块, 其余内容(含注释)逐字保留; 复用既有原子写 + 0600 / icacls。
- **语义**: **选用**是显式动作 —— AI 条把四元组写入 `[ai]`, 币安条按 `env` 写入 `[exchange].binance_*`(live)或 `demo_*`(demo); 编辑"使用中"的条目 → 生效值同步跟随(不留旧值); 删除"使用中"的条目 → **同时清空**对应生效字段(幽灵凭据防护); 别名同类内唯一(空/超长 24/控制字符/重复 → 400 带机器码, 未知别名 404)。
- **新增 8 条端点**(全部在 token 中间件之内): `GET /api/keys`(总览: 条目 + `{configured,hint}` 脱敏 + 生效来源标记 `from_entry`/`live_from`/`demo_from` + 服务商预设表)、`POST /api/keys/ai/{save,use,delete}`、`POST /api/keys/exchange/{save,use,delete}`、`POST /api/keys/clear`(按 `target` 清空生效凭据)。legacy `GET/POST /api/config/keys` **保持可用**(对话通道与向导仍用它)。
- **脱敏契约不变(032 FR-007 / FR-008)**: 读接口只回 `***` + 末 4 位, 任何响应与页面资源都不含密钥全文; 密钥框**留空 = 不修改**; 浏览器持久存储零写入。
- **设置页职责收敛**: 不再重复承载密钥配置(只留市场视野 + 指向密钥页的入口), 避免两处配置漂移; 运行页与策略页的 `need_keys` 引导改指密钥页。
- **范围外**: 密钥加密存储 / 轮转与到期提醒 / 多交易所(见 `specs/changes/033-key-manager/spec.md` §一)。

**UI 主题 + 现代字体 + 历史消息折叠(034, 2026-10-03)**: 纯前端 + 一个只读配置项, 无新表、无新确认渠道。

- **主题四选一**: 顶栏(语言钮旁) `#theme-select` 下拉, `dark`(默认)/`light`(白色)/`red`(红色)/`auto`(跟随系统, D14);
  值存 `ricow.toml` 的 `[ui].theme`(`UiSection.theme`, 白名单 `UI_KEYS`/`WRITABLE` 各加一项, 非法值硬失败),
  新端点 `GET/POST /api/theme`(镜像 `/api/lang`, 但**不**给会话线程送控制行 —— 纯外观);
  `common.js` 的 `R.applyTheme` 切 `<html data-theme>` 并广播 `ricow:theme` 事件。
  `auto` 存的是**偏好**, 实际生效的 `data-theme` 由 `matchMedia("(prefers-color-scheme: light)")` 解出
  —— 故 CSS 侧仍是三份变量, 系统换色时只重解一次, 不新增第四份配色。
- **CSS 全面变量化**: `:root` = 深色兜底, `[data-theme="light"]` / `[data-theme="red"]` 各覆盖一份变量;
  034 收敛了此前写死的 20 处颜色(`#1d232b`×16 / `#06231b`×4 / 7 处 rgba)为新变量
  `--raised / --on-accent / --accent-soft(-2) / --danger-border / --overlay / --raise-1/2`,
  组件层零硬编码; K 线图(`markets.js`)创建时从 CSS 变量取色, 主题事件触发用缓存 K 线就地重绘。
- **现代字体**: 正文 15px/1.65 → **14px/1.6**, 字体栈前置 Inter / Segoe UI Variable,
  中文回退苹方 / 微软雅黑 UI; 等宽栈前置 Cascadia Code / JetBrains Mono; 开抗锯齿。
- **历史消息两行折叠**: 对话流(`#stream`)里除最新一块外, 更早的 `.msg`/`.line` 默认收成两行
  (`-webkit-line-clamp: 2`, 按行盒计数, 不受气泡内边距与全局 border-box 干扰), 淡出遮罩 +
  "··· 点击展开"(`data-fold-hint`, 随语言); 点击展开/再点收起。例外: `.menu` 不折、流式中气泡不折、
  手动展开过的块(`data-keep-open`)不被自动收起、点术语先展开所在块、选文字不触发。
  入口钩子在 `chat.js` 的 `append` / `appendDelta`(最新一块始终完整可见)。

**Web 图表能力补强(039, 2026-10-06)**: 纯前端 + 引擎侧一处记账扩展, 无新表、无新端点、无新依赖(仍无构建链)。

- **市场 K 线指标(前端现算)**: `markets.js` 的 `renderChart` 在**同一图表实例**上叠加 MA7/25/99(独立线条, 数据不足窗口处**断线**, 不补 0 冒充)与**成交量柱**(独立价格轴 `vol` + `scaleMargins`, 占底部约 18% —— 与主图共享时间轴, 无需同步代码)。均线取色走新增 CSS 变量 `--ma-7/25/99`(三主题各一份), 图例 `.mk-chart-legend` 用 `currentColor` 色块与线同色。**配色修正**: K 线上涨色此前取 `--accent`(绿), 与指标卡 / 历史表的「涨红跌绿」相反 —— 039 一并改为 涨 = `--error`、跌 = `--accent`。
- **回测图表五序列**: `BacktestChart` 由 `{times,price,equity,fills}` 扩为 + `benchmark` / `drawdown` / `closed`(+`closed_total`); 派生序列一律**在全分辨率上算完再抽稀**(对抽稀序列重算会低估回撤、并让基准起点漂移)。口径与标量指标的关系见 `specs/backtest.md` §十四。
- **引擎记账扩展**: `PnlTracker` 增 `ClosedTrade { time, pnl }` 明细(保最近 `MAX_CLOSED_TRADES=1000` + **单列总条数**), `record_pnl` 收时间戳; 回测侧传**虚拟 bar 收盘时间**(不用墙钟, 否则与图表时间轴对不上), live/dry-run 传成交自身时刻。`BacktestReport` 增 `closed_trades` / `closed_trades_total` / `benchmark_entry_time`; `MetricsSummary` 增 `realized_pnl` / `closed_trades_total`。
- **诚实性**: 明细超限时界面明说"仅显示最近 N 条(共 M 条)"且只报**显示部分**的求和(不拿部分和冒充总数); 无平仓事件不渲染空表; 基准线建仓前为**空白段**而非 0。(2026-10-06)

**行情实时化(040, 2026-10-07)**: 市场页的 K 线与盘口由「进入详情即拉一次的**死快照**」改为**真实时**。路线 = **后端币安 WS → SSE 下发**(不是前端轮询增强), 仍**不引新依赖**、不新开端口、WebSocket 只存在于**后端到币安**这一段(浏览器侧仍是 SSE, D18"前端不做 WebSocket"未被推翻)。

- **上游新增 K 线流订阅**: `ricow_binance::ws` 新增 `parse_kline_frame`(纯函数, 只认 `e=="kline"`, 从 `k` 取 `t/T/o/h/l/c/v`, 字段缺失或类型不符一律 `None`, 不猜)+ `run_kline_ws`(与 `run_depth_ws` 同构: 退避重连 + 消费端退出即停; **无需快照同步** —— K 线帧自带整根完整 OHLCV); 现货 `BinanceClient::subscribe_klines` 与合约 `FuturesClient::subscribe_klines` 同签名, 差别只在 WS base(`stream.binance.com` / `fstream`)。`futures_ws.rs` 里**第二份** `backoff_delay` 已删, 改 import `ws::backoff_delay`。
- **`web/realtime.rs`(新核心)**: `MarketHub` 按 **`(市场,标的,周期)`(K 线)/ `(市场,标的)`(盘口)共享上游订阅** —— 同键 N 个页面共用**一条**币安连接(引用计数 + `AbortHandle` 租约, **不用 `receiver_count()`**: Lease 与 Receiver 的 drop 顺序无保证, 靠计数会时而漏拆); 最后一个订阅者离开即 `abort()`(不设宽限期, 空闲连接白占币安配额); **死条目(计数为 0 的残留)一律中止重建, 不复用**。上游订阅在**锁外**构建、再回锁安装(避免持锁跨 await 让 future 不 Send)。
- **SSE 端点**: `GET /api/markets/{symbol}/stream?market=&interval=`(在**同一道 token 中间件**之后, 无 token 401)。首帧 `hello`(回显 market/symbol/interval)先发, 让连接**不因某一路上游握手慢而白屏**; 之后 `kline` / `depth` 帧靠 `type` 分派(与会话流 `web/sink.rs` 同构, 只用默认 `message` 事件)。盘口**服务端截断到 20 档**再下发。`interval` **必填**(缺 → 400 并点明必填, 不继承兄弟端点的 `1h` 默认 —— 订阅是长承诺, 静默默认会把"我传了 4h、它订了 1h"表现为"图不对"而非报错); 标的不在行情视野 → **404**(实时订阅只接受视野内交易对), 在联网之前就拒绝。
- **按路隔离 + 就绪窗口(诚实性)**: K 线 / 盘口两路**各自**独立订阅与报错(`error` 帧带 `scope: kline|depth` + 可核对的实情原文)。上游"订上了但**一帧不给**"由**每路 12 秒就绪窗口**检测并下发错误帧(**不整条连接打死**, 数据后来到了自行恢复)。两条实测依据(2026-10-07 真机): ① 币安对**不存在的标的**照常完成握手然后**一帧不发**(既不回错误帧也不断开)→ 故"解析错误帧"是死代码, 真正需要的是**标的预校验**; ② **合约 WS 主机的非订单簿行情整体不下发**(2026-10-07 补充取证后订正, 初版只记为"合约 K 线零帧") —— 同一 20s 窗口内 `bookTicker` **9 105 帧** / `depth@100ms` 153 帧, 而 `aggTrade` / `trade` / `kline_*` / `ticker` / `miniTicker` / `markPrice@1s` **全部 0 帧**(含与服务端定时器绑定的 `markPrice@1s`, 故与"有没有成交"无关); 帧级转储显示连接**连 PING/CLOSE 都没有**。已排除我方 URL/参数(现货同形 URL 正常)、客户端库(Node 内置 / 自写裸 WS / ricow 的 tokio-tungstenite 一致)、单节点(8 个 IP 全同)、预热(90s 仍 0)、走错主机与中间人(真币安 `*.binance.com` 证书 + 真实 AWS 东京 IP)、"合约没行情"(REST 当前 1h K 线含 123 320 笔成交、`aggTrades` 距本机 ~7s); 且**平台正常受理订阅**(`SUBSCRIBE` 回 `{"result":null,"id":1}`, `LIST_SUBSCRIPTIONS` 里 kline 已登记) → **推断**为币安侧按地区/出口 IP 的行情权限限制(**不臆造其内部原因**)。按路隔离正是为此(且它按**数据来源**隔离, 不只是按面板分路)。**不做 Last-Event-ID 续传**: 行情无补发语义, 重放旧帧只会把图拉回过去 —— 重连后一律以 REST 快照重新对齐。
- **前端(`markets.js`)**: 进入详情即连、离开即断; 切周期 / 换标的先关旧连接(代际令牌防串台, 异步回来的上一代帧一律丢弃)。K 线走 `series.update()`(同 `open_time` 原地更新、更大 `open_time` 自动长出新根; `t`(ms) 与 REST `open_time`(ISO) 都落到同一 epoch 秒, 不满足单调则**丢弃该帧**而不是塞进去炸掉整图); 盘口帧整体替换(`OrderBookUpdate` 已是**累计**语义), 现价由最优买卖档求中值, **不再单独发请求**。状态 chip **三态 + 最后更新时刻**(`实时 12:34:56` / `重连中` / `已断开` + 手动重试), 静默窗口 15s 转"数据停滞"; **绝不静默降级成轮询**(那会让用户以为在看实时)。零持久化、帧数据一律经 `textContent`/DOM API 注入、无任何交易所写动作(面板只读不变)。(2026-10-07)

**策略视图拆分(042, 2026-10-07)**: `strategies.js`(2626 行, 全前端最大单文件)拆为**外壳 + 三份子文件** —— `strategies.js`(创建 `R.sg` 共享命名空间、工具、常量、**状态袋 `S.st`**(13 槽)、页面装配与 `mount()`) + `strategy_form.js`(新建/复制/参数表单) + `strategy_editor.js`(详情编辑器: Lua 高亮 / 撤销 / 保存 / 清单编辑 / AI 改写入口) + `strategy_backtest.js`(指标卡 / 权益曲线 / 平仓明细 / 策略日志 / 寻优 / 历史)。**纯重构, 零行为变化**。两条硬约定: ① 跨文件引用一律**延迟别名**(`const f = (...a) => S.f(...a)`, **禁值别名**) —— 外壳与子文件的依赖是**双向的**, 值别名会在对方尚未导出时把 `undefined` 固化; ② **加载顺序即契约**(子文件在**加载期**就从 `R.sg` 取工具) —— `assets.rs::ASSETS` 与 `index.html` 两处的下标顺序由单测 `test_strategy_shell_loads_before_its_parts` 与「首页对齐」测试双向盯住。仍**无构建链**(拆的是源码文件, 无 `import`/`export`, 全部 `include_str!`)。**踩到的坑**: 拆分后 `strategy_editor.js` 漏了 `S.onUndo = onUndo` 导出(外壳 `mount()` 直接把它挂到 `#sg-undo`)→ 打开策略页整片 `ReferenceError`; 而 `node --check` / grep 扫描 / Rust 单测 / Python 冒烟**四道静态门全绿**(只查语法、禁用 API、清单顺序, 都进不了浏览器运行期)。固化为两道护栏: 跨文件符号静态审计 `tmp/audit_042.py` + **真机走查列为常规环节**。E2E 断言改为按四份文件的**并集**看能力(否则纯文件搬家会造一片假红)。见 `specs/changes/042-strategy-js-split/converge.md`。

**token 载体兜底(043, 2026-10-07)**: 修掉一处**只有真浏览器才走得进去**的静默失效 —— 顶部导航触发 **303** 换发 token 后地址栏带的是**空** `?token=`, 而中间件的优先级是「Bearer → **查询串** → cookie」且**查询串不判空**, 空串**盖掉**刚种下的 `ricow_token` cookie → **`EventSource`/WebSocket 全部 401, 而页面本身仍 200**(对话不流式 / 市场不实时 / 日志不刷新, 界面毫无异样)。修复取**最小面**: 服务端一行未动, 改在**客户端记得住 token** —— `index.html` 的 `<head>` 加 `<meta name="ricow-token" content="__RICOW_TOKEN__">`(复用既有的占位符替换), `common.js` 的 `R.TOKEN` 改为**查询串 → meta 载体**两级取值。刻意**不改**中间件语义: 「新链接必须能盖掉浏览器里的旧 cookie」是必要的(否则进程重启换 token 后旧链接永不生效)。`e2e_web.py` 新增 **B2 段**(303 / Location 去掉 token / 种 HttpOnly cookie / **非导航不得重定向的反向对照** / 带 cookie 取首页 / meta 载体带 token); 真机以 CDP 取 `performance.getEntriesByType('resource')` 的 `responseStatus` 取证(修复前 401 / 修复后 200)。见 `specs/changes/043-web-token-sse-fix/converge.md`。

**对话 Markdown + 日志工具条(044, 2026-10-07)**: 补齐 `tmp/webui_analysis.md` §四 P1 第 6、7 项。① **AI 对话 Markdown 渲染**: 新增 `web/assets/markdown.js`(受限子集: 围栏代码块 / 行内代码 / 加粗 / 斜体 / 删除线 / 链接 / 标题 / 列表 / 引用 / 水平线 / 表格), **只产 DOM**(`createElement`/`textContent`/`createTextNode` → `DocumentFragment`), **不碰 `innerHTML`** —— AI 输出是**不可信内容**, DOM 路线既不用动安全扫描白名单, 也没有"转义漏一处即 XSS"的窗口; 链接只放行 `http:`/`https:`(其余降级纯文本), 外链带 `noopener noreferrer`。**只作用于助手气泡**: `renderRich(el, md)` 先按既有规则切出**报告段**(仍走卡片), 剩下的散文段才按 `md` 选渲染方式 —— 宿主 `line` 帧是**对齐纯文本**, 套 markdown 会把对齐打散且与报告结构化(FR-025)抢同一段文本; 术语浮层(`decorateTerms`)新增跳过 `pre`/`code`(代码里的"手续费"不该变成可点术语)。② **日志面板三件套**: 关键字搜索(不分大小写, 改词即时生效) / 级别过滤(**诚实口径**: 日志原样存储不解析, 级别只能是行内关键字启发式, UI 文案自陈「按关键字粗略匹配」; 宿主说明行**始终显示** —— 它解释"日志为什么断了一截") / **跟随↔暂停**(`follow` 意图 + `atBottom()` 客观位置两个量, 用户上滚自动暂停且只计待读、点按钮回底 —— 原先无条件 `scrollTop = scrollHeight` 会**抢用户的滚动**); 计数诚实:「显示 M / 共 N 行」并注明本地最多保留 500 行。只读红线**未松**: 面板按钮换成**显式允许清单**(`log-follow` 等视图控件)+ 仍禁内联事件、仍禁交易所写动作 —— 加交易按钮照样红, **例外显式化而非意图弱化**。仍**无新依赖 / 无构建链**(手写渲染器)。见 `specs/changes/044-webui-ux-polish/converge.md`。

**策略配置断层修复(052, 2026-10-11)**: 修掉「Web UI 复制新建策略后，用户完全不知道该配什么」这个**数据在复制那一刻就丢了**的问题。根因: 参数「有哪些 / 叫什么 / 默认多少 / 什么意思」四件事**全在清单(manifest)里、不在 Lua 里**, 而复制只搬 `.lua`(内置清单是编译期 `include_str!`, 磁盘上没有可复制的源文件) → 副本变成 `declared=false` 的裸脚本 → 详情页参数表单**只剩一个交易对框**; 同时 `ai-edit` 被设计成**只改代码**(提示词要求"与指令无关的原有逻辑逐字保留") —— 用户说「间距调大点」拿到的是**代码被改了**。四路修法(全部不引新依赖、不改前端构建链): ① **复制/模板新建带清单** —— `POST /api/strategies` 新增 `copy_from=<源 id>`, 后端 `derive_manifest` 只改 `id`/`market` 其余照搬, **落盘顺序 = 先写清单 → 再 `write_strategy_files` → 脚本失败则 `rollback_manifest`**(先写清单的好处: 它失败时一个字都还没落盘, 无需回滚脚本; 反向则要回滚两个文件); 与 `overwrite=true` 互斥 400, 源未声明清单也 400(直说"裸脚本复制不带来参数说明, 请在副本页点识别")。② **`POST /api/strategies/extract-params`** —— **无状态**静态扫描: 只吃请求体里的 Lua 源码, 六种调用形态(`num(`/`cfg_str(`/`ctx:config_f64|i64|str|bool(`)取键, 类型取 **API 语义**, 默认值取**字面量兜底**(变量键一律跳过, 所以辅助函数体不会被误当成参数); 先遮罩注释/引号串/长括号串再扫, 结果**按源码位置排序**去重(与标记表顺序无关)。**无状态是刻意的**: 编辑器里可能是未保存的草稿, "这份脚本读了哪些参数"是代码本身的属性。③ **`ai-edit` 加 `mode:"params"`** —— 缺省仍是 `code`(老前端不带该字段照常), `params` 分支把话翻译成**已声明参数**的取值回 `{params}`, **一行代码都不碰**; 双保险 = 提示词只准用清单里的键 + 回包侧 `keep_manifest_params` **丢弃清单外的键并如实回 warning**(点名"新增参数必须同时改 Lua", 引导去「改代码逻辑」), 全丢则 400 `no_params`。④ **空参数表单的引导卡** —— 不再只丢一句红字: 「从脚本识别参数」+「问 AI 怎么配」两个动作, 判据全是服务端事实(`detail.params` 过滤保留键后为空), 且清单为空时第二个动作**只把用户推去走第一步**(后端 `mode=params` 清单为空本就是 400, 不假装能直接问)。前端侧: AI 卡加**分段 chip**(默认停在「调参数」—— 用户的困惑正是"不知道该配什么", 先给一条不动代码的路), 「执行」按钮与提示语的 `data-zh`/`data-en` **随模式同步改写**(否则切语言会被旧模式文案盖回)。见 `specs/changes/052-webui-strategy-config/`。

~~`keyring`~~ / ~~`setup`~~ / ~~`credentials`~~ / ~~`config`~~ —— 2026-09-14 随单一配置文件方案**全部删除**(019 D31: 文件即界面)。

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

### 交易可见性(026, 2026-09-19; Web 端点与 AI 工具面已于 070 删除, 以下作历史叙述, 落库时点与表结构仍有效)

- **落库时点**(引擎侧, 与下单/回报同一处调用): `orders` 在下单提交 / 订单状态变化 / 成交回报时 `upsert_order`; `positions` 在成交后刷新持仓时 `upsert_position`; `pnl_snapshots` 在**每笔成交后**写一条(`insert_pnl_snapshot`), 永久保留 —— 面板与 AI 都由这些行重建, 不做二次推断。
- **数据源口径(D1)**: **本地库是唯一来源**。`/api/trades/*` 只读 `ricow.db`, 不直连交易所; 运行中与已停机一视同仁(停机后仍能看最后状态, 并标注"截至 <时间>")。
- **三态如实(D10)**: 每条回复带 `source` ∈ `ok` / `daemon_down` / `unreadable`(读库报错优先, 其次 daemon 不在)。后两者**不把"连不上 daemon"说成"没有交易"**, `reason` 给出原因, 前端按三态分开呈现。
- **mode 关联(D5)**: `fills` 表**不加列**(守住既有 8 张表结构零改动); 成交的 `mode`(∈ `dry_run` / `demo` / `live`)由 `fills.exchange_order_id` ⟕ `orders.exchange_order_id` 带出。026 之前的历史成交在 `orders` 里无对应行 → 面板与 AI **如实**显示"未知", 不猜。
- **端点**(全部**只读**, 挂在同一道 token 中间件之内): `GET /api/trades/{fills,orders,positions,pnl}`(查询串 `strategy_id` / `limit`) + `GET /api/logs`(策略日志清单) / `GET /api/logs/{name}/tail?lines=`(尾读, 缺省 50、一律夹到 200) / `GET /api/logs/{name}/stream`(SSE, 服务端 500ms 尾读驱动, **独立通道**不共用会话 SSE; **断线续传(036)**: 事件 id = 文件字节 offset, 重连按 `Last-Event-ID` 头(前端统一打开器重开新对象时以 `last_event_id` 查询参数兜底, 头优先)从断点续读, 不重发已给过的行)。日志**原样返回** —— 不解析、不改写、不做着色推断; 策略未运行也能看历史日志。前端消费侧(036): `common.js` 的 `R.sse` 统一打开器 —— 指数退避(1s→2s→4s→8s 封顶, ±20% 抖动)接管浏览器原生重连(不退避也不封顶), 连续失败 5 次放弃回调 `onfail`; `new EventSource` 全前端只此一处。
- **前端只读(D17)**: 交易面板与日志面板只做展示 + 轮询/订阅, **没有任何直连交易所的写按钮** —— 撤单 / 平仓 / 停机仍走既有的对话确认。
- **AI 回流(FR-019 ~ FR-024)**: 新增三个只读工具(`positions` / `open_orders` / `pnl`); 写操作执行结果注入对话 history, 使下一轮 LLM 看得到"刚才那步真做了什么"。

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
- **Prometheus 只读端点(P1-B; 070 随内置 Web 删除)**: `GET /metrics` 曾挂在**既有 web 服务**上(**不新开端口**), 与全部端点同一道 token 门
  (无 token `401` **空体**, 不解释原因)。手写暴露格式, **不引 `prometheus` crate**(宪法"少而精")。指标:
  `ricow_daemon_up` / `ricow_instance{name,mode}` / `ricow_open_orders{strategy}` / `ricow_position_size{strategy,pair,mode}` /
  `ricow_net_pnl{strategy}` / `ricow_fills_total` / `ricow_backtest_jobs{state}`。
  任何一路读失败**降级为空**而非 500 —— 监控端点的价值是"始终给出当前看到的东西"。**不暴露**对账修正次数
  (只在内存里、未持久化, 暴露等于给假数字)、单号、密钥、策略源码。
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
  > 历史(2026-09-13, 002 落地; **070 已删除**): 曾为 `ricow create`(门禁 → 真实 K 线沙箱回测 → preview)→ `ricow approve`(人工批准, 一次性 token)
  > → `ricow deploy`(落盘 `<name>.toml` + `<name>.lua`, 同名拒绝覆盖)。引擎侧 `Engine::create_strategy_preview` /
  > `backtest_and_preview` / `ricow_engine::execute_strategy` 与 CLI 同源; AI 客户端只读 `specs/lua-api.md` 写代码, **无法自行批准**。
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
  - 被拒请求返回 `Rejected` ack(与资金不足同形)并计入回测报告"拒单次数", 同时 `tracing::warn!(target: "order_guard")` 输出关键数值; 策略循环不中断。详见 `specs/backtest.md` §二.6 与 `specs/changes/019-ai-assistant/spec.md` §七 R5。
  - > 修正记录(2026-09-12): 004 之前 RiskEngine 的唯一调用点是无消费者的 `StrategyScheduler`, 三条真实下单路径**均未过风控** —— 即四条静态规则当时实际从未生效; 已随 004 接入, 又随 2026-09-16 R5 整体删除。
- Dry Run 默认, 确认后切实盘(011 落地): 门禁**双条件** = TOML `live_enabled=true` **且** 命令行 `--live`(缺一即按 Dry Run 运行并打印原因; `ricow start` 同口径, 台账 `mode` 与实际运行器一致)
- **实盘二次分离**(019 D4/T029-T030): 双条件之外, 每次实盘启动必须在**交互终端逐字输入** `确认实盘 <策略名>`(裸 `y`/空/EOF 一律拒绝, 零副作用);
  确认只发生在父进程 CLI, daemon 协议 `Request::Start.confirmed` 缺失时**明确拒绝**(不静默降级), 子进程由 daemon 注入内部 `--live-confirmed` 不再索要 stdin。
  > **内部通道双条件(019 R4 收敛)**: 子进程认账要求 `--live-confirmed` 标志 **且** 环境变量 `RICOW_DAEMON_SPAWNED`(由 daemon spawn 时经 `cmd.env` 注入)同时成立 —— 单靠标志可被手工构造, 加环境变量后"用户自己敲命令加 flag"不成立, 只剩 daemon 派生链内部可信(`supervisor/procs.rs::DAEMON_SPAWN_ENV` / `spawned_by_daemon()`, 判定与单测在 `commands/run.rs::daemon_confirmation_accepted`)。
  实盘三判据(018 风险披露确认 → 002 Dry Run 时长门禁 → 008 时钟预检)顺序与判据**未改动**。
  > **R4(2026-09-16)**: 该短语现在也可在**对话内**输入(`ricow` REPL / `ricow ai`, 仍须交互式 tty); 执行由宿主进程内直调 `ctrl::live_preflight` → `start_daemon(live, confirmed)`, **三判据一条不少、顺序一字未改**。停 demo/实盘与 `--close-all` 平仓同理(短语见 019 spec §七 R4 表)。
  > **R5-023(2026-09-18)**: 对话渠道的确认词由"逐字长短语"改为**当前语言的口语词**(`确认`/`确定`/`同意` · `confirm`/`confirmed`, 只认当前语言); 本节**终端门禁**的逐字短语与 `live_preflight` 三判据**一行不改**。执行链路不变: 宿主进程内直调 `ctrl::live_preflight` → `start_daemon(live, confirmed)`。
  > **070(2026-12-07)**: 对话渠道随 AI 助手删除, 终端逐字短语恢复为唯一确认渠道; 上述 R4/R5-023 两条仅作历史叙述。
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
- **`GET /metrics` 只读且不越权**(038 P1-B; 端点已随 070 删除 Web 服务下线): 曾与全部端点共用一道 token 门, 无 token `401` **空体**; 数据源只有本地库 + daemon 台账,
  **不读密钥、不落盘、不直连交易所、不触发任何动作**; 明确不暴露对账修正次数(未持久化, 暴露即假数字)、单号、密钥、策略源码。
- ~~Lua 沙箱: 无 os/io/require/loadstring/pcall, 指令预算 1M/tick, 内存 64MB~~ —— 070 随 Lua 体系整体删除(策略为 Rust 原生代码, 无脚本沙箱)
- 网络: 仅交易所 API + 美股行情(Nasdaq 官方); 无遥测、无自动更新

## 八、~~选币 scan~~(已于 2026-09-15 删除)

- **删除范围**(020-platform-scope-trim): `ricow scan` 命令 + `ricow_engine::scan` 实现 + 仅它使用的 `ricow_engine::indicators`(`ema` / `adx` 及其测试)。
- **保留**(用户明示的通用能力, 见 roadmap"已终止的探索"): 美股数据层 `nasdaq` / `us_tickers` / `market_class` / `us_klines` 缓存、
  组合回测路径 `run_portfolio_backtest` + 组合信号模式、`build_interval_ticks`、`ctx:now()`。
- 历史设计口径(7d×0.4 + 30d×0.6 打分 / EMA20+ADX14 趋势 / 前 10 后 10 方向一致性排除)见 `specs/changes/005-market-filter/`。

## 九、测试策略

> ⚠️ 070(2026-12-07)后基线以 `cargo test --workspace` 实跑为准; Web/AI 相关门禁(web_frontend_check.mjs / e2e_web.py / probe_web_ui.mjs / demo_walk.py)已随模块删除下线, 以下基线数字为历史记录。

- 交易流程: BN testnet(demo 环境)真实调用, 禁 mock Exchange 替身、禁假 token、禁主网下单(requirements 第七节硬性纪律)
- 纯逻辑(指标 / 打分 / 参数校验 / 撮合记账 / Rust 策略状态机): 单元测试, 已知向量
- **基线(2026-10-25, 067 时钟预检抗抖动 + demo 真机走查固化后整仓实跑)**: `cargo test --workspace --no-fail-fast` = **1093 passed / 0 failed / 22 ignored**(全目标零失败)。
  - 067 新增测试 5 条(全在 `ricow_engine`): `pick_clock_sample` 3 条(**按 RTT 选**而非"偏差看起来最合理" / 空输入 → `None` / 单样本)+ `clock_samples_agree` 1 条(含边界)。
  - **真机**: demo 测试网(`demo-api.binance.com`)**真实下单闭环全绿** —— 铁证 = 对测试网**签名查询** `openOrders` 返回我们下的那一单(`orderId 13867234208` / `status NEW` / `price 1875.54`), 停机后二次查询 `[]`(干净撤单); 引擎 `submitted=1 canceled=1 下单失败=0` / `tick=17`; 浏览器 `page_errors=0` 且**无 5xx**。走查已固化为 `scripts/demo_walk.py`(退出码 0=全绿 / 1=有 FAIL / 2=环境故障)。
  - 067 撞出**两个真问题**(已修 + 回归护栏): ① **时钟预检把时钟正常的机器误拒** —— 偏差测量的误差**只来自往返不对称 `(B-A)/2`**(量级 ≤ RTT), 而本机到 demo 端点 RTT 在 **1.6~3.6 s** 剧烈波动, 单发采样偶发把真实 ±500 ms 的钟差读成 **+3375 ms**(≈ 当时的 RTT) ⇒ 改为**多组采样取 RTT 最小者**(实测 `rtts=[4038,471,449] skews=[-1275,231,249]` ⇒ 取 **+249 ms**); ② **签名请求跨重试复用已签名 URL** ⇒ `timestamp` 过期 ⇒ 币安 `-1021`(HTTP 400), 现象极具迷惑性(停止**后**那次查询成功、停止**前**那次失败) ⇒ 改为**每次重试重新取时间戳并重新签名**。
  - 门禁六件: `cargo fmt` 0 差异 / `cargo clippy --workspace --all-targets -- -D warnings` exit 0 / `cargo test` 全绿 / `bash scripts/ci_grep_gates.sh` 五条安全红线全绿 / `node scripts/web_frontend_check.mjs` 全绿。
- ~~基线(2026-10-25, 066 市场视图降级 + 065 网络指引后整仓实跑)~~: `cargo test --workspace --no-fail-fast` = **1088 passed / 0 failed / 22 ignored**(全目标零失败)。
  - 065/066 新增测试 9 条: 网络指引 1 条(含"四个作业级渲染点都挂"计数断言) + 市场降级 5 条(纯函数: 全量/默认两种口径**成对**断言) + 前端形态 2 条 + 概览 scope 1 条。
  - **真机**: 065 专项 **12 PASS / 0 FAIL**; 066 专项 **8 PASS / 0 FAIL**; 064 专项 **17 PASS / 0 FAIL**; e2e **460 PASS / 0 FAIL**(用币安官方公共行情镜像 `data-api.binance.vision` 经 `RICOW_BN_BASE_URL` 指向 —— 本机 `api.binance.com` 被代理 502 + DNS 污染); CDP **全绿**。
  - 066 又撞出**三个真问题**(已修 + 回归断言): ① `spot_readable` **取错字段**(用了 `futures_ok` ⇒ "现货失败 + 合约成功"时现货被错标成可读 —— **靠"等价变异是无效变异"这条才发现**: 简化成 `futures_ok` 在所有输入下结果相同, 原断言没有牙齿); ② 降级引入**新的误判**(`ensure_pair_in_scope` 照常判越界 ⇒ 任何交易对都被误判"越界", 用户被引导去改 `show_all_pairs` 而真因是网络 ⇒ 改为"要查的那半不可读就放行"); ③ 概览 `scope` 把降级的**空列表显示成"0 个"** ⇒ `ScopeCounts` 同步带可用性。
  - 065 撞出**一个真问题**: 断言写成 `contains(中文) || contains(英文)` ⇒ 变异掉中文那份时英文还在 ⇒ 仍绿 ⇒ 改成两份**分别**断言("与"不是"或")。
- ~~基线(2026-10-25, 064 概览页补全 + bStock 优势落地后整仓实跑)~~
  - 064 新增测试 9 条: overview 字段恒在 1 条 + 前端形态 8 条(bStock 卡 / 最近操作走聚合端点 / 统计格每格可点 / 告警格取真实门禁 / 重置只回默认值 / 实盘市场列 / **`data-zh` 不许挂有交互子元素的标签** 等)。
  - **真机**: 064 专项走查 **15 PASS / 0 FAIL**; 补充走查(mock `/api/overview` 验 bStock 卡数字一致性, 因本机币安不可达故走 mock)**5 PASS / 0 FAIL**; CDP **156 PASS / 0 FAIL**; e2e 451/18(18 条**全是回测段**, 根因是本机**币安不可达** —— curl HTTP 000, 非产品缺陷)。
  - 064 又撞出**三个真问题**(已修 + 回归断言): ① 把要联网的 `pairs::current_view` 放进 overview 聚合端点 → 币安不通时整页 **HTTP 000(30 秒)**, 违反该端点"小到可以每次进页面都拉"的设计原则 → `timeout(5s)` 包一层, 超时给 `None`, 主计数照常; ② **`data-zh` 挂在有交互子元素的标签上被 `applyLang` 清空**(筛选框从头到尾存在不了且不报错) → 挂内层 `<span>` + 通用扫描断言; ③ 重置参数对"必填无默认值"的键静默不生效(设计如此)但**用户不知道发生了什么** → 补反馈。
- ~~基线(2026-10-24, 063 深度检查 + AI 完整链路真机后整仓实跑)~~
  - 063 新增测试 13 条: 后端 `save_instance` 端点 6 条(未提及字段不丢 / 内置 409 / `script_path` 不被覆盖 / **第一道防线存在性** / 改交易对 / 空交易对 400)+ 策略列表时间字段 1 条 + 前端形态 4 条(策略库单表 / 编辑页双 Tab / 新建实盘表单 / **隐藏 select 必须补 option**)+ 门禁自检 1 条(`sliceBraced` 必须剥注释)+ K 线半开区间 1 条。
  - **真机两路全绿**: e2e **460 PASS / 0 FAIL**、CDP **156 PASS / 0 FAIL** —— 上一轮记的"375/166"与"145/11"是**探针引用了已下线的内置策略**(现货香农网格/配对网格)造不出目标状态, 本轮把探针换成真实内置 id 后全部真跑通; **门禁(N1 冗余副本拒绝运行)因此第一次被真机验证**。
  - 深度检查另挖出**两个产品 bug**(已修 + 回归断言): ① **K 线缓存路径与直连路径行为不一致** —— 区间查询用闭区间而调用方按半开裁剪, `LIMIT` 把预热段第一根挤掉 → 需 aux 预热的策略在缓存命中时恒报"预热段不足"; ② **新建实盘的参数根本没落盘** —— 隐藏 `<select>` 从未填 option, 浏览器把 `select.value` 置空 → 提交按"没选策略"提前返回(症状: 弹窗关了、启动发生了, 只有回读落盘才看得见)。
  - 063 专项走查 v2 **28 PASS / 0 FAIL**(新建实盘/新建策略/修改策略三个功能的完整闭环); **AI 完整链路走查 27 PASS / 0 FAIL**(复制 → 在 Web 界面用 AI「改代码逻辑」真改 → 保存落盘 → 新建实盘带参数 → **用改后代码回测出 21 笔成交**, 证明 AI 写的代码被引擎真跑而不只是编译过)。
  - **AI 链路那轮又挖出两个真问题**(已修 + 回归断言): ③ **默认交易对硬编码 `BTCUSDT`, 与默认配置自相矛盾** —— 默认 `[market].show_all_pairs = false` 时视野里只有股票类, 于是新装用户点「新建策略/复制/新建实盘」一路保持默认提交**必然撞视野门禁**; 门禁是对的(它如实拦住视野外的对), 错的是表单给了一个自己都跑不起来的默认值 → 改为从 `/api/markets`(视野端点)取视野内第一个对, 且**选中策略后**再校验一次并说明「原值 → 现值」; ④ **文案占位符只替换了第一个匹配** —— `String.replace` 只替换首个, 文案里同一占位符出现两次时第二次原样留在界面上(截图里一眼看到 `{0}` 残留) → 改用 `replaceAll`。
  - 变异验证 **8/8 + 7/7 全部被抓住**(第一轮只抓住 2/8 → 断言加强后重跑, 教训见 `specs/changes/063-fmz-aligned-strategy-live/converge.md` §1.5 / §1.75 与 §4)。
- ~~基线(2026-10-23, 062 fmz 风格 Web UI 重做落地后整仓实跑)~~: `cargo test --workspace --no-fail-fast` = **1055 passed / 0 failed / 22 ignored**(全目标零失败)。
  - **别按分项加算**: 062 用 `git stash` 回退到基线逐 target 实读, 得 `ricow` **553 / 1 failed** / `ricow_binance` 71 / `ricow_core` 18 / `ricow_engine` 129 / `ricow_strategy` **277** —— 上一基线记的分解(`ricow_strategy` 290 / `ricow` bin 550)**与实测不符**。基线**一律整仓实跑读出**, 分项只作叙述且要当场验加总(这已是历史上第二次栽在同一处)。
  - **基线里原本有一条红的**: `test_onboard_bar_is_driven_by_server_facts_only` 依赖**精确换行**, 而 `core.autocrlf=true` 让磁盘是 **CRLF**、Rust 字面量是 **LF** → 永远匹配不上。062 改成**按空白切段逐段匹配**, 该条转绿。**新写断言别依赖精确空白**。
  - 062 新增测试 6 条(`overview` 端点 2 / 主题默认档 2 / 导航文案分层 1 / `R.navigate` 自切 1), `ricow` bin **553 → 557**。
  - **真机两路**: e2e `e2e_web.py` **375 PASS / 166 FAIL** —— 166 条是**脚本与内置策略集脱节**的既有失败(`paired_grid` 已改名 `paired_grid-12`、现货 `shannon_grid` 已不在内置集), **与 062 无关**(`git stash` 回基线逐条对比, 两边逐条断言名完全一致); 062 唯一影响的一条是 `主题缺省 dark → light`(Q1 决定的预期变更), e2e 脚本已同步。CDP 真机走查 `scripts/probe_web_ui.mjs` **145 PASS / 11 FAIL** —— 11 条同为 `spacing_pct` 相关的既有失败, **与基线逐条一致**。
- ~~基线(2026-10-18, 059 假绿排查: 安全红线门 / 架构守卫的花括号配平漏扫、前端门 A 段无条件 pass 修掉后实跑)~~: `cargo test --workspace --no-fail-fast` = **1060 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+1**(整仓实跑 1060 − 上一基线 1059), 来自 `architecture_guard` **3 → 4**: `production_lines_survives_braces_inside_string_literals` —— 它锁的是本轮查出的**假绿**: `brace_delta` 朴素地数 `{`/`}`，`#[cfg(test)]` 块里只要有一句 `format!("{")`，`skip_depth` 就永不归零，**该块之后的生产代码被整段静默吞掉**，架构守卫从此对那个文件失明(而且"测试写得越多越容易失明")。同一种错法在 `scripts/ci_grep_gates.sh` 的 `non_test_lines` 里也有一份，已一并修。其余 target **实测** 一字未变(`ricow` bin 550 / `ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 290 / `ai_live_smoke` 3 通过 + 9 ignored)。当前分解 550+3+67+18+128+290+4 = **1060**, ignored 分解 1+9+0+3+3+1+2+0+0+2+1+0 = **22**, 与总数自洽。
- ~~基线(2026-10-18, 058 kill switch 的 Web 端入口 + AI 按资金量给建议 落地后实跑)~~: `cargo test --workspace --no-fail-fast` = **1059 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+3**(整仓实跑 1059 − 上一基线 1056), 全部来自 058 的 `ai::provider::tests`(`ricow` bin **547 → 550**): 本金必须进提示词 / 拿不到本金不许编数 / 档位知识只判可行性不做投资判断; 其余 target **实测** 一字未变(`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 290 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。当前分解 550+3+67+18+128+290+3+3 = **1059**, 与总数自洽。
  > **1059 撞号提醒**: `specs/roadmap.md` 上一轮曾把 1059 订正掉(那是按分项加算算出的错值, 真实值 1056)。058 这次**真跑读出**恰是 1059 且双向闭合 —— **巧合撞号, 不是回到那个错值**。
- ~~基线(2026-10-18, 056 + 057)~~: = **1056 passed / 0 failed / 22 ignored**。
  增量 = **+16**(整仓实跑 1056 − 上一基线 1040), 与本轮同源: `ricow` bin 与 `ricow_strategy` 两处增长 —— `ricow_strategy` **282 → 290**(+8 = 057 名义护栏 8 条: 上限 / 边界含等号 / 权益取不到放行 / 权益非正放行 / 数量级笔误 / 报价资产后缀匹配 / 频率优先于名义 / 报价资产识别不到放行), `ricow` bin **→ 547**(含 056 启动闸 3 条 + 057 kill 报告 2 条 + kill 短语 1 条 + `StopAll` 协议 2 条 + 端点守卫); 其余 target **实测** 一字未变
  (`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。当前分解 547+67+18+128+290+3+3 = **1056**, 与总数自洽。
  > **订正 (2026-10-18)**: 本节原记 **1040 / bin 538 / strategy 282**, 是 054 时的值, 未随 056/057 回填(同段落的 e2e 数却已是 458 —— 区块内部本就不自洽)。现按 `cargo test --workspace --no-fail-fast` 与 `cargo test -p ricow` 实读校正。`specs/roadmap.md` 曾按加算写成 1059/+19, 亦已订正为 1056/+16。
  > **一条新纪律**: 上一基线 1040 自己的分解 `538+67+18+128+282+3+3 = 1039`, **差 1** —— 说明"按分项加算"这条路径历史上就出过错。**基线数字必须整仓实跑读出**, 逐 target 分解只作辅助叙述, 且要当场验一下分项目加是否等于总数。
  同口径真机(056/057 后): 官方冒烟 `e2e_web.py`(干净 root + 无 AI 密钥 + `show_all_pairs=true`) **458 PASS / 0 FAIL**(与 054 同基线, 零回归); CDP 真机走查 `scripts/probe_web_ui.mjs` **全绿**(另 1 条 NOTE = `/favicon.ico` 404)。注意 **054 时的 `100 PASS / 0 FAIL`** 是那一轮的数, 本轮不再以数字声明 —— 探针含循环复用与 `checkNoErrors` 聚合, 静态调用数 ≠ 运行期 PASS 数。
  同口径真机: 官方冒烟 `e2e_web.py`(干净 root + `show_all_pairs=true`) **458 PASS / 0 FAIL**(较 053 的 388 **+70**, 054 新增 L 段 50 条: 风险档位表 / 生成端点校验 / `mode=random` 被拒 / `origin=ai` 落盘与徽章 / 前端接线); CDP 真机走查 `scripts/probe_web_ui.mjs` **100 PASS / 0 FAIL**(较 86 **+14**; 054 段为**行为级**断言: 真点开 AI 生成弹窗、断言档位下拉选项**等于**后端 `/api/strategies/risk-profiles` 的键、档位含义文案含数字、自定义档行真的出现, 再建一个 `origin=ai` 探针策略并写摘要, 断言详情页真的渲染出「这份策略在做什么」与「AI 生成」徽章)。
  本轮是**审计整改**: 对「AI 生成的策略能不能给一个普通投资者拿去配量化」做多角度审核, 落下 15 条缺陷、分四轮 42 项任务。
  四条主干: ① **P1 生成即验证** —— Web 单发生成此前**完全不回测**(与对话路径割裂, 审计 #1), 现在用同一份**未落盘**的代码
  跑一次真实 K 线回测, 结果随产物回前端。② **P2 结构化投资输入** —— 「我想稳一点」此前原样进提示词、对模型无约束力(审计 #2);
  现在本金 + 风险档位**必填**, 档位表(`web/strategy_io/risk_profile.rs` 单点定义)把档位落成数字, 本金写进 `[backtest].initial_cash`。**真跑对照**(同一句话 + 同一笔 10000 U, 只换档位): 间距下限 **0.8%(保守) vs 0.4%(激进)** / 单笔 **8% vs 45%** / 回撤目标 **10% vs 35%** / 加仓层数 **4 vs 8**, 且两份代码不逐字相同 —— 档位不只进了提示词, 真落进了代码。
  ③ **P3 样本外与 walk-forward** —— 按**时间顺序**前 70% / 后 30% 切分(`mode=random` 在校验层直接拒: 会制造前视偏差,
  违反 `backtest.md §一`), 并给逐段推进的 walk-forward。④ **P5 收尾** —— lint 第六类(**只警告不拦截**)、影响评估改用
  `paramDiffs()` 判据(手动改参也能评估)、生成时一并产出 `summary` 与参数中文名、`read_doc` 分片、帮助层「平台不代做风控」。
  **真跑发现并修掉的两处**: ① 验证回测此前 `cash: None`, 一律按默认 10 万跑, 而提示词说的是用户填的本金
  (填 1 万却看到 10 万的成交与盈亏) —— 已改成按用户本金跑, 并抽 `verify_spec` 纯函数加单测钉住。② `strategies.js` 的
  `skipBox` TDZ: `const` 初始化前被引用, AI 生成弹窗一打开就 `ReferenceError` —— 四道静态门全绿, 只有 CDP 抓得到。
**055 复审的另外四条(B3–B6)也已全部落地**: ① **B3 档位目标事后核对** —— 档位此前只对模型有约束力, 生成完界面只把实测回撤显示成一个红数字, 从不说「你选的是 10%, 实测 25%, 未达到」; 现在紧贴指标卡给出目标/实测/判语(只核最大回撤 —— 其余档位项在回测指标里没有对应数字, 凑就是编造; 拿不到实测值就不摆核对框)。② **B4 lint 整份级警告独立配额** —— 8 条上限原本同时管逐行与整份级, 十行 config_f64(...) or ... 就能把「这份脚本会下单但没有任何止损线索」挤掉; 现在上限只管逐行, 整份级先算先放、排第一。③ **B5 AI 请求总超时** —— reqwest 默认不设超时, 上游一挂起页面就一直转圈(真跑实测 900s/1500s 无响应); 现在每次调用外套 300 秒总超时(可配 [ai].timeout_secs), 且超时**不重试**(一次就 300 秒, 重试三遍没人等得起)。④ **B6 两条生成路径口径对齐** —— 对话路径的 preview_strategy 此前**没有本金入参**, 助手问到了也没处传, 回测一律按默认 10 万跑; 现在新增 initial_cash(落到 params.cash, 与 CLI --param cash= 同一条链路), 没传时回包如实写明「这是默认本金, 不是你的资金规模」。
  见 `specs/changes/054-ai-strategy-flow/`。
- **前基线(2026-10-12, 053 改参数未保存提示 + 改动前后对比后实跑)**: `cargo test --workspace --no-fail-fast` = **1001 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+1**, 与本轮同源: `ricow` bin **499 → 500**(`ai::provider::tests::test_assess_preamble_states_benchmark_and_ratio_caveats` ——
  锁住评估提示词里「基准从首次成交起算」「成交极少时比率指标失真」两条口径); 其余 target 一字未变
  (`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 282 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。
  同口径真机: 官方冒烟 `e2e_web.py`(干净 root + `show_all_pairs=true`) **388 PASS / 0 FAIL**(较 052 的 381 **+7**, 新增 7 条
  053 静态断言); CDP 真机走查 `scripts/probe_web_ui.mjs` **86 PASS / 0 FAIL**(较 75 **+11**; 053 段为**行为级**断言:
  真把参数值改掉并派发 `input` 事件, 再断言「参数未保存」提示亮起、改动面板同时含改前改后值、一键还原后值退回且提示消失)。
  本轮两件事: ① **修缺陷** —— `updateDirty` 此前只比代码编辑器, 改了参数(手动或 AI 改)**界面完全不提示**,
  而回测又能拿表单值跑出结果(用户原话「AI 修改策略以后…需要点击保存吗」即由此而来)。修法 = 参数基线(渲染时取、
  保存后推进)+ 行内「原 X → 改为 Y」+ 卡片顶部改动对比清单(放 `#sg-params` 外, 免被 `innerHTML=""` 抹掉)+ 一键还原;
  判据统一为**与基线比字符串**。② **真跑后修提示词** —— 用真实密钥跑通 N3 多轮改参 + 影响评估后发现 `ai-assess`
  把「两次基准收益不同」误判成「数据口径不一致」, 实为**设计**(基准从**首次成交**起算, 见 `ricow_strategy/src/backtest.rs:1491-1495`),
  且把成交 3 笔时失真的夏普 −737 当成重大恶化; 两条口径已写进 `AI_ASSESS_PREAMBLE`。见 `specs/changes/053-param-unsaved-hint/`。
- **前基线(2026-10-12, 052 策略配置断层修复 + N1/N2/N3 追加需求后实跑)**: `cargo test --workspace --no-fail-fast` = **1000 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+17**, 与本轮同源: `ricow` bin **482 → 499**(`web::strategy_io::tests` 的 N1 删除候选集合 + N2 留空可保存 + N3 `cap_history` / `split_advice_and_json` / `diff_params` / `metrics_brief` / `changed_lines` / `ai_assess` 离线守卫 / `ai_edit_params` 接受 `history` 等); 其余 target 一字未变
  (`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 282 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。
  同口径真机: 官方冒烟 `e2e_web.py`(干净 root + `show_all_pairs=true`) **381 PASS / 0 FAIL**(较 052 第一批的 329 **+52**, 新增断言字样逐条 `grep` 均为 1; **零 FAIL** —— 此前 372 PASS / 9 FAIL 的**两个**根因(本机 `api.binance.com` 不可达 + `show_all_pairs=false` 时 `ETHUSDT` 不在视野)在网络恢复与视野放开后**全部翻绿**, 与代码无关); CDP 真机走查 `scripts/probe_web_ui.mjs` **75 PASS / 0 FAIL**(较 65 **+10**)。
  前端静态门 `scripts/web_frontend_check.mjs` 新增 **G 段同名碰撞**(字典块内重复键 / 同文件内重复 DOM id 字面量) —— 这类缺陷"语法合法、双语齐、引用有定义", 四道静态门结构上抓不到。见 `specs/changes/052-webui-strategy-config/`。
- **前基线(2026-10-11, 052 第一批：`copy_from` / `extract-params` / `ai-edit?mode=params` 后实跑)**: `cargo test --workspace --no-fail-fast` = **983 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+17**, 与本变更同源: `ricow` bin **465 → 482**(`strategies::params` 静态提取 7 例 + `web::strategy_io::tests` 的 `copy_from` / `derive_manifest` / `parse_ai_mode` / `keep_manifest_params` / `extract_json_object` / `extract_params` 端点 / `ai_edit_params` 离线护栏等 10 例); 其余 target 一字未变
  (`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 282 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。
  同口径真机: 官方冒烟 `e2e_web.py`(干净 root, `show_all_pairs=true`) **329 PASS / 0 FAIL**(较 051 的 283 **+46**, 新增断言字样逐条 `grep -cF` 均为 1); CDP 真机走查 `scripts/probe_web_ui.mjs` **65 PASS / 0 FAIL**(较 43 **+22**)。见 `specs/changes/052-webui-strategy-config/`。
- **前基线(2026-10-11, 051 架构与代码审核整改后实跑)**: `cargo test --workspace --no-fail-fast` = **966 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+5**, 与本变更同源: `ricow` bin **460 → 465**(`web::backtest_jobs`: panic 转 error 的 `guarded()` 保险丝 / 根目录脱敏 / 内部键统一闸; `commands::backtest`: CPU 段 `block_in_place` 的两种 runtime 分支); 其余 target 一字未变
  (`ricow_binance` 67 / `ricow_core` 18 / `ricow_engine` 128 / `ricow_strategy` 282 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。
  同口径真机: 官方冒烟 `e2e_web.py`(干净 root, `show_all_pairs=true`) **283 PASS / 0 FAIL**(日志含本轮新增的「POST 写端点 401 矩阵」断言字样); CDP 真机走查入库为 `scripts/probe_web_ui.mjs` **43 PASS / 0 FAIL**。见 `specs/changes/051-audit-remediation/`。
- **前基线(2026-10-10, Web UI 帮助计划 A–D 批次后实跑, 当时未单独记档, 由 051 起点反推)**: **961 passed / 0 failed / 22 ignored**。
  较 044 的 838 = **+123**: `ricow` bin **434 → 460**(+26) + `ricow_binance` **62 → 67**(+5) + `ricow_engine` **119 → 128**(+9) + `ricow_strategy` **199 → 282**(+83)。
- **前基线(2026-10-07, 044 Web UI 体验补强后实跑)**: `cargo test --workspace --no-fail-fast` = **838 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+2**, 与本变更同源: `ricow` bin **432 → 434**(`web::assets`: markdown 渲染器仅产 DOM / 加载顺序 `markdown.js` 先于 `chat.js`); 其余 target 一字未变
  (`ricow_binance` 62 / `ricow_core` 18 / `ricow_engine` 119 / `ricow_strategy` 199 / `architecture_guard` 3 / `ai_live_smoke` 3 通过 + 9 ignored)。
  同口径真机: 官方冒烟 `e2e_web.py` **两种形态各 181 PASS / 0 FAIL**(内嵌 / `--web-assets-dir`); CDP 真机走查「问题 0 条」。
- **前基线(2026-10-07, 043 token 载体兜底后实跑)**: **836 passed / 0 failed / 22 ignored**。
  增量 = **+1**: `ricow` bin **431 → 432**(`web::assets` 锁「meta 载体存在 + 读取方真读它 + 替换后内容正确」)。同口径冒烟 **167 PASS / 0 FAIL**(较 042 的 159 增加 B2 段 8 条)。
- **前基线(2026-10-07, 042 策略视图拆分后实跑)**: **835 passed / 0 failed / 22 ignored**。
  增量 = **+1**: `ricow` bin **430 → 431**(`test_strategy_shell_loads_before_its_parts` —— 比对下标而非字符串)。同口径冒烟 **159 PASS / 0 FAIL**(较 041 的 144 增加 15 条)。
- **前基线(2026-10-07, 041 前端开发回路后实跑)**: **834 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+5**, 与本变更同源: `ricow` bin **425 → 430**(资产表自检 / 目录启动校验 / 默认内嵌 / 两条端到端); 其余 target 一字未变。
- **前基线(2026-10-07, 040 行情实时化后实跑)**: **829 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+17**, 与本变更同源: `ricow` bin **411 → 425**(+14: `web::realtime` 的订阅复用 / 租约与生命周期 / 死条目不复用 / 就绪窗口与按路隔离 / 帧口径与 20 档截断) +
  `ricow_binance` lib **59 → 62**(+3: `parse_kline_frame` 现货帧 / 合约帧 / 拒非 kline 与非对象); 其余 target 一字未变。
- **前基线(2026-10-06, 039 Web 图表能力补强后实跑)**: `cargo test --workspace --no-fail-fast` = **812 passed / 0 failed / 22 ignored**(全目标零失败)。
- **前基线(2026-10-06, 038 P1 健壮性加固后实跑)**: `cargo test --workspace --no-fail-fast` = **806 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+45**, 与本变更同源: `ricow` bin **382 → 407**(+25: `commands::align` 的汇总/窗口/渲染 + `supervisor::server` 的重启判定/退避/配置读取/停机收摊 + `web::metrics` 的渲染/转义/空快照/token 门 + `supervisor::procs` 子进程 stdin 停机链路的跨平台覆盖 4) +
  `ricow_strategy` lib **184 → 197**(+13: `gaps.rs` 缺口检测 8 + `backtest.rs` 限价穿透 5〔默认 0 仍触及即成交 / 正穿透拒绝只触及 / 真穿过按原始限价成交 / 卖侧对称 / 市价单单独计数〕) +
  `ricow_engine` lib **112 → 119**(+7: `latency.rs` 的延迟分位数); 其余 target 一字未变
  (ricow_binance 59 / ricow_core 18 / `architecture_guard` 3 / `ai_live_smoke` 3)。
  > 收敛期自查修掉的问题(全部在实现期暴露, 未进入提交): ① `check_keys` 的类型表漏了 `[supervisor]` 的两个整数键, 用户照模板写 `max_retries = 3` 会被回一句"必须是字符串";
  > ② `/metrics` 的 `ricow_daemon_up` 只有 HELP 没有 TYPE(Prometheus 侧解析不完整); ③ 一条标签转义断言写错(`!line.contains("x\"")` 会误报合法输出), 换成"样本行只有一条且以值收尾";
  > ④ 停机收摊测试的替身子进程只在 `#[cfg(unix)]` 分支创建, windows-latest 上 `graceful` 恒为 0 —— 测试成了平台相关, 改成两平台各一份(且 stdio 全 `null`, 不建匿名管道);
  > ⑤ **同源缺口一并收口**(同日, 承接 231 归因复核): `supervisor::procs` 的 `stop_instruction_and_wait_exit` / `wait_exit_times_out_without_exit` **同样是** `#[cfg(unix)]` —— 「停机指令 → 优雅退出」这条链在 Windows 上**零覆盖**, 而 CI 是三平台矩阵。改法: 平台分支写 **`#[cfg(not(windows))]`** 而不是 `#[cfg(unix)]`(门开得更宽, 不会再出现"某平台被悄悄排除"); 替身两平台各一份(Windows 用 `cmd /V:ON` 的 `set /p` 读一行 —— **不能**用 `findstr`, 它要读到 EOF 才退, 与"生产靠子进程读到那一行就退"不同构); 超时用例改成"让子进程**阻塞在 stdin 上**", 不再依赖平台自带的计时命令。子进程 stdin 一律优先走 **`std::io::pipe()`**(Win32 `CreatePipe`)而非 `Stdio::piped()`: 后者的 NT 具名管道路径在受限进程树内会被注入 DLL 拦掉 231, 一旦只能用它这条链就永久测不到。`request_stop` 的生产路线(`Stdio::piped()` → `ChildStdin`)必须保留, 故设**三道闸的精确跳过**(只认 231 / 跳过前做正对照 / 明确打印), CI 与用户终端真跑其断言; 并在生产侧抽出 `write_stop` 一行缝(公开签名不变), 使"指令原文 + **flush 必被调用** + 写失败冒泡"可用普通 `Write` 直测。`ai_live_smoke` 的两例也从**文件句柄**改回**真管道**, 与用例名里的 "piped" 名实相符。
- **前基线(2026-10-06, 037 实盘资金安全加固后实跑)**: `cargo test --workspace --no-fail-fast` = **761 passed / 0 failed / 22 ignored**(全目标零失败)。
  增量 = **+25**, 与本变更同源: `ricow` bin **370 → 382**(+12: `commands::exposure` 聚合视图的渲染/过滤/显示宽度对齐) + `ricow_engine` lib **99 → 112**(+13: `exposure.rs` 的组合敞口聚合, 含跨策略对冲/模式隔离/名义低估标记/顺序稳定); 其余 target 一字未变
  (ricow_binance 59 / ricow_core 18 / ricow_strategy 184 / `architecture_guard` 3 / `ai_live_smoke` 3)。
  > **如实**: 同口径上次记为 670(2026-10-05)。670 → 736 的差额来自 **2026-10-06 的四笔审计加固提交**(三梯队 + 中危 ×2 + 低危收尾, 见 `git log 8bbecd3` 起), 那几轮只写了提交说明、**未单独记基线**, 故此处以 736 为 037 的起点。
  门禁五件: `fmt --all -- --check` 0 差异 / `clippy --workspace --all-targets -- -D warnings` exit 0 / `cargo deny --locked check` 全绿 / `bash scripts/ci_grep_gates.sh` 五条安全红线全绿 / `architecture_guard` 三条用例全绿。
- **前基线(2026-10-03, 035 工程底座加固后实跑)**: `cargo test --workspace --no-fail-fast` = **642 passed / 22 ignored**(另有 2 例 `ai_live_smoke` **本机 agent 进程树环境性失败**(**非沙箱**, 归因订正见 `roadmap.md` 2026-10-05/10-06 两条): `ERROR_PIPE_BUSY(231)`, 非代码缺陷; 真机终端为全绿)。
  门禁: `fmt --check` 0 差异 / `clippy --workspace --all-targets -D warnings` 0 / `cargo deny --locked check` 全绿(许可证白名单 + 已知漏洞 + 重复版本 warn + 来源禁未知) / `bash scripts/ci_grep_gates.sh` 五条安全红线全绿(AI 工具层零落盘 · 明文密钥不进日志 · 无调试残留 · `execute_strategy` 调用点白名单 · **生产代码不得对 `Instant` 做裸减法**〔红线 5, 2026-10-06 加: Windows 单调时钟锚在开机时刻, 往回减大 Duration 必 panic, windows-latest 曾因此固定红〕; 按 `#[cfg(test)]` 配平跳过测试代码)。
  CI 矩阵 ubuntu + windows + **macOS**(发布了 macOS 产物就必须测); `release.yml` 去 PR 触发(dist 持久开关在 `dist-workspace.toml` 的 `pr-run-mode`)。
- 前基线(2026-09-24, paired_grid 新增后实跑): `cargo test --workspace` = **544 passed / 0 failed / 22 ignored**(ignored 仍为需真实外部环境的联调用例, 不 mock 替代; paired_grid 新增 4 条集成测试: ATR 未就绪不动 / 激活建仓与上下单结构 / 配对卖价恒>买价 / 连续下跌 flag 为负)
- 历史基线(2026-09-15, 021 clippy 清零后): 339 passed / 0 failed / 12 ignored; 更早(2026-09-13, 018 实施后): 308 passed / 0 failed / 11 ignored(ignored = 需真实外部环境的联调用例, 不 mock 替代; 构成: BN demo 现货 4 + 合约 5 + Nasdaq 冒烟 2)
- 实盘链路真实验证(011 demo 现货 / 012 demo 合约): 用户流订阅 → 真实下单 → 成交回写落库 → 停机撤单兜底/平仓 → 交易所侧零残留(合约含 one-way 与 hedge 双向); 记录见 `specs/testnet.md`
- 账目类数字(SQLite `SUM`)须在 Rust 侧用 `Decimal` 聚合: SQL 的 INTEGER 兜底可击穿 f64 解码(崩溃), REAL 往返会污染小数(012 实测)

## 十、技术选型

| 组件 | 选型 |
|:--|:--|
| CLI | clap v4 |
| 异步 | tokio + reqwest + tokio-tungstenite |
| 存储 | SQLite(sqlx 0.8) |
| 脚本 | ~~mlua 0.11(Lua 5.4, vendored)~~ —— 070 删除, 策略为 Rust 原生代码(`ricow_strategies`) |
| 指标 | ta 0.5 |
| 数值 | rust_decimal(金额/价格) |
| 密钥 | 单一配置文件 `ricow.toml`(明文; Unix 0600 / Windows 仅当前用户 ACL; 取舍理由见 §七 与 README) |
| AI 助手 | ~~rig 0.42(`rig-core`/`rig-agent`)~~ —— 070 删除(内置 Web UI 同批下线); rustls crypto provider 进程启动时显式安装保留(依赖图内 aws-lc-rs 与 ring 并存时, 用户数据流 WS 会在建 TLS 时 panic) |

## 十一、CLI 残留与文档-实现缺口

### 已清理(2026-09-12, 随 008 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| 1 | `backtest --market` 帮助文本含不可用的 `us` | ✅ 帮助文本改为 `spot\|futures` |
| 2 | `backtest --dump-dir` 无消费方 | ✅ 删除该参数 |
| 3 | `scan` 帮助文本写 `横截面选币 (P2 骨架)` | ✅ 改为现状描述 |
| 4 | `ctrl.rs` 全部转发 systemctl(非 Linux 不可用) | ✅ 重写为 daemon 控制通道客户端 |
| 5 | `logs` 为空壳 | ✅ 实装(`logs/<name>.log` + `--follow`) |
| 6 | `on_stop` 已承诺但 run 循环未调用 | ✅ 接线并区分"策略是否实现清理" |
| 7 | `insert_fill` 无生产调用点(成交不落库) | ✅ run 循环接线, `strategy_id` = 策略名 |

### 已清理(2026-09-13, 随 011 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| B | `live_enabled=true` 的配置仍按 Dry Run 运行 | ✅ 实盘运行器落地; 启动门禁双条件(配置 **且** `--live`), `list/info` 不再提示"仅 Dry Run 可用", 改为提示"启动需 --live" |
| C | 实盘撤单兜底未实现 | ✅ 停机清理实现: `get_open_orders` → 按 `<策略名>-` 前缀过滤 → 逐个撤(单个失败不中断) → 复查残留如实上报; `stop --close-all` 另可市价平仓 |
| D | `ricow info` 无实盘持仓/挂单/余额视图 | ✅ `info` 对声明实盘的策略查交易所实时快照(查询失败如实标注为"未知", 不显示陈旧值) |
| E | 现货用户流 legacy listenKey 已失效 | ✅ 改走现货 WebSocket API `userDataStream.subscribe.signature`(币安 2026-02-20 下线 legacy listenKey, 实测 410 Gone); 顺带修 demo WS host 映射与现货 `executionReport` 事件解析 |
| F | 合约下单丢弃调用方 `client_order_id`(F1) | ✅ 合约客户端改用传入值(缺省才生成), 与现货一致 |

### 仍存(待后续变更)

| # | 项目 | 说明 |
|:--|:--|:--|
| A | ~~`dry_run_started_at` 字段无消费方~~ | ✅ 随 002 落地: 首次 Dry Run 启动写入(ISO8601), 实盘启动按 `params.min_dry_run_hours`(默认 24h)核验 |

### 已清理(2026-09-13, 随 012 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| G | 合约实盘(USDT-M)未实现 | ✅ `BnFuturesExchange` 落地(`Exchange` 适配 + `fstream` WS 盘口/增量合并 + listenKey 用户流); hedge 定向持仓与 one-way/hedge 平仓参数实测通过 |
| H | 平仓单号超 36 字符被交易所拒 | ✅ `close_client_order_id()` 生成端截断并保留归属前缀(实测 `Client order id length should be less than 36 chars`) |
| I | `ricow info` 无成交策略时 panic + 手续费 f64 噪音 | ✅ `fill_stats` 改 Rust 侧 `Decimal` 精确聚合(单查询), 单测覆盖无成交/零手续费/小数三类 |

### 已清理(2026-09-13, 随 013 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| J | 合约记账为"按对共享钱包", 与真实"按侧独立逐仓"不符(真实清算实测推翻) | ✅ 钱包按侧寻址(`pair\|long`/`pair\|short`, one-way 退化 symbol 级)+ hedge 按侧独立强平 + 两侧资金费独立结算 |
| K | 资金费结算时点与 interval 相关(L1)/ 尾 bar 不结算(L2) | ✅ `funding_settlements_in_bar`(与 interval 无关, 结算点不重不漏)+ `finalize()` 收尾补结算 |

### 已清理(2026-09-13, 随 014 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| L | 实盘资金费不入账(长期持仓成本漏计) | ✅ 以交易所账单为准(`GET /fapi/v1/income`)+ `funding_fees` 表(`tran_id` 幂等)+ 启动/30min/停机前增量拉取(水位 = `MAX(funding_time)`); `info` 显示累计资金费 |
| M | 杠杆持仓的强平风险不可见 | ✅ `liquidation_distance` 纯函数 + 快照/成交后刷新时低于阈值(默认 15%, params `liq_warn_pct`)告警; 缺强平价标"未知"; **只提示不动作** |
| N | 合约 `Exchange` 无资金费接口 | ✅ trait 新增 `funding_income`(默认实现空, 现货零改动) |

### 已清理(2026-09-13, 随 003 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| O | 熔断/成交/强平/残留等高风险事件只落本地日志(product.md §三.4 的承诺未兑现) | ✅ 出站通知(`ricow_engine::notify`): 用户自选 webhook + 事件白名单/限速/去重 + 失败只 warn 不反压循环; 配置走 params, 默认关闭。**熔断事件已于 2026-09-15 随 020 删除**(现行 3 类: 成交 / 接近强平 / 停机残留) |

### 已清理(2026-09-13, 随 017 实施一并处理 — dogfood 实测发现)

| # | 残留 | 处置 |
|:--|:--|:--|
| R | 现货停机 `stop --close-all` **静默不平仓**(报告"无持仓", 账户实际持有 2.016 ETH) | ✅ 012 起清理用 `get_positions_directional`, 而现货实现 `get_position` 恒返回 None → 清理与残留复查的持仓源**按市场分支**(现货走引擎侧 `spot_position_of`, 与成交后刷新同源) |
| S | 现货成交后**只刷持仓不刷现金** → 策略按 equity 决策时以为"只有币没有钱", 每 tick 再卖一半, 几何级数清仓 | ✅ 现货分支补刷 base+quote 余额(失败只 warn); 实测修复前 `提交订单=216/成交=8/持仓清空` → 修复后 `提交订单=1/成交=2/残留 0.000058` |
| T | 成交回写(异步用户流)窗口内**重复下单**(同价同量 1.4s 内 3 次) | ✅ 实盘下单批次出现成交即立刻对齐快照(`refresh_positions`), 闭合窗口 |

### 已清理(2026-09-13, 随 002 实施一并处理)

| # | 残留 | 处置 |
|:--|:--|:--|
| P | 引擎侧建策略链路完整但**无 CLI 入口**(AI 客户端无法提交, 用户只能手写 TOML) | ✅ `ricow create` + `ricow deploy`(批准复用既有 `ricow approve`); 部署物 = `<name>.toml` + `<name>.lua`, 同名拒绝覆盖, 路径穿越拒绝 |
| Q | `dry_run_started_at` 无生产方也无消费方 | ✅ 见 §十一 A |

> 另记: `ricow_engine` 仍 `pub use` 组合回测三函数(`run_portfolio_backtest` / `build_daily_ticks` / `build_interval_ticks`),
> 当前仅被单测(`backtest_runner.rs` 内)使用 —— 属 2026-09-11 / 2026-09-12 两次明确保留的通用能力(见 roadmap "已终止的探索"),
> **不按死代码删除**; 暂无内置策略消费者(`bs_rs_rotation` 已于 2026-09-12 未实施即终止)。
