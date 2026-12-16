//! CLI 子命令模块。

/// 回测报告行写入(写 `String` 不会失败; 忽略 `fmt::Error`, 免得每行都写 `let _ =`)。
macro_rules! line {
    ($out:expr, $($arg:tt)*) => {{
        let _ = writeln!($out, $($arg)*);
    }};
}

pub mod align; // 038 P1-E: 实盘/回测对齐工具(只读)
pub mod backtest;
pub mod config_file;
pub mod ctrl;
pub mod daemon;
pub mod db;
pub mod exposure;
pub mod instances;
pub mod logs;
pub mod market;
pub mod optimize;
pub mod pairs;
pub mod run;

use std::fmt::Write as _;
use std::io::IsTerminal;

use ricow_core::{CoreError, CoreResult};
use ricow_strategy::StrategyConfig;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

/// 创建 Binance 现货交易所 (公开行情 API, 免 key)。
pub(crate) fn bn_exchange() -> ricow_core::CoreResult<std::sync::Arc<dyn ricow_core::Exchange>> {
    let client = ricow_binance::BinanceClient::new()?;
    Ok(std::sync::Arc::new(ricow_binance::BnSpotExchange::new(client)))
}

/// 创建带凭据的 Binance 现货交易所 (签名端点: 实盘下单 / 账户查询)。
/// 创建带凭据的 Binance USDT-M 合约交易所 (012; 返回具体类型以便启动预配置)。
/// 按策略市场创建带凭据的交易所 (spot / futures)。
/// 交易所对接模式: `Live` = 主网(真实资金); `Demo` = 币安测试网 demo(真实调用、无真实资金)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Live,
    Demo,
}

/// 币安测试网(demo)端点。现货与合约是两套域名, 与主网同样分离。
pub(crate) const DEMO_SPOT_URL: &str = "https://demo-api.binance.com";
pub(crate) const DEMO_FAPI_URL: &str = "https://demo-fapi.binance.com";

/// 测试网凭据的环境变量覆盖名(成对出现时优先于 ricow.toml [exchange])。
pub(crate) const ENV_DEMO_KEY: &str = "RICOW_DEMO_KEY";
pub(crate) const ENV_DEMO_SECRET: &str = "RICOW_DEMO_SECRET";

impl Mode {
    /// 面向用户的模式名(打印时必须如实, 绝不把 demo 说成实盘)。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Mode::Live => "实盘",
            Mode::Demo => "测试网模拟盘(demo)",
        }
    }
}

/// 按模式取凭据。**两套凭据不互相回落**: demo 的 key 永远不被当作实盘 key 使用(反之亦然)。
pub(crate) fn load_credentials(mode: Mode) -> ricow_core::CoreResult<(String, String)> {
    match mode {
        Mode::Live => load_live_credentials(),
        Mode::Demo => load_demo_credentials(&project_root()),
    }
}

/// demo 凭据(env 成对覆盖 > 指定 root 下 ricow.toml [exchange])。拆出 root 参数便于 AI 会话按数据目录校验。
pub(crate) fn load_demo_credentials(
    root: &std::path::Path,
) -> ricow_core::CoreResult<(String, String)> {
    // 覆盖优先级: 环境变量 RICOW_DEMO_KEY/RICOW_DEMO_SECRET > ricow.toml [exchange]。
    // env 供 CI/临时测试注入测试网凭据, 避免把 key 写进仓库配置; 两个必须成对出现, 否则回落文件。
    let env_pair = (
        std::env::var(ENV_DEMO_KEY).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        std::env::var(ENV_DEMO_SECRET).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
    );
    let cfg = config_file::load(root)?;
    let path = config_file::path(root);
    let pair = match env_pair {
        (Some(k), Some(s)) => (Some(k), Some(s)),
        _ => (cfg.exchange.demo_key.clone(), cfg.exchange.demo_secret.clone()),
    };
    match pair {
        (Some(k), Some(s)) => Ok((k, s)),
        _ => Err(ricow_core::CoreError::Auth(format!(
            "测试网(demo)凭据未填写: 请在 {} 的 [exchange] 段填入 demo_key / demo_secret\n             \
             (或设置环境变量 {ENV_DEMO_KEY} / {ENV_DEMO_SECRET}; 币安 demo: demo.binance.com → API 管理 → 创建; 与实盘凭据分开存放)",
            path.display()
        ))),
    }
}

/// 带凭据构造现货交易所(可指定 demo 域名)。
pub(crate) fn bn_spot_signed_mode(
    mode: Mode,
) -> ricow_core::CoreResult<std::sync::Arc<dyn ricow_core::Exchange>> {
    let (key, secret) = load_credentials(mode)?;
    let mut client = ricow_binance::BinanceClient::new()?.with_credentials(key, secret);
    if mode == Mode::Demo {
        client = client.with_base_url(DEMO_SPOT_URL)?;
    }
    Ok(std::sync::Arc::new(ricow_binance::BnSpotExchange::new(client)))
}

/// 带凭据构造合约交易所(可指定 demo 域名)。
pub(crate) fn bn_futures_signed_mode(
    mode: Mode,
) -> ricow_core::CoreResult<ricow_binance::BnFuturesExchange> {
    let (key, secret) = load_credentials(mode)?;
    let mut client = ricow_binance::FuturesClient::with_credentials(key, secret, None)?;
    if mode == Mode::Demo {
        client = client.with_base_url(DEMO_FAPI_URL)?;
    }
    // v4: 交易通道开关 ([exchange] trade_channel, 缺省 auto = WS 优先 REST 兜底)。
    // 配置读取失败不阻断构造 (凭据加载路径已读过一次, 此处只为取可选键; 报错会在这里变成启动失败)。
    let ch = match config_file::load(&project_root()) {
        Ok(cfg) => cfg.exchange.trade_channel,
        Err(e) => {
            tracing::warn!(target: "engine", error = %e, "读取 [exchange].trade_channel 失败, 按默认 auto");
            None
        }
    };
    if let Some(v) = ch {
        client = client.with_trade_channel(ricow_binance::TradeChannel::parse(&v)?);
    }
    Ok(ricow_binance::BnFuturesExchange::new(client))
}

/// 按策略市场 + 模式创建交易所。
pub(crate) fn bn_signed_exchange_mode(
    market: &str,
    mode: Mode,
) -> ricow_core::CoreResult<std::sync::Arc<dyn ricow_core::Exchange>> {
    if market.eq_ignore_ascii_case("futures") {
        Ok(std::sync::Arc::new(bn_futures_signed_mode(mode)?))
    } else {
        bn_spot_signed_mode(mode)
    }
}

/// 时钟预检取数: 公共端点读**该市场自己的**服务器时间 (免 key), 返回"本机 - 交易所"偏差 (ms)。
///
/// 现货与合约的 demo 服务器时间不同步(实测差 1.5~1.9s), 必须按市场取数, 否则校准白做。
/// 前台 `run` 与 `start` 的实盘预检 (019 R4) 共用这一份实现。
///
/// **多次采样, 取 RTT 最小的那组**: 单次测量的误差**只来自往返不对称** `(B-A)/2`,
/// 而本机到交易所的 RTT 抖动可达秒级 (实测 demo 端点 1.6~3.6s), 单发偶发把真实
/// ±500ms 的钟差读成 **+3375ms** → 把时钟完全正常的机器误拒 (2026-10-25 实测事故)。
/// 两组采样一致 (差 ≤ `CLOCK_SAMPLE_AGREE_MS`) 即提前收手, 不拖慢启动。
pub(crate) async fn fetch_clock_skew(market: &str, mode: Mode) -> CoreResult<i64> {
    const MAX_SAMPLES: usize = 3;
    let mut samples: Vec<ricow_engine::ClockSample> = Vec::new();
    let mut last_err: Option<CoreError> = None;
    for _ in 0..MAX_SAMPLES {
        let t0 = chrono::Utc::now();
        let server = fetch_server_time(market, mode).await;
        let t1 = chrono::Utc::now();
        match server {
            Ok(server) => {
                let rtt_ms = (t1 - t0).num_milliseconds();
                // RTT 补偿: 用请求前后本地时刻的中点与服务器时刻比较, 去掉传输延迟造成的假偏移。
                let mid = t0 + chrono::Duration::milliseconds(rtt_ms / 2);
                let skew = ricow_engine::skew_ms(mid, server);
                samples.push((rtt_ms, skew));
                // 前两组已一致 → 够用了, 不必再采 (省一次往返)
                if samples.len() >= 2 {
                    let prev = samples[samples.len() - 2].1;
                    let last = samples[samples.len() - 1].1;
                    if ricow_engine::clock_samples_agree(
                        prev,
                        last,
                        ricow_engine::CLOCK_SAMPLE_AGREE_MS,
                    ) {
                        break;
                    }
                }
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    if samples.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            CoreError::Network("时钟预检失败: 无法读取交易所服务器时间".into())
        }));
    }
    tracing::info!(
        target: "engine",
        rtts_ms = ?samples.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
        skews_ms = ?samples.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
        "时钟预检采样 (取 RTT 最小者)"
    );
    Ok(ricow_engine::pick_clock_sample(&samples).unwrap_or_default())
}

/// 读该市场自己的服务器时间 (demo 走 demo 端点)。免 key 公共端点。
async fn fetch_server_time(market: &str, mode: Mode) -> CoreResult<chrono::DateTime<chrono::Utc>> {
    let demo = mode == Mode::Demo;
    if market.eq_ignore_ascii_case("futures") {
        let c = ricow_binance::FuturesClient::new()?;
        let c = if demo { c.with_base_url(DEMO_FAPI_URL)? } else { c };
        c.server_time().await
    } else {
        let c = ricow_binance::BinanceClient::new()?;
        let c = if demo { c.with_base_url(DEMO_SPOT_URL)? } else { c };
        c.server_time().await
    }
    .map_err(|e| {
        CoreError::Network(format!(
            "时钟预检失败: 读取交易所服务器时间失败 ({e}); 网络不通时无法安全启动实盘"
        ))
    })
}

/// API 凭据 (签名请求必需)。
///
/// 来源优先级: env `RICOW_BN_API_KEY` / `RICOW_BN_SECRET_KEY` (specs/testnet.md 的联调约定,
/// demo 与主网同接口) → 唯一配置文件 `ricow.toml` 的 `[exchange]` 段。
/// 两处都没有时明确报错, 不静默用空凭据发起请求。
pub(crate) fn load_live_credentials() -> ricow_core::CoreResult<(String, String)> {
    // 环境变量是**显式覆盖**(CI/临时/密钥管理器注入), 不是回落; 值不落盘。
    let env_pair =
        (std::env::var("RICOW_BN_API_KEY").ok(), std::env::var("RICOW_BN_SECRET_KEY").ok());
    if let (Some(k), Some(s)) = env_pair {
        if !k.trim().is_empty() && !s.trim().is_empty() {
            return Ok((k.trim().to_string(), s.trim().to_string()));
        }
    }
    let root = project_root();
    let cfg = config_file::load(&root)?;
    let path = config_file::path(&root);
    match (cfg.exchange.binance_key.clone(), cfg.exchange.binance_secret.clone()) {
        (Some(k), Some(s)) => Ok((k, s)),
        _ => Err(ricow_core::CoreError::Auth(format!(
            "实盘凭据未填写: 请在 {} 的 [exchange] 段填入 binance_key / binance_secret\n             (或临时设环境变量 RICOW_BN_API_KEY / RICOW_BN_SECRET_KEY)",
            path.display()
        ))),
    }
}

/// 终端显示宽度: CJK 全角字符算 2 列, 其余算 1 列 (只为把表头对齐, 不外引依赖)。
///
/// **唯一实现**: `backtest`(敏感性表) 与 `exposure`(组合敞口表) 共用 —— 此前各写一份,
/// 结果是同一份终端里两张表的对齐口径不一致。
pub(crate) fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            let wide = (0x1100..=0x115F).contains(&u)
                || (0x2E80..=0xA4CF).contains(&u)
                || (0xAC00..=0xD7A3).contains(&u)
                || (0xF900..=0xFAFF).contains(&u)
                || (0xFE30..=0xFE6F).contains(&u)
                || (0xFF00..=0xFF60).contains(&u)
                || (0xFFE0..=0xFFE6).contains(&u);
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}

/// 按显示宽度右补空格 (左对齐到 `width` 列)。
pub(crate) fn pad_display(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

/// 按显示宽度左补空格 (右对齐到 `width` 列) —— 数字列用它。
pub(crate) fn pad_display_right(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{}{s}", " ".repeat(width.saturating_sub(w)))
}

/// 项目根 (数据目录, 决策 D4):
/// 1) `RICOW_ROOT` 显式覆盖优先
/// 2) 当前目录已有 `ricow.db` 或 `strategies/` → 沿用现状 (不静默迁移用户数据)
/// 3) 否则用平台标准数据目录:
///    Windows `%APPDATA%\ricow` / macOS `~/Library/Application Support/ricow` / Linux `$XDG_DATA_HOME|~/.local/share` `/ricow`
pub(crate) fn project_root() -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let explicit = std::env::var("RICOW_ROOT").ok().map(std::path::PathBuf::from);
    resolve_root(explicit, cwd, platform_data_dir())
}

/// 数据目录决策 (纯函数, 便于单测): 显式覆盖 > 现状回退 > 平台标准目录。
fn resolve_root(
    explicit: Option<std::path::PathBuf>,
    cwd: std::path::PathBuf,
    platform: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if cwd.join("ricow.db").exists() || cwd.join("strategies").exists() {
        return cwd;
    }
    platform.unwrap_or(cwd)
}

/// 平台标准数据目录 (不引入额外依赖: 按平台约定取环境变量)。
pub(crate) fn platform_data_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(|p| std::path::PathBuf::from(p).join("ricow")).or_else(
            || std::env::var_os("USERPROFILE").map(|p| std::path::PathBuf::from(p).join(".ricow")),
        )
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|p| std::path::PathBuf::from(p).join("Library/Application Support/ricow"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
            return Some(std::path::PathBuf::from(x).join("ricow"));
        }
        std::env::var_os("HOME").map(|p| std::path::PathBuf::from(p).join(".local/share/ricow"))
    }
}

/// 本地数据库默认路径 (<项目根>/ricow.db, 可用 RICOW_DB 覆盖)。
pub(crate) fn default_db_path() -> std::path::PathBuf {
    db_path_in(&project_root())
}

/// 打开回测 K 线缓存库 (035)。打开失败返回 `None` —— 缓存是 best-effort 加速,
/// 绝不因"库不可用"而阻塞回测 (回测总能退回直连交易所取数)。
pub(crate) async fn open_cache_db(root: &std::path::Path) -> Option<ricow_strategy::Database> {
    ricow_strategy::Database::open(&db_path_in(root)).await.ok()
}

/// 数据库路径决策 (纯函数, 便于单测): `RICOW_DB` 覆盖最优先, 否则 `<root>/ricow.db`。
fn db_path_with(
    override_db: Option<std::path::PathBuf>,
    root: &std::path::Path,
) -> std::path::PathBuf {
    override_db.unwrap_or_else(|| root.join("ricow.db"))
}

/// 数据库路径 (以**调用方给定的 root** 为基准, `RICOW_DB` 全局覆盖仍最优先)。
///
/// 与 [`default_db_path`] 的区别只在基准目录: 会话/daemon 手里已经有 root, 直接用它的
/// 即可, 且必须与 `create`/`approve`/`deploy` 取同一个库 —— 否则设了 `RICOW_DB` 时
/// 会出现"预览写在一个库里、确认去另一个库里找"的静默不一致。
pub(crate) fn db_path_in(root: &std::path::Path) -> std::path::PathBuf {
    db_path_with(std::env::var("RICOW_DB").ok().map(std::path::PathBuf::from), root)
}

/// 策略目录 (<项目根>/strategies/)。
pub(crate) fn strategies_dir() -> std::path::PathBuf {
    project_root().join("strategies")
}

/// 读取策略 TOML 配置 (仅解析; 不做 enabled/脚本门禁 —— 供展示类命令使用)。
pub(crate) fn read_strategy_config(name: &str) -> Option<StrategyConfig> {
    read_strategy_config_in(&project_root(), name)
}

/// 同上, 但显式指定数据目录 (019 R4: 会话 root 与进程全局 root 未必同一份时按前者取数)。
pub(crate) fn read_strategy_config_in(
    root: &std::path::Path,
    name: &str,
) -> Option<StrategyConfig> {
    let path = root.join("strategies").join(format!("{name}.toml"));
    let text = std::fs::read_to_string(path).ok()?;
    StrategyConfig::from_toml(&text).ok()
}

/// 是否为**明确确认**(裸 y/yes/ok/n/no/空 一律不算; 必须逐字等于 expected)。019 T026/T030 共用。
///
/// **仅终端渠道**(`run.rs` / `ctrl.rs`)在用。
pub(crate) fn is_explicit_confirmation(input: &str, expected: &str) -> bool {
    let t = input.trim();
    if t.is_empty() {
        return false;
    }
    if matches!(t.to_ascii_lowercase().as_str(), "y" | "yes" | "ok" | "n" | "no") {
        return false;
    }
    t == expected
}

/// 交互式**明确短语**确认: 打印上下文 → 读一行 → 逐字匹配。
///
/// 不匹配(空输入 / EOF / 裸 y / 错字) → `Err`, 且**零副作用**(调用方不得在此之前产生任何动作)。
/// 确认动作必须来自**交互终端** (019 spec §七 R2): stdin 不是终端即拒绝。
///
/// 为什么必须是**结构性**门禁: 逐字短语的语义是"用户本人在自己的终端知情确认"。
/// 若 stdin 可以是管道/重定向(脚本喂入), 任何程序都能把短语喂进来 ——
/// 于是"人工确认"退化成"格式正确的输入", 门禁形同虚设。
/// 拆成接受 bool 的纯函数, 便于单测两条分支。
pub(crate) fn require_interactive_terminal(is_terminal: bool) -> ricow_core::CoreResult<()> {
    if is_terminal {
        return Ok(());
    }
    Err(ricow_core::CoreError::InvalidArgument(
        "确认必须在**交互终端**输入(检测到标准输入不是终端): 本命令不接受管道/脚本/工具调用喂入的确认短语。\n\
         请在你自己终端的提示符下直接执行本命令, 手动逐字输入短语。"
            .to_string(),
    ))
}

pub(crate) fn require_explicit_phrase(context: &str, expected: &str) -> ricow_core::CoreResult<()> {
    require_interactive_terminal(std::io::stdin().is_terminal())?;
    println!("{context}");
    println!("请输入确认短语(逐字): {expected}");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|e| ricow_core::CoreError::Parse(e.to_string()))?;
    if is_explicit_confirmation(&input, expected) {
        println!("已确认: {expected}");
        return Ok(());
    }
    Err(ricow_core::CoreError::InvalidArgument(format!(
        "未确认: 输入与确认短语不一致(期望逐字: {expected}); 未执行任何动作。"
    )))
}

/// 已部署策略名 (`strategies/*.toml` 文件名, 排序)。
pub(crate) fn deployed_strategy_names() -> Vec<String> {
    deployed_strategy_names_in(&project_root())
}

/// 同 [`deployed_strategy_names`], 但显式指定数据目录 (测试可注入)。
pub(crate) fn deployed_strategy_names_in(root: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join("strategies")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("toml") {
                p.file_stem().and_then(|s| s.to_str()).map(str::to_string)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

/// 内置策略回填: strategy_type 命中 `ricow_strategies` 注册表时按 manifest 回填策略级配置。
/// 非内置 id 原样返回(loader 装载时报未知策略错误)。
///
/// 032 (审核 S1/M4): 命中内置时同时按清单回填 —— `market`、
/// `position_mode`(清单声明时)、`[backtest].leverage`(清单 `default_leverage`
/// 且用户未显式给杠杆时)。回填必须发生在 `apply_backtest_cli` 的杠杆校验之前,
/// 否则 futures 直跑会因缺 leverage 而报错。
///
/// 032 复审 (根因 B 参数可见性): 回填后遍历清单 `[[params]]`, 声明了 `default`
/// 且用户未显式给的键 → 注入生效 params —— 报告"测试参数"/params.json 因此回显
/// **全部生效值**(间距/偏移/费率等不再沉默走策略兜底)。通用遍历清单数据,
/// 不硬编码任何策略参数名(架构铁律: 参数键是数据不是代码)。
pub(crate) fn resolve_builtin(mut config: StrategyConfig) -> CoreResult<StrategyConfig> {
    // 070: Rust 内置策略命中注册表 → 按 manifest 回填, type 保持 id
    // (loader 经进程装配的 StrategyResolver 路由到工厂)。
    if let Some(def) = ricow_strategies::find(&config.strategy_type) {
        let manifest = (def.manifest)();
        apply_manifest_defaults(&mut config, &manifest);
    }
    Ok(config)
}

/// 按清单回填策略级配置 (032/045/070 共用): `market`、`position_mode`(声明时)、`default_leverage`(用户未显式给杠杆时)、
/// `[backtest]` 逐字段合并(只填未声明键, 用户/CLI 显式值优先)、`[[params]]` 默认值注入。
/// 通用遍历清单数据, 不硬编码策略参数名(架构铁律)。
fn apply_manifest_defaults(config: &mut StrategyConfig, manifest: &ricow_strategies::StrategyManifest) {
    config.market = manifest.market.clone();
    if let Some(pm) = &manifest.position_mode {
        config.position_mode = pm.clone();
    }
    if let Some(lev) = manifest.default_leverage {
        let bt = config.backtest.get_or_insert_with(Default::default);
        if bt.leverage.is_none() {
            bt.leverage = Some(lev);
        }
    }
    if let Some(bt) = &manifest.backtest {
        let cfg_bt = config.backtest.get_or_insert_with(Default::default);
        if cfg_bt.fee_maker_bps.is_none() {
            cfg_bt.fee_maker_bps = bt.fee_maker_bps;
        }
        if cfg_bt.fee_taker_bps.is_none() {
            cfg_bt.fee_taker_bps = bt.fee_taker_bps;
        }
        if cfg_bt.slippage_bps.is_none() {
            cfg_bt.slippage_bps = bt.slippage_bps;
        }
        if cfg_bt.initial_cash.is_none() {
            cfg_bt.initial_cash = bt.initial_cash;
        }
        if cfg_bt.leverage.is_none() {
            cfg_bt.leverage = bt.leverage;
        }
        if cfg_bt.max_leverage.is_none() {
            cfg_bt.max_leverage = bt.max_leverage;
        }
        if cfg_bt.mmr_pct.is_none() {
            cfg_bt.mmr_pct = bt.mmr_pct;
        }
        if cfg_bt.funding_rate_8h.is_none() {
            cfg_bt.funding_rate_8h = bt.funding_rate_8h;
        }
        if cfg_bt.margin_mode.is_none() {
            cfg_bt.margin_mode = bt.margin_mode.clone();
        }
        if cfg_bt.fee_side.is_none() {
            cfg_bt.fee_side = bt.fee_side;
        }
        if cfg_bt.min_notional.is_none() {
            cfg_bt.min_notional = bt.min_notional;
        }
    }
    for prm in &manifest.params {
        if let Some(dflt) = &prm.default {
            config.params.entry(prm.key.clone()).or_insert_with(|| dflt.clone());
        }
    }
}

/// 从策略目录加载实例配置 TOML (070: 实例配置仍落 `strategies/{name}.toml`,
/// 策略实现本体在 `ricow_strategies` 注册表)。内置 type 经 `resolve_builtin` 回填清单默认。
pub(crate) fn load_strategy_toml(dir: &std::path::Path, name: &str) -> CoreResult<StrategyConfig> {
    let path = dir.join(format!("{name}.toml"));
    let content = std::fs::read_to_string(&path)
        .map_err(|e| CoreError::InvalidArgument(format!("读取策略 {name} 失败: {e}")))?;
    let config = StrategyConfig::from_toml(&content)
        .map_err(|e| CoreError::InvalidArgument(format!("策略 {name} TOML 解析失败: {e}")))?;
    if !config.enabled {
        return Err(CoreError::InvalidArgument(format!("策略 {name} 未启用 (enabled=false)")));
    }
    resolve_builtin(config)
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::sync::Mutex;

    /// 串行化 RICOW_ROOT/RICOW_DB 环境变量操作 (并行测试会互相污染进程 env)。
    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn with_ricow_root(root: &str, f: impl FnOnce()) {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("RICOW_ROOT", root);
        f();
        std::env::remove_var("RICOW_ROOT");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_util::with_ricow_root;
    use std::collections::HashMap;

    // ---- 019 spec §七 R2: 人工确认必须来自交互终端 ----

    #[test]
    fn test_require_interactive_terminal_rejects_pipe() {
        // 非终端(管道/重定向/agent 工具调用) → 拒绝, 且错误要可执行
        let err = require_interactive_terminal(false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("交互终端"), "{msg}");
        assert!(msg.contains("管道"), "要写明管道无效: {msg}");
    }

    #[test]
    fn test_require_interactive_terminal_accepts_tty() {
        assert!(require_interactive_terminal(true).is_ok());
    }

    #[test]
    fn test_paths_follow_ricow_root() {
        with_ricow_root("/tmp/ricow-root-test", || {
            assert_eq!(
                strategies_dir(),
                std::path::PathBuf::from("/tmp/ricow-root-test/strategies")
            );
            assert_eq!(
                default_db_path(),
                std::path::PathBuf::from("/tmp/ricow-root-test/ricow.db")
            );
        });
        // RICOW_DB 单独覆盖优先 —— 用**纯函数**断言, 不经进程 env。
        // 教训 (2026-10-03): 此前此处直接 `set_var("RICOW_DB", ...)`, 而 `db_path_in` 会读
        // 该 env → 并行的其它用显式 root 的测试被静默重定向到同一个库,
        // 全量并行跑时偶发 `database is locked`。改为测纯函数即消除该污染。
        assert_eq!(
            db_path_with(None, std::path::Path::new("/tmp/ricow-root-test")),
            std::path::PathBuf::from("/tmp/ricow-root-test/ricow.db")
        );
        assert_eq!(
            db_path_with(
                Some(std::path::PathBuf::from("/tmp/custom.db")),
                std::path::Path::new("/tmp/ricow-root-test")
            ),
            std::path::PathBuf::from("/tmp/custom.db"),
            "RICOW_DB 覆盖须最优先"
        );
    }

    #[test]
    fn test_data_dir_resolution_rules() {
        let base = std::env::temp_dir().join(format!("ricow-root-rule-{}", std::process::id()));
        let empty = base.join("empty");
        let legacy = base.join("legacy");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        let platform = base.join("platform/ricow");

        // 1) 显式 RICOW_ROOT 优先于一切
        assert_eq!(
            resolve_root(Some(base.join("explicit")), legacy.clone(), Some(platform.clone())),
            base.join("explicit")
        );
        // 2) 空目录 → 平台标准数据目录
        assert_eq!(
            resolve_root(None, empty.clone(), Some(platform.clone())),
            platform,
            "空目录应用平台标准目录"
        );
        // 3) 现状回退: 目录里已有 strategies/ (或 ricow.db)
        std::fs::create_dir_all(legacy.join("strategies")).unwrap();
        assert_eq!(
            resolve_root(None, legacy.clone(), Some(platform.clone())),
            legacy,
            "已有 strategies/ 时应沿用当前目录 (不静默迁移)"
        );
        // 4) 无平台目录可取时回退 cwd
        assert_eq!(resolve_root(None, empty.clone(), None), empty);

        // 平台目录按各自约定拼装 (本机至少应返回一个含 ricow 的路径)
        if let Some(p) = platform_data_dir() {
            assert!(p.to_string_lossy().contains("ricow"), "实际: {p:?}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_paths_follow_resolved_root() {
        // 数据目录三条规则已由 test_data_dir_resolution_rules 覆盖; 此处校验派生路径与 root 一致。
        // 必须持 ENV_LOCK: 并行测试会临时设置 RICOW_ROOT, 不加锁会读到别家的值 (实测全量跑偶发失败)。
        let _guard = crate::commands::test_util::ENV_LOCK.lock().unwrap();
        std::env::remove_var("RICOW_ROOT");
        std::env::remove_var("RICOW_DB");
        let root = project_root();
        assert_eq!(strategies_dir(), root.join("strategies"));
        assert_eq!(default_db_path(), root.join("ricow.db"));
    }

    #[test]
    fn test_apply_manifest_defaults_injects() {
        use ricow_strategy::ConfigValue;
        use ricow_strategies::{ManifestParam, ParamType, StrategyManifest};
        // 2026-12-14: 内置策略已全部下线 (注册表为空), 本测试改用合成清单钉死回填机制:
        // 清单 [[params]] 声明 default 且用户未显式给的键 → 注入生效 params
        // (报告"测试参数"/params.json 全量可见); 用户显式值不被覆盖; 必填无 default 不注入。
        let mut params = HashMap::new();
        params.insert("pair".into(), ConfigValue::String("SOLUSDT".into()));
        params.insert("atr_mult".into(), ConfigValue::Float(2.0));
        let mut config = StrategyConfig {
            name: "t".into(),
            strategy_type: "synthetic_probe".into(),
            enabled: true,
            exchange: "binance".into(),
            params,
            dry_run_started_at: None,
            live_enabled: false,
            market: "spot".into(),
            position_mode: "one-way".into(),
            backtest: None,
        };
        let mk = |key: &str, default: Option<ConfigValue>, required: bool| ManifestParam {
            key: key.into(),
            name: key.into(),
            name_en: None,
            ty: ParamType::Str,
            desc: String::new(),
            desc_en: None,
            default,
            required,
            options: None,
            group: None,
        };
        let manifest = StrategyManifest {
            id: "synthetic_probe".into(),
            name: "合成清单".into(),
            name_en: None,
            market: "futures".into(),
            summary: String::new(),
            summary_en: None,
            description: None,
            description_en: None,
            suitable: None,
            unsuitable: None,
            params: vec![
                mk("pair", None, true),
                mk("atr_mult", Some(ConfigValue::Float(3.0)), false),
                mk("min_spacing_pct", Some(ConfigValue::Float(0.002)), false),
                mk("interval", Some(ConfigValue::String("1m".into())), false),
            ],
            position_mode: Some("one-way".into()),
            default_leverage: Some(3.0),
            backtest: Some(ricow_strategy::BacktestToml {
                fee_side: Some(0.0005),
                min_notional: Some(5.0),
                ..Default::default()
            }),
        };
        apply_manifest_defaults(&mut config, &manifest);
        assert_eq!(config.strategy_type, "synthetic_probe", "type 保持注册表 id 不变");
        assert!(config.get_str("script").is_none(), "不再注入 script 参数");
        // 声明了 default 的键被注入(f64 / string 两类)
        assert_eq!(
            config.params.get("min_spacing_pct").and_then(|v| v.as_f64()),
            Some(0.002),
            "清单默认值应注入生效 params"
        );
        assert_eq!(config.params.get("interval").and_then(|v| v.as_str()), Some("1m"));
        // 用户显式值不被覆盖
        assert_eq!(config.params.get("atr_mult").and_then(|v| v.as_f64()), Some(2.0));
        // 必填且无默认值的键(pair)不注入
        assert_eq!(config.params.get("pair").and_then(|v| v.as_str()), Some("SOLUSDT"));
        // market/position_mode/杠杆回填不受注入影响
        assert_eq!(config.market, "futures");
        assert_eq!(config.position_mode, "one-way");
        let bt = config.backtest.unwrap();
        assert_eq!(bt.leverage, Some(3.0), "default_leverage 应回填 [backtest].leverage");
        // `fee_side`/`min_notional` 不是 [[params]] 清单参数: 逐字段合并进生效 [backtest] 段。
        assert_eq!(bt.fee_side, Some(0.0005), "清单 [backtest].fee_side 应合并进生效配置");
        assert_eq!(bt.min_notional, Some(5.0), "清单 [backtest].min_notional 应合并进生效配置");
    }

    #[test]
    fn test_resolve_builtin_skips_non_builtin() {
        // 非注册表 id 原样返回。
        let config = StrategyConfig {
            name: "t".into(),
            strategy_type: "custom".into(),
            enabled: true,
            exchange: "binance".into(),
            params: HashMap::new(),
            dry_run_started_at: None,
            live_enabled: false,
            market: "spot".into(),
            position_mode: "one-way".into(),
            backtest: None,
        };
        assert_eq!(resolve_builtin(config).unwrap().strategy_type, "custom");
    }

    #[test]
    fn test_format_backtest_report_v2_core_and_stats() {
        // 规范 v2: 核心结果置顶 + 权益口径恒等式 + 买卖笔数/单笔极值推导 + 区块去重。
        use ricow_core::{OrderFill, OrderSide};
        let mk_fill = |side: OrderSide, sz: Decimal, px: Decimal| OrderFill {
            trade_id: None,
            exchange_order_id: String::new(),
            client_order_id: String::new(),
            pair: "XUSDT".into(),
            side,
            fill_price: px,
            fill_size: sz,
            fee: Decimal::ZERO,
            timestamp: chrono::Utc::now(),
            position_side: None,
        };
        let report = ricow_strategy::BacktestReport {
            total_trades: 3,
            realized_pnl: Decimal::from(100),
            total_fees: Decimal::from(2),
            net_pnl: Decimal::from(98), // 引擎口径: 已实现 − 手续费
            final_equity: Decimal::from(10150),
            funding_net: Some(Decimal::from(50)),
            unrealized_pnl: Some(Decimal::from(2)),
            total_turnover: Decimal::from(250),
            winning_trades: 3,
            // 名义: 100 / 50 / 100 → 最小 50 最大 100; 买 2 卖 1。
            fills: vec![
                mk_fill(OrderSide::Buy, Decimal::from(10), Decimal::from(10)),
                mk_fill(OrderSide::Buy, Decimal::from(1), Decimal::from(50)),
                mk_fill(OrderSide::Sell, Decimal::from(5), Decimal::from(20)),
            ],
            ..Default::default()
        };
        let text = format_backtest_report(&report, "H", Decimal::from(10000), true, &[]);
        // 头条 = 权益口径 (期末权益 − 投入), 分解恒等式: 100 + 2 − 2 + 50 = 150。
        assert!(text.contains("总盈亏 (权益口径): +150.00 (+1.50%)"), "{text}");
        assert!(
            text.contains(
                "= 已实现(落袋) +100.00 + 持仓盈亏(未实现) +2.00 − 手续费 2.00 + 资金费 +50.00"
            ),
            "{text}"
        );
        assert!(text.contains("净盈亏 (已实现口径): +98.00 (+0.98%)"), "{text}");
        // 买卖笔数与单笔金额极值由 fills 推导。
        assert!(text.contains("成交: 3 笔 (买 2 / 卖 1)"), "{text}");
        assert!(text.contains("单笔金额: 均 83.33 USDT (最小 50.00 / 最大 100.00)"), "{text}");
        // 去重纪律: 旧「回测概览」区块消失; 资金费不再在合约明细重复出现。
        assert!(!text.contains("回测概览"), "{text}");
        assert!(!text.contains("资金费净额: 50"), "{text}");
    }

    #[test]
    fn test_format_backtest_report_v2_spot_no_funding_line() {
        // 现货 (funding None): 分解无资金费项; 未实现由权益残差兜底 (引擎不记现货未实现)。
        let report = ricow_strategy::BacktestReport {
            total_trades: 1,
            realized_pnl: Decimal::from(10),
            total_fees: Decimal::from(1),
            net_pnl: Decimal::from(9),
            final_equity: Decimal::from(10020), // 残差 11 = 持仓盈亏(未实现)
            ..Default::default()
        };
        let text = format_backtest_report(&report, "H", Decimal::from(10000), false, &[]);
        assert!(text.contains("总盈亏 (权益口径): +20.00 (+0.20%)"), "{text}");
        assert!(
            text.contains("= 已实现(落袋) +10.00 + 持仓盈亏(未实现) +11.00 − 手续费 1.00"),
            "{text}"
        );
        assert!(!text.contains("资金费"), "现货分解不应出现资金费: {text}");
    }


}

// ---- 回测报告打印 (002: backtest 与 run 共用同一口径, 避免两处格式漂移) ----

/// `Option<f64>` 展示: 无值打 `n/a`。
pub(crate) fn fmt_opt(v: Option<f64>, digits: usize) -> String {
    match v {
        Some(x) => format!("{x:.digits$}"),
        None => "n/a".into(),
    }
}

/// 回测报告正文 (表头由调用方给出, 便于区分不同入口)。
///
/// **单一口径**(019 FR-014): 所有打印回测报告的入口都走本函数, 不各写一份格式化逻辑
/// (避免数字与定义漂移)。返回 String 而非直接打印 —— 由调用方决定去向。
pub(crate) fn format_backtest_report(
    report: &ricow_strategy::BacktestReport,
    header: &str,
    initial_cash: rust_decimal::Decimal,
    is_futures: bool,
    test_params: &[(String, String)],
) -> String {
    let mut out = String::new();
    line!(out, "{header}");
    // 正负号助手 (Decimal 的 Display 不响应 `+` 格式符, 正数需手工补号)。金额统一 2 位小数。
    // money: 先 round_dp 再格式化 —— rust_decimal 的 `{:.2}` 是**截断**不是四舍五入,
    // 且 round_dp 不补尾零, 必须二次格式化才能稳定显示两位小数。
    let money = |d: Decimal| format!("{:.2}", d.round_dp(2));
    let signed = |d: Decimal| {
        let r = d.round_dp(2);
        if r >= Decimal::ZERO {
            format!("+{r:.2}")
        } else {
            format!("{r:.2}")
        }
    };
    // ---- 核心结果 (规范 v2): 总盈亏分解置顶, 区间/标的/持仓/基准各一行; 其余明细后置 ----
    // 纯展示区块, 不改变任何既有指标口径。区块间零重复: 同一指标只在归属区块出现一次。
    // 口径说明: 引擎 net_pnl = 已实现 − 手续费 (不含未实现/资金费, 071 口径)。
    // 头条用**权益口径**总盈亏 (期末权益 − 投入), 分解恒等式精确成立:
    //   总盈亏 = 已实现 + 持仓盈亏(未实现) − 手续费 + 资金费。
    // 持仓盈亏优先取引擎 unrealized_pnl, 残差兜底 (现货引擎不单独记未实现)。
    let net_pct = if initial_cash != Decimal::ZERO {
        (report.net_pnl / initial_cash * Decimal::from(100)).to_f64().unwrap_or(0.0)
    } else {
        0.0
    };
    let fees = money(report.total_fees);
    let equity_abs = report.final_equity - initial_cash;
    let funding = report.funding_net.unwrap_or(Decimal::ZERO);
    let unreal = report.unrealized_pnl.unwrap_or(equity_abs - report.net_pnl - funding);
    let eq_pct = if initial_cash != Decimal::ZERO {
        (equity_abs / initial_cash * Decimal::from(100)).to_f64().unwrap_or(0.0)
    } else {
        0.0
    };
    line!(out, "  --- 核心结果 ---");
    line!(out, "  总盈亏 (权益口径): {} ({:+.2}%)", signed(equity_abs), eq_pct);
    if report.funding_net.is_some() {
        line!(
            out,
            "    = 已实现(落袋) {} + 持仓盈亏(未实现) {} − 手续费 {fees} + 资金费 {}",
            signed(report.realized_pnl),
            signed(unreal),
            signed(funding)
        );
    } else {
        line!(
            out,
            "    = 已实现(落袋) {} + 持仓盈亏(未实现) {} − 手续费 {fees}",
            signed(report.realized_pnl),
            signed(unreal)
        );
    }
    line!(
        out,
        "  净盈亏 (已实现口径): {} ({:+.2}%) = 已实现 − 手续费",
        signed(report.net_pnl),
        net_pct
    );
    line!(
        out,
        "  投入 → 期末权益: {} → {} USDT ({:+.2}%)",
        initial_cash,
        money(report.final_equity),
        report.equity_change_pct
    );
    if let (Some(st), Some(et)) = (report.start_time, report.end_time) {
        // 天数 = 时长/24h 四舍五入 (179 天差 1 分钟不应显示 178)。
        let days = ((et - st).num_hours() as f64 / 24.0).round() as i64;
        // 周期由 区间/根数 推导 (报告结构不带 interval 元数据, 仅展示用途);
        // 时长含端点误差, 按**相对误差最近**的候选周期归类。
        let interval = if report.total_bars > 0 {
            let secs = (et - st).num_milliseconds() as f64 / 1000.0 / report.total_bars as f64;
            let cands = [60.0, 300.0, 900.0, 3600.0, 14400.0, 86400.0];
            let names = ["1m", "5m", "15m", "1h", "4h", "1d"];
            let (best, err): (&str, f64) = cands
                .iter()
                .zip(names)
                .map(|(&c, n)| (n, (secs - c).abs() / c))
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap_or(("?", 1.0));
            if err < 0.2 {
                best
            } else {
                "?"
            }
        } else {
            "?"
        };
        line!(
            out,
            "  区间: {} ~ {} (UTC, {} 天, {} K 线, {} 根)",
            st.format("%Y-%m-%d %H:%M"),
            et.format("%Y-%m-%d %H:%M"),
            days,
            interval,
            report.total_bars
        );
    }
    // 标的价格 + 首次成交一行 (A3/A4)。
    match (report.first_open_price, report.first_entry) {
        (Some(fp), Some((t, side, sz, px))) => line!(
            out,
            "  标的: {} → {} ({:+.2}%) | 首次成交: {} {} {} @ {} (≈{} USDT)",
            fp.normalize(),
            report.final_price.normalize(),
            report.price_change_pct,
            t.format("%Y-%m-%d %H:%M"),
            if side == ricow_core::OrderSide::Buy { "买" } else { "卖" },
            sz.round_dp(8),
            px.round_dp(8),
            money(sz * px)
        ),
        (Some(fp), None) => line!(
            out,
            "  标的: {} → {} ({:+.2}%) | 首次成交: 无 (窗口内未成交)",
            fp.normalize(),
            report.final_price.normalize(),
            report.price_change_pct
        ),
        (None, Some((t, side, sz, px))) => line!(
            out,
            "  首次成交: {} {} {} @ {} (≈{} USDT)",
            t.format("%Y-%m-%d %H:%M"),
            if side == ricow_core::OrderSide::Buy { "买" } else { "卖" },
            sz.round_dp(8),
            px.round_dp(8),
            money(sz * px)
        ),
        (None, None) => {}
    }
    // 期末持仓 (A5): 有仓给方向/均价/市值/浮动盈亏; 无仓必须说明原因 (规范禁止事项)。
    if report.final_pos_size != Decimal::ZERO {
        match (&report.final_pos_dir, report.final_pos_avg_price) {
            (Some(dir), Some(avg)) => {
                let dir_cn = if dir == "long" { "多头" } else { "空头" };
                let mv = money(report.final_pos_size * report.final_price);
                match report.unrealized_pnl {
                    Some(u) => line!(
                        out,
                        "  期末持仓: {} {} @ 均价 {} (市值 {}, 浮动盈亏 {})",
                        dir_cn,
                        report.final_pos_size.round_dp(8),
                        avg.round_dp(8),
                        mv,
                        signed(u)
                    ),
                    None => line!(
                        out,
                        "  期末持仓: {} {} @ 均价 {} (市值 {})",
                        dir_cn,
                        report.final_pos_size.round_dp(8),
                        avg.round_dp(8),
                        mv
                    ),
                }
            }
            _ if !is_futures => match report.coin_change_pct {
                Some(p) => line!(
                    out,
                    "  期末持仓: {} → {} (市值 {}, 较建仓后 {:+.2}%)",
                    report.base_coin_size.round_dp(8),
                    report.final_pos_size.round_dp(8),
                    money(report.final_pos_size * report.final_price),
                    p
                ),
                None => line!(
                    out,
                    "  期末持仓: 0 → {} (市值 {}; 期初无仓, 无基准%)",
                    report.final_pos_size.round_dp(8),
                    money(report.final_pos_size * report.final_price)
                ),
            },
            _ => line!(
                out,
                "  期末持仓: {} (市值 {})",
                report.final_pos_size.round_dp(8),
                money(report.final_pos_size * report.final_price)
            ),
        }
    } else if let Some(cp) = report.close_pnl_realized {
        line!(out, "  期末持仓: 无 (--close-at-end 强平落袋 {})", signed(cp));
    } else if report.total_trades == 0 {
        line!(out, "  期末持仓: 无 (窗口内未成交)");
    } else {
        line!(out, "  期末持仓: 无 (自然平完)");
    }
    if report.close_at_end_applied {
        line!(out, "  [期末强制平仓: 已按期末价平掉全部方向仓 (--close-at-end)]");
    }
    line!(
        out,
        "  期末现金: {} USDT (建仓后 {} → 期末, {:+.2}%)",
        money(report.final_cash),
        money(report.base_cash),
        report.cash_change_pct
    );
    // 基准对照一行 (A7); 底部「基准对照」区块保留 (自建仓口径等细节看那里)。
    if let Some(ret) = report.benchmark_return_pct {
        let dd = report
            .benchmark_max_drawdown
            .map(|v| format!("{:.2}%", v * Decimal::from(100)))
            .unwrap_or_else(|| "n/a".into());
        match report.strategy_return_since_entry_pct {
            Some(s) => {
                line!(out, "  基准对照: 满仓持有 {ret:+.2}% (最大回撤 {dd}) / 策略自建仓 {s:+.2}%")
            }
            None => line!(out, "  基准对照: 满仓持有 {ret:+.2}% (最大回撤 {dd})"),
        }
    }
    // ---- 交易统计 (规范 v2 B 区): 笔数/盈亏笔数/单笔极值/单笔金额, 一块讲完 ----
    line!(out, "  --- 交易统计 ---");
    // 买/卖笔数与单笔名义极值由 fills 推导 (fills 保留上限截断时如实标注)。
    let mut buy_cnt = 0u64;
    let mut sell_cnt = 0u64;
    let mut min_notional: Option<Decimal> = None;
    let mut max_notional: Option<Decimal> = None;
    for f in &report.fills {
        if f.side == ricow_core::OrderSide::Buy {
            buy_cnt += 1;
        } else {
            sell_cnt += 1;
        }
        let n = (f.fill_size * f.fill_price).round_dp(2);
        min_notional = Some(min_notional.map_or(n, |m| m.min(n)));
        max_notional = Some(max_notional.map_or(n, |m| m.max(n)));
    }
    let fills_note = if (report.fills.len() as u64) < report.total_trades {
        format!("; 买卖/极值按最近 {} 笔 fills 统计, 已被保留上限截断", report.fills.len())
    } else {
        String::new()
    };
    // 038 P1-A: 限价成交假设的暴露面。撮合模型是"bar 内价格**触及**限价即按限价 100% 全成" ——
    // 忽略排队位置, 对网格类策略会**系统性高估**成交率与收益; 收紧手段 = `limit_fill_penetration_bps`。
    let limit_fills = report.limit_fills;
    let filled_total = limit_fills + report.market_fills;
    let limit_share =
        if filled_total == 0 { 0.0 } else { limit_fills as f64 / filled_total as f64 * 100.0 };
    line!(
        out,
        "  成交: {} 笔 (买 {} / 卖 {}{}) | 限价 {} ({:.1}%) / 市价 {} | 拒单 {}",
        report.total_trades,
        buy_cnt,
        sell_cnt,
        fills_note,
        limit_fills,
        limit_share,
        report.market_fills,
        report.rejected_count
    );
    line!(
        out,
        "  盈利/亏损: {} / {} (胜率 {:.2}%) | 盈亏比 {} | 平均盈利/亏损: {}",
        report.winning_trades,
        report.losing_trades,
        report.win_rate * 100.0,
        fmt_opt(report.profit_factor, 2),
        match (report.avg_win, report.avg_loss) {
            (Some(w), Some(l)) => format!("{w:.2} / {l:.2} USDT"),
            _ => "n/a".into(),
        }
    );
    match (report.best_trade, report.worst_trade) {
        (Some(b), Some(w)) => line!(out, "  单笔盈亏: 最佳 {} / 最差 {} USDT", signed(b), signed(w)),
        _ => line!(out, "  单笔盈亏: 最佳/最差 n/a"),
    }
    if report.total_trades > 0 {
        let avg = money(report.total_turnover / Decimal::from(report.total_trades));
        match (min_notional, max_notional) {
            (Some(mn), Some(mx)) => line!(
                out,
                "  单笔金额: 均 {} USDT (最小 {} / 最大 {}) | 总成交额 {} (单边累计)",
                avg,
                money(mn),
                money(mx),
                money(report.total_turnover)
            ),
            _ => line!(
                out,
                "  单笔金额: 均 {} USDT | 总成交额 {} (单边累计)",
                avg,
                money(report.total_turnover)
            ),
        }
    }
    line!(
        out,
        "  手续费: {} USDT (占成交额 {:.4}%)",
        fees,
        report.fee_ratio * Decimal::from(100)
    );
    let pen_note = if report.limit_fill_penetration_bps == 0 {
        "触及即成交, 属乐观假设(未计排队位置)"
    } else {
        "已要求穿透限价, 较接近真实排队"
    };
    line!(
        out,
        "  限价撮合假设: 穿透 {} bps — {pen_note}",
        report.limit_fill_penetration_bps
    );
    // ---- 风险指标 ----
    line!(out, "  --- 风险指标 (rf = {:.2}%/年) ---", report.risk_free_rate);
    line!(
        out,
        "  最大回撤 {:.2}% | 年化 {} | 波动 {} | 夏普 {} | 索提诺 {} | Calmar {}",
        report.max_drawdown * Decimal::from(100),
        fmt_opt(report.annual_return.map(|v| v * 100.0), 2),
        fmt_opt(report.annual_volatility.map(|v| v * 100.0), 2),
        fmt_opt(report.sharpe, 2),
        fmt_opt(report.sortino, 2),
        fmt_opt(report.calmar, 2)
    );
    // ---- 合约明细 (032+ 可观测性: 资金费/强平/敞口/分侧) ----
    if is_futures {
        line!(out, "  --- 合约明细 ---");
        // 资金费净额已在「核心结果」分解行列出 (去重纪律); 仅未触发结算时在此补注。
        if report.funding_net.is_none() {
            line!(out, "  资金费净额: 0 (未触发 8h 结算)");
        }
        line!(out, "  强平次数: {}", report.liquidation_count.unwrap_or(0));
        // 合约: 持仓币数无意义 (K8), 以名义敞口替代。
        match report.final_notional {
            Some(n) => line!(
                out,
                "  期末名义敞口: {} USDT ({:+.2}% vs 建仓后)",
                money(n),
                report.nominal_exposure_pct.unwrap_or(0.0)
            ),
            None => line!(out, "  期末名义敞口: 0 (期末无持仓)"),
        }
        if let Some(mn) = report.max_notional {
            line!(out, "  峰值名义敞口: {} USDT", money(mn));
        }
        // 013 FR-006: hedge 按侧明细 (与交易所账单对照 —— 真实清算只影响单侧)
        if let Some(h) = &report.hedge_sides {
            line!(
                out,
                "  按侧明细 (hedge): LONG 强平 {} 次 / 钱包 {} ; SHORT 强平 {} 次 / 钱包 {}",
                h.liquidation_count_long,
                money(h.wallet_long),
                h.liquidation_count_short,
                money(h.wallet_short)
            );
        }
        match (report.realized_long, report.realized_short) {
            (Some(l), Some(s)) => {
                line!(
                    out,
                    "  已实现分侧: 多头侧 {} / 空头侧 {}",
                    money(l),
                    money(s)
                );
                if let Some((lc, sc, nc)) = report.fills_side_counts {
                    line!(out, "  成交分侧: 多头侧 {lc} / 空头侧 {sc} / 无侧 {nc}");
                }
            }
            (Some(l), None) => line!(out, "  已实现盈亏 (多头侧): {}", money(l)),
            (None, Some(s)) => line!(out, "  已实现盈亏 (空头侧): {}", money(s)),
            (None, None) => {}
        }
    }
    // ---- 策略统计 (032+ state_snapshot 透传; 引擎不解释键名) ----
    if !report.strategy_stats.is_empty() {
        line!(out, "  --- 策略统计 ---");
        let mut stats = report.strategy_stats.clone();
        stats.sort();
        for (k, v) in &stats {
            line!(out, "  {k} = {v}");
        }
    }
    // 测试参数区块 (032+ 可观测性): 生效配置全量通用 dump, 沉底。
    // 架构铁律: 只搬运 key-value, 不点名任何策略参数。
    if !test_params.is_empty() {
        line!(out, "  --- 测试参数 (生效配置全量) ---");
        let mut tp = test_params.to_vec();
        tp.sort();
        for (k, v) in &tp {
            line!(out, "  {k} = {v}");
        }
    }
    // ---- 023 T8: 基准对照 (以首次成交价、同时点、同本金起算) ----
    match (report.benchmark_entry_price, report.benchmark_return_pct) {
        (Some(px), Some(ret)) => {
            line!(
                out,
                "  --- 基准对照 (从首次成交价 {} 起算) ---",
                px.round_dp(8)
            );
            match report.strategy_return_since_entry_pct {
                Some(s) => line!(out, "  策略 (自建仓起算): {:+.2}%", s),
                None => line!(out, "  策略 (自建仓起算): n/a"),
            }
            line!(
                out,
                "  满仓持有 (同本金全额买入): {:+.2}%  最大回撤 {}",
                ret,
                fmt_opt(
                    report.benchmark_max_drawdown.map(|v| v.to_f64().unwrap_or(0.0) * 100.0),
                    2
                )
            );
        }
        _ => line!(out, "  基准对照: 窗口内无成交(未建仓), 无满仓持有基准可比"),
    }
    // #021: 窗口口径说明 —— 报告数字随窗口滑动, 不加这句易被误读成可跨时刻比较。
    line!(
        out,
        "  窗口口径: 本报告基于「截至运行时刻的最近 N 天」(或显式 --start/--end)的滑动窗口; \
         不同时刻重跑的数字会随窗口滑动而变化, 不可直接比较 —— 固定 --start/--end 后结果才可复现。"
    );
    out
}

/// Dry Run 起点留痕 (002 FR-006): 首次以 Dry Run 运行时, 把起点写进策略 TOML 的 `dry_run_started_at`。
///
/// - 只在 `strategies/<name>.toml` **已存在**时写回 (直跑/内置策略无文件 → 返回 None, 不凭空建文件);
/// - 已记录过(`dry_run_started_at` 非空)由调用方判断, 本函数不做覆盖。
pub(crate) fn record_dry_run_start(
    config: &StrategyConfig,
) -> CoreResult<Option<std::path::PathBuf>> {
    let path = strategies_dir().join(format!("{}.toml", config.name));
    if !path.exists() {
        return Ok(None);
    }
    let mut out = config.clone();
    // 字段类型是 ISO8601 字符串 (见 StrategyConfig), 与既有 TOML 写法 `2026-07-18T00:00:00Z` 一致
    out.dry_run_started_at = Some(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
    let toml_str =
        out.to_toml().map_err(|e| CoreError::Parse(format!("策略 TOML 序列化失败: {e}")))?;
    std::fs::write(&path, toml_str)
        .map_err(|e| CoreError::Exchange(format!("写 {} 失败: {e}", path.display())))?;
    Ok(Some(path))
}

/// 风险确认记录路径 (018): `$RICOW_ROOT/risk_ack.json`(数据目录内的自有文件, 不新增 DB 表)。
pub(crate) fn risk_ack_path() -> std::path::PathBuf {
    project_root().join("risk_ack.json")
}

/// 是否已完成首次使用风险确认 (018): 记录存在且 schema 版本匹配。
pub(crate) fn risk_acked() -> bool {
    let Ok(text) = std::fs::read_to_string(risk_ack_path()) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    v.get("version").and_then(|x| x.as_u64()) == Some(RISK_ACK_VERSION)
}

/// 风险确认 schema 版本: 披露内容有实质变化时递增 → 触发重新确认。
const RISK_ACK_VERSION: u64 = 1;

/// 写入风险确认记录 (018), 返回路径。
pub(crate) fn write_risk_ack() -> CoreResult<std::path::PathBuf> {
    let path = risk_ack_path();
    let body = serde_json::json!({
        "version": RISK_ACK_VERSION,
        "acked_at": chrono::Utc::now().to_rfc3339(),
        "disclosure": ricow_engine::RISK_DISCLOSURE,
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap_or_default())
        .map_err(|e| CoreError::Exchange(format!("写 {} 失败: {e}", path.display())))?;
    Ok(path)
}
