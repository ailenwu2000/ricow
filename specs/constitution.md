# ricow 项目宪法

**版本**: 1.3.1 | **批准日期**: 2026-09-01 | **最后修订**: 2026-12-27

> 修订记录:
> - 1.0.1 (2026-09-12) — 原则三测试纪律去 HL(移除 Hyperliquid 适配, 见 `specs/changes/009-remove-hyperliquid/`)。
> - 1.1.0 (2026-09-15) — **项目更名 locus -> ricow**(仓库/二进制/crate/环境变量/配置与数据文件名统一; git 历史不继承, 见 `specs/roadmap.md` 更名注记);
>   原则四补充"根级对外文档"的语言分工; 文档体系承认仓根开源文件与 `.github/` 的职责; 新增「分支与发布」章。
> - 1.2.0 (2026-09-29) — **安全要求章确认渠道由 2 个增至 3 个**: 新增 Web 渠道确认规则(页面显式交互承载普通写操作确认; live 仍逐字长短语), 依据 `specs/changes/032-web-ui-console/spec.md` FR-027~029。
> - 1.3.0 (2026-12-07) — **070 重大转向**: 策略层由 Lua 脚本改为 Rust 原生实现(原则二重写); AI 助手 / 策略编写部署链 / 内置 Web UI 删除, Web 渠道确认随之下线; 接口契约唯一权威改为 `specs/strategy-api.md`。
> - 1.3.1 (2026-12-27) — **文档清理**: 已废弃的 Lua 契约 `specs/lua-api.md` 与已下线体系(AI 助手 / 内置 Web UI / 已下线策略)的 40 个变更档案删除(历史见 git); 文档树表述同步去掉 lua-api 注记。

## 核心原则

### 一、完全本地化
私钥不出本机; 行情/策略/密钥/数据全在用户机器上; 无云端依赖、无遥测、无自动更新。
网络仅访问交易所 API(用户自配 LLM API 随 070 删除 AI 助手而下线)。

### 二、策略层 = Rust 原生代码(070 修订)
策略 = `Strategy` trait 的 Rust 实现, 内置于 `ricow_strategies` crate、经工厂注册表登记, 引擎按 `StrategyResolver` 装载(原 Lua 脚本体系与 exec 组件已于 070 整体删除)。
内置策略编译期进二进制(2026-12-14: 旧内置 `neutral_grid_futures` / `shannon_one_way_grid_futures` / `shannon_two_way_grid_futures` / `lock_grid_futures` 因实现缺陷全部下线; 2026-12-17 起注册 `pmm_simple_futures`); 用户只做配置与运行, 新增策略 = `ricow_strategies` 新模块 + 注册表加一行, 引擎/CLI 零改动。
**架构铁律(最高约束)**: 项目只提供策略的运行环境与数据 API, **所有交易逻辑都在策略(Rust 代码)中**; 引擎(`ricow_engine`)/ CLI / 绑定层**零策略参数名**(策略参数只能由策略自己经 `ctx.config()` 读), 数据由策略 `need_klines` 声明、引擎按声明供给(声明式、无前视), 由 `crates/ricow_strategy/tests/architecture_guard.rs` 机械锁死; 以后任何修改不得破坏此分层。详见 `specs/strategy-api.md` 与 `specs/architecture.md` §四。

### 三、测试纪律(不可协商)
交易流程(下单/撤单/成交/持仓/风控)必须用 testnet 真实调用:
BN 币安 demo 测试网(`demo-api.binance.com` 现货 / `demo-fapi.binance.com` 合约, 见 `specs/testnet.md`); 禁 mock Exchange 替身、禁假 token、禁主网下单测试。
纯逻辑(指标/打分/参数校验)用单元测试(已知向量), 不属 mock。

### 四、产物一律中文
本仓库所有 spec / plan / tasks / checklist / roadmap 文档一律中文。
代码注释与提交信息中文; 英文仅保留技术名词与命令。
**例外(2026-09-15 增补)**: 面向仓库外读者的根级文件可用英文或双语 —— `README.md` 英文(对外门面)、`README_zh.md` 中文;
`CONTRIBUTING.md` / `SECURITY.md` / `CODE_OF_CONDUCT.md` / `.github/` 下的模板以中文为主(可附英文摘要)。
spec-kit 命令模板保持官方英文逻辑, 产物由本宪法与 zh preset 保证中文。

### 五、少而精(YAGNI)
只做必要功能; 不做多余的事情; 架构参数基于数据源实测精确设定, 不留无依据的保守余量;
拒绝过度设计; 死代码必删不留回退。

## 对话与变更纪律

- 实事求是: 用户提议不好时直接拒绝并给更优方案; 用户确认要做某件事时会说明原因, 不完全确认时以讨论为主不修改文件。
- 代码修改前先出审查计划再执行, 严格只改相关代码, 不顺手重构。
- 部署/系统级操作与破坏性删除由用户自执行, agent 只给步骤不代跑。
- git 提交: 用户明确说"提交"才可 commit, 严禁主动提交。
- 问题排查: 线上/运行时问题先查根因(配置/环境/日志)再决定是否改代码。

## 文档体系(唯一权威)

- `specs/` 是**唯一文档树**: constitution(本文件)/ product / architecture / backtest(回测规范)/ strategy-api(策略与界面接口契约, 070)/ roadmap 为系统级 spec(living spec, 小更新直接演进, 大变更走变更流程); `specs/testnet.md` 为测试网环境与凭据记录(仅测试网, 已授权入库); `specs/research/` 为调研档案(证据与结论留档, 已定稿不回改); `specs/strategies/` 为内置策略说明文档(面向界面开发者与产品经理, 与 manifest 由 `doc_guard` 测试对齐); `specs/changes/<feature>/` 为变更档案。
- 变更档案须齐 spec.md / plan.md / tasks.md, 收敛后加 converge.md; 计划产物不留在 `specs/` 之外的临时目录(2026-09-11 澄清, 因 005/006/007 计划曾只落在 `.hermes/plans/`)。
- 系统级 spec 的"现状描述"必须与代码一致: 每次变更收尾(converge)时同步复核 architecture / strategy-api / backtest 中受影响章节与测试基线数字。
- `AGENTS.md` 仅为 Hermes 入口指针, 内容单一来源 = 本文件。
- **仓根开源文件(2026-09-15 增补)**: `README.md` / `README_zh.md` / `CONTRIBUTING.md` / `SECURITY.md` / `CODE_OF_CONDUCT.md` / `LICENSE` / `.github/`(CI、issue/PR 模板、CODEOWNERS、dependabot)属协作与合规必需文件, 不归 `specs/` 管;
  发布流程与平台矩阵的**唯一权威**是 `specs/release.md`。
- 进度与里程碑唯一权威 = `specs/roadmap.md`; 改进度只改该文件一处。
- 历史(CHANGELOG)后置到 P5 公开发布时再建, 发布前不建空壳。

## 开发流程

- 所有变更走 SDD: `/speckit-specify`(规格)→ `/speckit-plan`(技术方案)→ `/speckit-tasks`(任务分解)→ `/speckit-implement`(实施)→ `/speckit-converge`(对照收敛, 不收敛继续)。
- 计划先审后执行: 方案未定不写实现; 决策用编号清单(D1/D2…)拍板; 审核按严重度分级。
- 产物文件: spec.md / plan.md / tasks.md 存档于 `specs/changes/<feature>/`, 收敛后归档。

## 安全要求

- 写操作强制确认(070 口径): 策略不再由用户/AI 编写部署(原"提交 → 编译门禁 → 沙箱回测 → preview → approve → 部署"链随 Lua/AI 体系删除); 策略由开发者用 Rust 编写并测试, 用户只做配置与运行; 实盘等改运行态的写操作仍须用户本人当场逐字确认(见下)。
- 平台不做投资判断: 风控由策略自管(`ctx.net_pnl()` / `ctx.equity()`); 平台仅保留固定下单频率护栏(100 单/秒)与固定单笔名义护栏(≤ 报价资产权益 × 10)。
  - 修订记录(2026-10-18, 057-P0-D): 新增单笔名义上限 `order_guard::NOTIONAL_LIMIT_MULTIPLE = 10` —— 固定常量、**不进配置面**, 目的是拦「数量级笔误」(把 1000 当 0.1、漏小数点), **不是**拦"策略就是要重仓"(那是仓位政策 = 投资判断)。判定**先频率后名义**; 权益取不到即放行(宁可漏拦不误拒); 只取报价资产余额不加持仓市值。
    **刻意不为回测装名义上限**: 回测无实时权益基准, 取不到即放行 ⇒ 三条路径里只有 Dry Run 与实盘生效。这不是漏做, 见 `specs/changes/057-p0d-notional-guard/`。
  - 修订记录(2026-09-16, 019-ai-assistant R5): 原硬规则"RiskEngine 硬检查(最大持仓 / 单日最大亏损 / 最小订单 / 最大滑点)"**删除** —— 平台只做执行 + 数据 + 门禁 + 状态, 赚赔政策属于策略; 依据见 `specs/changes/019-ai-assistant/spec.md` §七 R5。
    **残留提醒**: 老策略 TOML 里若还有 `[risk]` 段, serde 静默忽略、装载不报错、限额**完全不生效** —— 别以为设了护栏。
- Dry Run 默认, 确认后切实盘。
- 所有写操作(会改磁盘或改运行态: 落盘 / 覆盖 / 改参数 / 删除 / 试跑与测试网启停 / 实盘全部动作)均须**用户本人当场确认**; 只读动作(回测 / 查询 / 预览)不需确认。
  - 修订记录(2026-09-18, 023-ai-chat-ux): 确认**分渠道** —— **对话**渠道(`ricow` REPL / `ricow ai`)用**当前语言的单个口语词**(`确认`/`确定`/`同意` · `confirm`/`confirmed`, 只认当前语言, 刻意不含 `y`/`yes`/`ok`/空); **终端**渠道(`ricow approve` / `ricow start --live` / `ricow stop --live`)保持**逐字长短语一行不改**。确认面变宽(7 → 13 类写操作, 唯一入口 `request_write_confirmation`)而对话门槛变低, 依据: 真正的风险源是模型擅自动作(LLM 无写实工具面的结构性边界不变), 而非用户误回一个字。见 `specs/changes/023-ai-chat-ux/spec.md` FR-019 / FR-022。
  - 修订记录(2026-09-29, 032-web-ui-console): 确认渠道增至 **3 个**, 新增 **Web 渠道** —— Web 工作台(`ricow web`)上的普通写操作(保存策略/启停 Dry Run 与 demo/保存密钥/切换市场视野等页面配置写入)的确认 = **页面显式交互**(确认对话框/表单提交/按钮点击), 不再强制绕道对话流; 用户亲手新建或编辑的策略保存保留**编译门禁**, 免去沙箱回测 + preview + `ricow approve` 前置链(用户本人即作者与确认者), AI 改写产物仍须用户显式保存; **live 全部动作不降级**: 仍走逐字长短语 —— 页面启动模态逐字输 `确认实盘 <策略名>` 方可下发; 首次 live 另须完成**风险披露确认**(逐字输 `确认风险`, 服务端落盘 `risk_ack.json`), 两道逐字短语缺一不可, daemon 侧门禁复用不变; 终端与对话渠道规则一行不改。见 `specs/changes/032-web-ui-console/spec.md` FR-027~029。
- ~~Lua 沙箱: 无 os/io/require/loadstring/pcall; 指令预算 1M/tick; 内存 64MB~~ —— 070 随 Lua 体系整体删除(策略为 Rust 原生代码, 无脚本沙箱)。

## 分支与发布(2026-09-15)

- **分支模型**: GitHub Flow —— `main` 为唯一长期分支 + 短命功能分支(`feat/` `fix/` `docs/`)+ PR; 不引入 develop / release 分支。
- **提交与合并**: 提交信息中文 `type(scope): 描述`; 合并用 squash。项目组成员可直接向 `main` 推送(2026-09-15 决定); 外部贡献者经 fork + PR, 由维护者批准后合并。
- **版本与发布**: 语义化版本; 0.x 期间破坏性改动升 minor。发布 = 改 `[workspace.package] version` -> 提交 -> 推 `vX.Y.Z` tag -> CI 自动多平台构建并挂 GitHub Release; **禁止移动/改写已发布 tag**, 修正一律发新版本。
- **产物平台**: 以 CI 实测结果为准, 未经验证的平台**不得**在 README / Release 说明里宣称支持; 详见 `specs/release.md`。
- **历史**: 本仓库 git 历史自 2026-09-15 起全新开始(旧 locus 历史不继承); 历史变更档案保留旧名, 不回改。

## 治理

- 本宪法优先于其他一切实践; 修订需记录、批准、迁移计划。
- 所有变更必须符合本宪法; 复杂度必须被证明必要。
- 任何文档变更本身也是变更, 走上述流程(小更新可直接演进 living spec)。
