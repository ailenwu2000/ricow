# ricow · 富牛

<img src="website/logo.svg" alt="ricow 富牛" width="96">

[English](README.md) | **中文**

> 中文名:**富牛**。

完全本地运行的多平台量化策略引擎(回测 / Dry Run / 实盘), 纯本地 CLI 客户端工具。策略为 **Rust 原生**、编译进二进制; 界面可基于同一套库 API 另行开发(契约见 [specs/strategy-api.md](specs/strategy-api.md))。

**从灵感，到规则，到实盘。**

> 本项目原名 **locus**, 2026-09 正式更名 **ricow**; Git 历史不继承(本仓库从 `v0.7.0` 重新开始)。

## 安装

预编译的自包含产物发在 [releases 页面](https://github.com/ailenwu2000/ricow/releases), **不需要 Rust 工具链**。同一份配置生成四类安装方式: shell、PowerShell、Homebrew、msi。

**Linux / macOS —— shell 安装脚本**

```bash
curl -LsSf https://github.com/ailenwu2000/ricow/releases/latest/download/ricow-installer.sh | sh
```

装完请**新开一个终端**再使用 `ricow` —— 新终端才会读到刷新后的 `PATH`; 若提示找不到命令, 先确认安装目录(默认 `~/.cargo/bin`)是否在 `PATH` 里。PowerShell 安装器同理。

**Windows —— PowerShell 安装脚本**

```powershell
irm https://github.com/ailenwu2000/ricow/releases/latest/download/ricow-installer.ps1 | iex
```

**Windows —— msi**

从 releases 页面下载 `ricow-x86_64-pc-windows-msvc.msi` 双击安装。它把 `ricow.exe` 装到 `%ProgramFiles%\ricow\bin` 并追加进 `PATH` —— 请**新开**一个终端让改动生效。msi 只含可执行文件。

**macOS —— Homebrew**

```bash
curl -LO https://github.com/ailenwu2000/ricow/releases/latest/download/ricow.rb
brew install ./ricow.rb
```

目前**没有 tap**, 所以 `brew install ricow` 用不了: 我们把公式本身作为 release 产物发布, 它直接装预编译二进制(不编译)。

**任意平台 —— 手动解压**

下载对应平台的压缩包, 解压后运行 `./ricow`(Windows 是 `ricow.exe`)。注意: 二进制在**以压缩包名命名的嵌套目录**里(cargo-dist 的标准布局), 这不是打错了包。从零开始的预编译包用户指南(二进制放哪、怎么开始)见 [INSTALL.md](INSTALL.md)。

**升级方式。** 我们发布的产物里**不含自动更新组件**: 程序不会从网络改写自己, 升级是你主动的动作 —— 下载新的压缩包/msi, 或重跑安装脚本。**不提供** winget / scoop 包; 请用 PowerShell 脚本、msi 或 `.zip`。

## 快速开始

### 1. 从源码构建(可选 —— 已装 release 就跳过)

```bash
cargo build --release        # 产物: target/release/ricow
```

数据目录(`$RICOW_ROOT`)解析顺序: 环境变量 `RICOW_ROOT` → 当前目录(含 `ricow.db` / `strategies/`) → 平台默认数据目录。

### 2. 配置: 只有一个文件

配置与凭据都在 `$RICOW_ROOT/ricow.toml`(已入 `.gitignore`; Unix 下写为 `0600` —— Windows 没有 POSIX 权限位, 那边靠写入时收紧 ACL 到仅当前用户)。文件不存在时, 首次需要它的命令会生成带注释的模板并把路径告诉你, 你用编辑器填值即可。键名拼错会被拒绝(不会静默失效); **未知顶层段(如老版本遗留的 `[ai]` / `[ui]`)会被忽略并打一条 WARN**, 不影响文件其余部分。

```toml
schema_version = 1

[exchange]               # 可选: 只在 demo / 实盘下单时才需要
demo_key=***                  # 币安测试网(demo)凭据
demo_secret=***
binance_key=***               # 币安主网凭据(真实资金)
binance_secret=***

[market]                 # 交易对视野
show_all_pairs = false   # false: 只显示 bStock 视野; true: 币安全部 TRADING 交易对

[supervisor]             # 可选: daemon 对崩溃实例的拉起策略
restart_policy = "none"  # "none" | "on-failure"(可配 max_retries / backoff_secs)
```

**怎么拿 demo key**: 币安模拟交易(demo)平台 <https://demo.binance.com/> 有独立账号体系(与主网账号无关), 登录后在平台内创建 API Key(具体入口以官网为准; 官方说明见 <https://www.binance.com/zh-CN/support/faq/detail/ab78f9a1b8824cf0a106b4229c76496d>)。只勾**交易**权限、**不要**勾提现; 注意 demo 的 key 与旧现货测试网 `testnet.binance.vision` **不互通**。主网 key 在 <https://www.binance.com> 同样路径创建(同样建议关闭提现并限制 IP)。

### 3. 四档运行

| 档位 | 命令 | 资金 | 前置 |
|---|---|---|---|
| 回测 | `ricow backtest --strategy shannon_one_way_grid_futures --pair SOLUSDT --start 2026-03-01 --end 2026-06-01 --cash 10000 --param start_price=84.35` | 无 | 零配置 |
| Dry Run(本地虚拟撮合) | `ricow start <名字>` | 无 | 零配置 |
| demo(币安测试网**真实下单**) | `ricow start <名字> --demo` | 模拟资金 | `[exchange].demo_*` |
| 实盘(主网真实资金) | 实例 TOML 声明 `live_enabled = true` + `ricow start <名字> --live --accept-risk` | 真实 | `[exchange].binance_*` + 首次风险确认 + Dry Run 时长门禁 |

demo 与实盘都真实调用交易所接口, 差别只在域名(`demo-api`/`demo-fapi` vs 主网)与凭据, 两套凭据**互不回落**; demo 不适用实盘的两道门(风险确认 / 时长门禁), 因为那两道门保护的是真实资金。

查看状态: `ricow list` / `ricow info <名字>` / `ricow exposure`(跨策略组合敞口: 各标的净头寸与挂单数, 只读本地库) / `ricow align <名字>`(实盘/回测对齐: 把该策略最新一张回测卡与同一窗口的实盘成交放在一张表里 —— 只读, 且样本不足时直说"无从对比"而不是给一张空表); 停机: `ricow stop <名字> [--close-all]`(按交易所侧实际结果提示残留挂单/持仓); 紧急闸: `ricow kill [--close-all]`(停止**全部**运行中实例, daemon 继续运行)。

回测常用参数: `--days`(默认 90) / `--interval`(默认 1h) / `--cash`(初始现金, 默认 100000 USDT); 合约类参数 `--leverage` / `--max-leverage` / `--mmr-pct` / `--funding-rate` / `--market` / `--position-mode` 及全部取值见 `ricow backtest --help`。`--limit-fill-penetration-bps`(默认 `0`)用于收紧乐观的限价成交模型: `0` = bar 内**触及**限价即成交(既有行为, 一字未改); `N > 0` = 需价格**穿过**限价 N bps 才算成交。回测报告始终单列"限价单成交笔数与占比", 让这条假设一直看得见。

### 4. 策略

策略是 **Rust 原生代码**, 编译期嵌入二进制, 没有脚本层。内置注册表(`crates/ricow_strategies`)当前提供 3 个策略:

- `neutral_grid_futures` —— 币安式合约中性网格: 不建仓启动, 中间价上下按 ATR 间距挂固定金额限价单, 成交即改锚全撤重挂; 净名义敞口达投资额上限冻结趋势侧。
- `shannon_one_way_grid_futures` —— USDT-M 合约香农单向持仓策略, 三模式: neutral 中性(启动不建仓, 真实净仓围绕 0 双向摆动)/ long 做多(下穿建仓价市价建多仓, 永不建空仓, 仓位耗尽市价清仓正常结束)/ short 做空(镜像); 虚拟账本 1:1 价值平衡(invest_amount 为含杠杆名义总资金), 成交即新平衡价全撤重挂; 方向 flag 驱动趋势侧间距指数放大; 全仓清算模型。定位: 长期运行、低风险、保持正向收益(杠杆上限 5x)。
- `shannon_two_way_grid_futures` —— USDT-M 合约香农双向持仓策略(hedge 持仓模式, 当前纯多头网格, 暂不对冲): invest_amount 为含杠杆名义口径(0 = 余额全额×杠杆), 杠杆 1~20; 市价单事件模型 —— 1h EMA3/6 金叉死叉状态驱动方向, 金叉买入开多、死叉卖出平多(量 cap 到多仓, 有多少卖多少), 买卖都要求 |现价−平衡价| 超过最小网格间距才成交, 成交后平衡价 := 成交价; 买卖量由 1:1 虚拟账本恢复公式计算; 开局不建仓, 首个金叉以 现价+间距 为平衡价播种虚拟账本后直接买入; 死叉无仓位时影子卖出(虚拟账本照常推进, 单列统计); 间距 = max(atr_mult×ATR, 下限×价格); 全仓清算 + 爆仓即停机。定位: 长期低风险正向收益网格(杠杆上限 20x)。

每个策略带机器可读的**清单 manifest**(中英文名/说明 + 分组参数 schema), 驱动 `ricow backtest --help`、导出的 `params.json` 与将来的界面。免实例文件直跑内置策略: `ricow run <策略id> --pair <交易对> [--param k=v …]`。要交给 daemon 托管(`start`/`stop`/`restart`), 就在 `$RICOW_ROOT/strategies/<名字>.toml` 手写一份实例配置(`[strategy]` + `[strategy.params]`, 完整配置契约见 [specs/strategy-api.md](specs/strategy-api.md))。写自己的策略 = 用 Rust 实现 `Strategy` trait 并注册 —— 库 API 是策略开发者**与界面开发者**的唯一接口依据(070 起不再内置 Web UI 与 AI 助手, 界面另行开发)。

### 5. 网络与数据源

ricow **全程需要访问币安**(公开行情 + 签名端点)。国内网络通常不可直连, 请自备代理/VPN —— CLI 走 `reqwest`, 认标准代理环境变量:

```
export HTTPS_PROXY=http://127.0.0.1:7890   # 改成你的代理地址(或 HTTP_PROXY / ALL_PROXY)
```

- 报 `network error` 时先确认代理是否生效: `curl https://api.binance.com/api/v3/time` 应返回 JSON。
- `RICOW_BN_BASE_URL` / `RICOW_FAPI_BASE_URL` 可整体替换 REST 域名(现货 / 合约): **公开数据与签名下单都跟着变**;
  币安官方公开数据域名 `https://data-api.binance.vision` **只提供公开数据**, 适合纯回测/看行情, **下单会失败** —— 别把它当常规解法。
- 币安免费公开行情入口(无需账号): REST = `https://data-api.binance.vision`(K 线/快照/历史), WebSocket = `wss://data-stream.binance.vision`(实时推送)。注意当前 WS 端点由代码按 REST 域名自动映射(见 `ws.rs::ws_base`), 尚无独立 WS 域名配置。
- demo(`--demo`)无需手配域名: CLI 自动走 `demo-api.binance.com` / `demo-fapi.binance.com`。

### 6. 安全须知

- 凭据以**明文**存放于 `ricow.toml`(本机私有, 不入 git; Unix 为 `0600`, Windows 为仅当前用户的 ACL): 加密需要回答"解密密钥放哪"(绕回本文件=安全剧场, 绑机器指纹=换机即废)。
- 不要把密钥发给任何人, 不要提交进仓库。
- 实盘先小额, 先跑 Dry Run 与 demo。
- 高危确认由**你本人在交互终端逐字输入** —— 每次实盘启动 `确认实盘 <名字>` / 紧急停全部 `确认停止全部`(带平仓则 `确认停止全部并平仓`)。管道、脚本喂入的短语一律被拒绝, 裸 `y`/`yes`/回车也不算。实盘仍会原样重跑宿主三门禁(风险确认 → Dry Run 时长 → 时钟预检)。

## 常见问题

**Windows 控制台里中文是乱码/方块。** 控制台代码页不是 UTF-8, 先在该终端执行 `chcp 65001`。想一劳永逸: 打开 Windows 11 的*设置 → 时间和语言 → 语言和区域 → 管理语言设置 → Beta: 使用 Unicode UTF-8 提供全球语言支持*。

**Windows 报「Windows 已保护你的电脑」/ 被 SmartScreen 拦下。** 我们没有代码签名证书(这是有意的决定, 见下面两条)。点*更多信息 → 仍要运行*; 或对解压出来的文件做一次性解锁, 从此不再弹:

```powershell
powershell -Command "Get-ChildItem -Recurse .\ | Unblock-File"
```

**macOS 报「无法打开, 因为无法验证开发者」(或「已损坏」)。** 这是 Gatekeeper, 不是下载坏了: 二进制既没签名也没公证。去掉隔离标记即可:

```bash
xattr -d com.apple.quarantine ./ricow
```

或用*系统设置 → 隐私与安全性 → 仍要打开*。**为什么不签名**: 苹果开发者证书是付费订阅, Windows 证书需要企业主体; 而本项目的立场是「自己构建、只信自己读过的源码」—— `cargo build --release` 得到的二进制不需要任何人背书。

**能完全离线跑吗?** 程序本身没有任何云端依赖(无遥测、无自动更新、无托管服务)。但交易内核不行: 回测要下载真实 K 线, demo/实盘要真实下单, 所以币安必须可达(国内网络请设 `HTTPS_PROXY`)。

**配置、数据库、实例文件放在哪?** 都在 `$RICOW_ROOT` —— 解析顺序: 环境变量 `RICOW_ROOT` → 当前目录(已经含 `ricow.db`/`strategies/` 时) → 平台默认数据目录。`ricow.toml`(Unix `0600` / Windows 仅当前用户 ACL)、`ricow.db`、`strategies/` 下的实例 TOML、`logs/` 与 `run/` 都在那里; 策略本体编译进二进制。

**包多大、编译要多久?** 2026-09-17 在维护者机器上实测(如实记录, 非预判): `dist` profile 的 `ricow.exe` 为 21,042,176 字节(20.1 MiB), `ricow.exe` + `README.md` + `LICENSE` 打成的 Windows `.zip` 为 8,614,204 字节(≈8.2 MiB); 该 profile 从零冷编译耗时 284.5 秒(4m44s)。普通 `cargo build --release` 产物为 19,930,624 字节(≈19.0 MiB)。一台机器一次测量 —— 请当数量级参考, 不是承诺(数字为 070 瘦身前实测, 现产物略小)。

## 当前内容

- `specs/` — 唯一文档体系: constitution(项目宪法)/ product(产品方案)/ architecture(架构)/ strategy-api(070 Rust 库 API 契约)/ backtest(回测规范)/ roadmap(里程碑进度)/ research(调研资料)/ changes(变更档案, SDD 流程产物); `lua-api.md` 仅作历史档案保留
- `crates/` — 6 crate workspace: ricow_core / ricow_binance / ricow_strategy(契约层)/ ricow_strategies(内置 Rust 策略 + 清单注册表)/ ricow_engine / ricow(CLI 二进制)
- `crates/ricow_strategies/src/` — 内置策略: 每个策略 = 实现 + `StrategyManifest`(双语元数据 + 分组参数 schema), 在 `registry.rs` 注册
- `website/` — 官网落地页(<https://ricow.xyz>,纯静态 HTML/CSS,由 `.github/workflows/pages.yml` 部署到 GitHub Pages)
- `crates/ricow/src/supervisor/` — 策略进程管理器(常驻 daemon + 本机控制通道 + 实例台账, 见 [specs/architecture.md §三](specs/architecture.md))

## 平台支持

| 平台 | 状态 |
|---|---|
| Linux x86_64 | 实机验证(构建、回测、demo 测试网真实下单流程) |
| Linux arm64 | 由 CI 构建并发布; 尚未实机跑过交易流程 |
| Windows x86_64 | 编译与全量单元测试已由 CI 实测通过(`test (windows-latest)`, 2026-09-15); **尚未实机跑过交易流程** |
| macOS | 未验证 —— 无实机且暂无 CI 覆盖; 代码走与 Linux 同源的 `cfg(unix)` 分支 |

四类安装方式由同一份配置生成, 但只有 shell 脚本在实机(Linux)上跑过; PowerShell 安装器、msi 与 Homebrew 公式**尚未**在真实 Windows/macOS 机器上装过。本地**已核对**的是: `dist plan` 列出 shell + PowerShell + Homebrew + msi 四类, 每个压缩包都带 `LICENSE`/`README.md`, 且产物中没有任何更新器。

## 免责声明

本软件仅供学习与研究, 不构成投资建议。加密货币交易风险极高。真实资金的任何后果由使用者自负。

---

[English README](README.md) · [项目宪法](specs/constitution.md) · [贡献指南](CONTRIBUTING.md)
