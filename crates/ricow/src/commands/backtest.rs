//! `ricow backtest` — 命令行回测。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use clap::Args;
use ricow_core::{Balance, CoreError, CoreResult};
use ricow_engine::Engine;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::commands::{format_backtest_report, pad_display};
use ricow_strategy::{BacktestParams, BacktestToml, ConfigValue, Context, StrategyConfig};

/// `YYYY-MM-DD` -> 当日 00:00 UTC 毫秒 (回测窗口边界用)。
fn parse_ymd_ms(s: &str) -> CoreResult<i64> {
    let d = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|e| CoreError::InvalidArgument(format!("--start/--end 需 YYYY-MM-DD: {e}")))?;
    Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis())
}

#[derive(Args, Default)]
pub struct BacktestArgs {
    /// 策略 (内置策略 id 或已部署策略名; 内置策略与中文名见 `ricow ai` 的 list_templates 或 Web 策略面板; exec API 见 specs/lua-api.md)
    #[arg(long)]
    pub strategy: String,
    /// 交易对 (TOML 策略已含 pair 时可省略; 直跑模式必填)
    #[arg(long)]
    pub pair: Option<String>,
    /// 回测天数 (默认 90)
    #[arg(long)]
    pub days: Option<u32>,

    /// 回测窗口起点 (YYYY-MM-DD, UTC); 与 --end 配套, 覆盖 --days (按自然年月分段用)。
    #[arg(long)]
    pub start: Option<String>,

    /// 回测窗口终点 (YYYY-MM-DD, UTC, 不含); 缺省 = 现在。
    #[arg(long)]
    pub end: Option<String>,
    /// K 线间隔 (1m/5m/15m/1h/4h/1d, 默认 1h)
    #[arg(long)]
    pub interval: Option<String>,
    /// K 线数据源市场 (spot|futures; 缺省跟随策略 market)。仅影响拉哪套 K 线,
    /// 不改策略/引擎的 market 语义 —— 现货↔合约同 symbol 价格有 ~几 bps 基差,
    /// 等价性对照 (现货策略 vs 期货只多头) 必须喂同一序列才能逐笔对齐 (032)。
    #[arg(long = "klines-market")]
    pub klines_market: Option<String>,
    /// lua 脚本路径 (strategy=lua 时必填)
    #[arg(long)]
    pub script: Option<String>,
    /// 策略参数透传, 格式 key=value (可重复)
    #[arg(long = "param")]
    pub params: Vec<String>,
    // ---- 回测参数覆盖 (三层配置最上层, 见 specs/backtest.md §三; None = 不覆盖) ----
    /// maker/taker 手续费同设 (bps)
    #[arg(long)]
    pub fee: Option<f64>,
    /// maker 手续费 (bps)
    #[arg(long = "fee-maker")]
    pub fee_maker: Option<f64>,
    /// taker 手续费 (bps)
    #[arg(long = "fee-taker")]
    pub fee_taker: Option<f64>,
    /// 单边费率 (比率, 0.001 = 0.1%/边; 策略 sizing 读取, 覆盖策略 `[backtest].fee_side` 声明)
    #[arg(long = "fee-side")]
    pub fee_side: Option<f64>,
    /// 单笔最小名义 (quote; 策略防碎单阈值, 覆盖策略 `[backtest].min_notional` 声明)
    #[arg(long = "min-notional")]
    pub min_notional: Option<f64>,
    /// 市价滑点 (bps)
    #[arg(long = "slippage-bps")]
    pub slippage_bps: Option<f64>,
    /// 限价成交所需穿透深度 (bps; 默认 0 = 触及即成交, 属乐观假设)。>0 时须穿透限价才算成交。
    #[arg(long = "limit-fill-penetration-bps")]
    pub limit_fill_penetration_bps: Option<f64>,
    /// 初始现金 (quote; 默认 100000, 见内核 BacktestParams::default)
    #[arg(long)]
    pub cash: Option<f64>,
    /// 合约杠杆 (逐仓, 1-10; 超 10x 需 --max-leverage 显式放宽)
    #[arg(long)]
    pub leverage: Option<f64>,
    /// 合约杠杆上限 (默认 10; 放宽 = 知情, 超 10x 与长期盈利目标相悖)
    #[arg(long = "max-leverage")]
    pub max_leverage: Option<f64>,
    /// 维持保证金率 MMR (%, 默认随 symbol 内置首档表, 表外 1.0)
    #[arg(long = "mmr-pct")]
    pub mmr_pct: Option<f64>,
    /// 资金费率 /8h (比率, 默认 0.0001; 0 = 关闭)
    #[arg(long = "funding-rate")]
    pub funding_rate: Option<f64>,
    /// 市场类型 spot|futures (默认随策略 TOML / spot)
    #[arg(long)]
    pub market: Option<String>,
    /// 持仓模式 one-way|hedge (默认随策略 TOML / one-way)
    #[arg(long = "position-mode")]
    pub position_mode: Option<String>,
    // ---- 敏感性扫描 (036; 分析文档第四节) ----
    /// 滑点敏感性: 同一策略同一窗口按多档滑点(bps)各跑一次, 看结论是否翻转。
    /// 省略档位即用默认阶梯 0,5,10; 例: `--sensitivity 0,3,6,12`
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    pub sensitivity: Option<String>,
    /// 费用敏感性: 按多档手续费(bps)各跑一次 (每档把 maker/taker 同设, 与 `--fee` 同口径)。
    /// 省略档位即用默认阶梯 5,10,20; 例: `--sensitivity-fee 2,5,10,20`
    #[arg(long = "sensitivity-fee", num_args = 0..=1, default_missing_value = "")]
    pub sensitivity_fee: Option<String>,
    /// 期末强制平仓: 回测收尾按期末价平掉所有方向仓, 报告净盈亏为"已实现、干净"口径
    /// (032+ 可观测性; 默认 false = 行为与历史逐位一致)。
    #[arg(long = "close-at-end")]
    pub close_at_end: bool,
    /// 导出目录: 回测参数 / 逐笔成交 / 权益曲线 / 报告全文写入该目录 (032+ 可观测性)。
    #[arg(long = "export-dir")]
    pub export_dir: Option<String>,
}

/// 解析 `key=value` 参数: 值按 f64 优先, 否则字符串。
pub(crate) fn parse_param(s: &str) -> Option<(String, ConfigValue)> {
    let (key, value) = s.split_once('=')?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return None;
    }
    let value = value.trim();
    // true/false(不区分大小写)→ Boolean: Lua 侧 ctx:config_bool 只认 ConfigValue::Boolean,
    // 若落到 String 就会恒读成 false(2026-09-18 踩坑: `--param enter_at_start=true` 不生效)。
    let cv = match value.to_ascii_lowercase().as_str() {
        "true" => ConfigValue::Boolean(true),
        "false" => ConfigValue::Boolean(false),
        _ => match value.parse::<f64>() {
            Ok(f) => ConfigValue::Float(f),
            Err(_) => ConfigValue::String(value.to_string()),
        },
    };
    Some((key, cv))
}

/// Web 指标卡结构化摘要 (P0-2/P1-6): 与文本报告同一份 [`ricow_strategy::BacktestReport`],
/// 只做标量投影 —— 前端不再解析报告文本。Decimal 一律转 f64 (展示用, 非清算口径)。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct MetricsSummary {
    pub pair: String,
    pub interval: String,
    pub days: u32,
    pub is_futures: bool,
    pub total_bars: usize,
    pub total_trades: u64,
    pub rejected_count: u64,
    pub net_pnl: f64,
    pub total_fees: f64,
    /// 039: 已实现盈亏 (未扣手续费)。前端用它给平仓明细表做"求和 == 已实现盈亏"的一致性副标。
    pub realized_pnl: f64,
    /// 039: 平仓事件总次数 (明细表可能被截断, 用它如实报数)。
    pub closed_trades_total: u64,
    pub win_rate: f64,
    pub max_drawdown_pct: f64,
    pub equity_change_pct: f64,
    pub benchmark_return_pct: Option<f64>,
    pub benchmark_max_drawdown_pct: Option<f64>,
    pub annual_return_pct: Option<f64>,
    pub annual_volatility_pct: Option<f64>,
    pub sharpe: Option<f64>,
    pub sortino: Option<f64>,
    pub calmar: Option<f64>,
    pub profit_factor: Option<f64>,
    pub turnover_ratio: f64,
    pub final_equity: f64,
    pub initial_cash: f64,
    pub data_source: String,
    pub fee_ratio_pct: f64,
}

impl BacktestOutcome {
    pub(crate) fn metrics(&self) -> MetricsSummary {
        let r = &self.report;
        MetricsSummary {
            pair: self.pair.clone(),
            interval: self.interval.clone(),
            days: self.days,
            is_futures: self.is_futures,
            total_bars: r.total_bars,
            total_trades: r.total_trades,
            rejected_count: r.rejected_count,
            net_pnl: r.net_pnl.to_f64().unwrap_or(0.0),
            total_fees: r.total_fees.to_f64().unwrap_or(0.0),
            realized_pnl: r.realized_pnl.to_f64().unwrap_or(0.0),
            closed_trades_total: r.closed_trades_total,
            win_rate: r.win_rate,
            max_drawdown_pct: r.max_drawdown.to_f64().unwrap_or(0.0) * 100.0,
            equity_change_pct: r.equity_change_pct,
            benchmark_return_pct: r.benchmark_return_pct,
            benchmark_max_drawdown_pct: r
                .benchmark_max_drawdown
                .and_then(|v| v.to_f64())
                .map(|v| v * 100.0),
            annual_return_pct: r.annual_return.map(|v| v * 100.0),
            annual_volatility_pct: r.annual_volatility.map(|v| v * 100.0),
            sharpe: r.sharpe,
            sortino: r.sortino,
            calmar: r.calmar,
            profit_factor: r.profit_factor,
            turnover_ratio: r.turnover_ratio,
            final_equity: r.final_equity.to_f64().unwrap_or(0.0),
            initial_cash: self.initial_cash.to_f64().unwrap_or(0.0),
            data_source: self.data_source.clone(),
            fee_ratio_pct: r.fee_ratio.to_f64().unwrap_or(0.0) * 100.0,
        }
    }
}

/// 回测的「解析后执行输入」(032 US3 T025): CLI `ricow backtest` 与 Web 异步回测作业
/// (`POST /api/backtest`) 先各自把入参组装成本结构, 再调**同一个** [`run_backtest_core`],
/// 保证页面与命令行的 K 线拉取/预热/撮合/报告口径零分叉 (FR-019, 报告唯一来源 format_backtest_report)。
#[derive(Debug, Clone)]
pub(crate) struct BacktestRunSpec {
    /// 数据目录(定位 `strategies/<name>.toml`; CLI=project_root, Web=WebState.root)。
    pub(crate) root: PathBuf,
    /// 策略: 已部署策略名/内置 id(命中实例 TOML)或可直跑的内置类型名 / "lua"。
    pub(crate) strategy: String,
    /// 交易对(TOML 已含 pair 时可缺省; 直跑模式必填)。
    pub(crate) pair: Option<String>,
    /// 回测天数(默认 90; start/end 显式窗口会覆盖)。
    pub(crate) days: u32,
    /// K 线间隔: 1m/5m/15m/1h/4h/1d(默认 1h)。
    pub(crate) interval: String,
    /// 窗口起点 YYYY-MM-DD(UTC)。
    pub(crate) start: Option<String>,
    /// 窗口终点 YYYY-MM-DD(UTC, 不含); 缺省=现在。
    pub(crate) end: Option<String>,
    /// 市场 spot|futures(None=随策略 TOML / spot)。
    pub(crate) market: Option<String>,
    /// 持仓模式 one-way|hedge(None=随策略 TOML / one-way)。
    pub(crate) position_mode: Option<String>,
    /// 策略参数覆盖(已按类型解析; CLI 来自 key=value, Web 来自 JSON)。
    pub(crate) params: HashMap<String, ConfigValue>,
    /// 直跑 lua 模式的脚本路径(仅 CLI `--script`; Web 首期不提供)。
    pub(crate) script_path: Option<PathBuf>,
    /// 054 P1: **内存 Lua 代码**直跑 —— 给 AI 生成后**尚未落盘**的代码做验证回测。
    ///
    /// `Some` 时**不再**按 `strategy` 去磁盘找 `strategies/<name>.toml`, 而是用
    /// [`ricow_engine::create_strategy`] 现场编译(与 Web 保存端点**同一道编译门禁**),
    /// 于是"先验证、再落盘"与"落盘后回测"走的是**同一套** K 线拉取 / 预热 / 撮合 / 报告口径。
    ///
    /// 刻意不做成"先落盘再回测": 那样用户会先看到一个未经任何历史检验的策略文件,
    /// 删不删都别扭(审计 #1)。
    pub(crate) raw_code: Option<String>,
    // ---- 回测参数三层覆盖的最上层 (None=不覆盖, 见 specs/backtest.md §三) ----
    /// maker/taker 手续费同设 (bps)。
    pub(crate) fee: Option<f64>,
    /// maker 手续费 (bps)。
    pub(crate) fee_maker: Option<f64>,
    /// taker 手续费 (bps)。
    pub(crate) fee_taker: Option<f64>,
    /// 单边费率 (比率; 写回 params 池 `fee_side`, 策略 sizing 读取)。
    pub(crate) fee_side: Option<f64>,
    /// 单笔最小名义 (quote; 写回 params 池 `min_notional`)。
    pub(crate) min_notional: Option<f64>,
    /// 市价滑点 (bps)。
    pub(crate) slippage_bps: Option<f64>,
    /// 038 P1-A: 限价成交所需穿透深度 (bps)。
    pub(crate) limit_fill_penetration_bps: Option<f64>,
    /// 初始现金 (quote)。
    pub(crate) cash: Option<f64>,
    /// 合约杠杆 (逐仓)。
    pub(crate) leverage: Option<f64>,
    /// 合约杠杆上限。
    pub(crate) max_leverage: Option<f64>,
    /// 维持保证金率 MMR (%)。
    pub(crate) mmr_pct: Option<f64>,
    /// 资金费率 /8h。
    pub(crate) funding_rate: Option<f64>,
    /// K 线数据源市场 spot|futures(None=跟随策略 market; 仅解耦拉数, 不改策略/引擎语义)。
    pub(crate) klines_market: Option<String>,
    /// CLI 是否显式给了 --interval (true = 运行时覆盖清单默认值)。
    pub(crate) interval_explicit: bool,
    /// 期末强制平仓 (032+ 可观测性; false = 行为与历史逐位一致)。
    pub(crate) close_at_end: bool,
    /// 导出目录 (032+ 可观测性): 参数 / 逐笔成交 / 权益曲线 / 报告全文写入该目录。
    pub(crate) export_dir: Option<String>,
}

impl BacktestRunSpec {
    /// CLI 组装: 解析 `key=value` 参数、填默认值(与旧 `run_backtest` 的 unwrap_or 同值)。
    pub(crate) fn from_cli_args(root: PathBuf, args: BacktestArgs) -> Self {
        let BacktestArgs {
            strategy,
            pair,
            days,
            start,
            end,
            interval,
            script,
            params,
            fee,
            fee_maker,
            fee_taker,
            fee_side,
            min_notional,
            slippage_bps,
            limit_fill_penetration_bps,
            cash,
            leverage,
            max_leverage,
            mmr_pct,
            funding_rate,
            market,
            position_mode,
            klines_market,
            close_at_end,
            export_dir,
            // 敏感性是 CLI 编排层的事(扫多轮), 不进单次回测的输入 -> 此处刻意丢弃。
            sensitivity: _,
            sensitivity_fee: _,
        } = args;
        let mut overrides = HashMap::new();
        for p in params {
            if let Some((k, v)) = parse_param(&p) {
                overrides.insert(k, v);
            }
        }
        let interval_explicit = interval.is_some();
        Self {
            root,
            strategy,
            pair,
            days: days.unwrap_or(90),
            interval: interval.unwrap_or_else(|| "1h".to_string()),
            start,
            end,
            market,
            position_mode,
            params: overrides,
            script_path: script.map(PathBuf::from),
            raw_code: None,
            fee,
            fee_maker,
            fee_taker,
            fee_side,
            min_notional,
            slippage_bps,
            limit_fill_penetration_bps,
            cash,
            leverage,
            max_leverage,
            mmr_pct,
            funding_rate,
            klines_market,
            interval_explicit,
            close_at_end,
            export_dir,
        }
    }

    /// 组装回测参数三层覆盖表(原 `apply_backtest_cli` 的映射段; CLI/Web 共用, 不重复)。
    fn backtest_overrides(&self) -> BacktestToml {
        let mut ov = BacktestToml::default();
        if let Some(v) = self.fee {
            ov.fee_maker_bps = Some(v);
            ov.fee_taker_bps = Some(v);
        }
        if let Some(v) = self.fee_maker {
            ov.fee_maker_bps = Some(v);
        }
        if let Some(v) = self.fee_taker {
            ov.fee_taker_bps = Some(v);
        }
        if let Some(v) = self.fee_side {
            ov.fee_side = Some(v);
        }
        if let Some(v) = self.min_notional {
            ov.min_notional = Some(v);
        }
        if let Some(v) = self.slippage_bps {
            ov.slippage_bps = Some(v);
        }
        if let Some(v) = self.limit_fill_penetration_bps {
            ov.limit_fill_penetration_bps = Some(v);
        }
        if let Some(v) = self.cash {
            ov.initial_cash = Some(v);
        }
        if let Some(v) = self.leverage {
            ov.leverage = Some(v);
        }
        if let Some(v) = self.max_leverage {
            ov.max_leverage = Some(v);
        }
        if let Some(v) = self.mmr_pct {
            ov.mmr_pct = Some(v);
        }
        if let Some(v) = self.funding_rate {
            ov.funding_rate_8h = Some(v);
        }
        ov
    }
}

/// 构造回测配置(可注入数据目录): 命中 `<root>/strategies/<name>.toml` → TOML 加载并叠加
/// 参数覆盖; 未命中 → 内置类型直跑(pair 必填; `strategy=lua` 时读 script_path 文件)。
///
/// 引擎/CLI 生产代码不写死任何策略参数名(`pair`/`script`/`interval` 为通用键豁免)。
fn load_run_config(
    root: &Path,
    strategy: &str,
    pair: Option<&str>,
    script_path: Option<&Path>,
    overrides: HashMap<String, ConfigValue>,
) -> CoreResult<StrategyConfig> {
    let strategies_dir = crate::commands::ensure_strategies_dir_in(root)?;
    let toml_path = strategies_dir.join(format!("{strategy}.toml"));
    if toml_path.exists() {
        let mut config = crate::commands::load_strategy_toml(&strategies_dir, strategy)?;
        config.params.extend(overrides);
        return Ok(config);
    }

    // #020: 错策略名不冒"unsupported strategy" —— 未命中 TOML 且不是可直跑 id(lua/目录内策略)
    // 时, 如实报不存在并列出可用策略名 (与 --strategy 帮助同源: strategies::catalog)。
    if strategy != "lua" && crate::commands::templates::find(strategy).is_none() {
        let mut names = crate::commands::templates::names();
        names.sort();
        return Err(CoreError::InvalidArgument(format!(
            "策略 {strategy} 不存在: strategies/{strategy}.toml 不存在, 也不是内置模板 id。\
             可用策略({}): {} (说明与参数见 Web 策略面板或 `ricow ai` 的 list_templates)",
            names.len(),
            names.join(", ")
        )));
    }

    // 直跑模式: 只传运行环境信息(pair)与 lua 脚本; 参数全部由 Lua 自己的 fallback 默认决定。
    let pair = pair.map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
        CoreError::InvalidArgument("直跑模式需要 --pair <pair> (或使用已部署策略名)".into())
    })?;
    let mut params: HashMap<String, ConfigValue> = HashMap::new();
    params.insert("pair".into(), ConfigValue::String(pair.to_string()));
    if strategy == "lua" {
        let script = script_path
            .ok_or_else(|| CoreError::InvalidArgument("lua 策略需要 --script <path>".into()))?;
        let code = std::fs::read_to_string(script)
            .map_err(|e| CoreError::InvalidArgument(format!("读取脚本失败: {e}")))?;
        params.insert("script".into(), ConfigValue::String(code));
    }
    params.extend(overrides);

    crate::commands::resolve_builtin_script(StrategyConfig {
        name: format!("{strategy}-{pair}"),
        strategy_type: strategy.to_string(),
        enabled: true,
        exchange: "binance".into(),
        params,
        dry_run_started_at: None,
        live_enabled: false,
        market: "spot".into(),
        position_mode: "one-way".into(),
        backtest: None,
    })
}

/// 构造回测配置: 命中 strategies/<name>.toml → TOML 加载 (--param 透传覆盖);
/// 未命中 → 策略类型直跑 (旧逻辑, 默认参数)。
///
/// 仅供既有单测使用(T025 后生产路径走 `BacktestRunSpec` + [`load_run_config`]);
/// 数据目录取全局 project_root, 参数来自 CLI `key=value`。
#[cfg(test)]
fn resolve_config(args: &BacktestArgs) -> CoreResult<StrategyConfig> {
    let mut overrides: HashMap<String, ConfigValue> = HashMap::new();
    for p in &args.params {
        if let Some((k, v)) = parse_param(p) {
            overrides.insert(k, v);
        }
    }
    load_run_config(
        &crate::commands::project_root(),
        &args.strategy,
        args.pair.as_deref(),
        args.script.as_deref().map(Path::new),
        overrides,
    )
}

/// 回测参数三层覆盖 (内置默认 < 策略 TOML [backtest] < 调用方覆盖, 见 specs/backtest.md
/// §三): resolve 出全量有效值, futures 校验杠杆 (方案 A + L3), 把覆盖写回 config.params
/// (BacktestContext::new 内 resolve 后 params 池同名键覆盖生效 — 单次回测覆盖全链路)。
/// 单标的与 bs_momentum 组合入口共用 (2026-09-09 抽离; 032 T025 改为吃已组装的覆盖表, CLI/Web 共用)。
fn apply_backtest_overrides(
    ov: BacktestToml,
    config: &mut StrategyConfig,
) -> CoreResult<BacktestParams> {
    let params = BacktestParams::resolve(config, &ov);
    // 杠杆校验 (方案 A + L3): resolve 后立即拦, 避免无效参数白拉 K 线。
    // 上限 = 三层合并结果 (默认 10); 校验后 params 池写回值即引擎消费值。
    if config.market == "futures" {
        BacktestParams::validate_leverage(params.leverage, params.max_leverage)?;
    }
    // 引擎消费路径: BacktestContext::new 内 resolve(内置默认 + config.backtest)后,
    // 被 params 池同名 key 覆盖 —— 把 CLI 层全量结果写回 params 池, 单次回测覆盖全链路生效。
    config.params.insert("fee_maker_bps".into(), ConfigValue::Float(params.fee_maker_bps));
    config.params.insert("fee_taker_bps".into(), ConfigValue::Float(params.fee_taker_bps));
    config.params.insert("slippage_bps".into(), ConfigValue::Float(params.slippage_bps));
    // 038 P1-A: 限价穿透深度同样全量回写 (与其它回测参数一致, 保证 CLI/TOML 两层都能生效)。
    config.params.insert(
        "limit_fill_penetration_bps".into(),
        ConfigValue::Float(params.limit_fill_penetration_bps),
    );
    config.params.insert("initial_cash".into(), ConfigValue::Float(params.initial_cash));
    config.params.insert("leverage".into(), ConfigValue::Float(params.leverage));
    config.params.insert("max_leverage".into(), ConfigValue::Float(params.max_leverage));
    config.params.insert("mmr_pct".into(), ConfigValue::Float(params.mmr_pct));
    config.params.insert("funding_rate_8h".into(), ConfigValue::Float(params.funding_rate_8h));
    // 交易所相关回测项: 三层合并结果 (CLI 覆盖 > TOML 声明) 按名写回 params 池,
    // 引擎 resolve 时 params 池同名 key 优先 —— 单次覆盖全链路生效; 未声明不写 (Lua 兜底)。
    if let Some(v) = params.fee_side {
        config.params.insert("fee_side".into(), ConfigValue::Float(v));
    }
    if let Some(v) = params.min_notional {
        config.params.insert("min_notional".into(), ConfigValue::Float(v));
    }
    Ok(params)
}

/// 一次回测的结构化结果 (036 抽出): 文本报告 / run card / 敏感性扫描共用同一内核。
///
/// 拆出来的动机 = 敏感性扫描要**逐档读指标**, 不该去解析格式化后的文本。
pub(crate) struct BacktestOutcome {
    /// 引擎产出的一次完整报告。
    pub(crate) report: ricow_strategy::BacktestReport,
    /// 生效的标的 / 窗口 / 粒度 / 市场 (报告标题与敏感性表头共用)。
    pub(crate) pair: String,
    pub(crate) days: u32,
    pub(crate) interval: String,
    pub(crate) is_futures: bool,
    pub(crate) initial_cash: Decimal,
    pub(crate) effective_mmr_pct: f64,
    /// 三层合并后的全量回测参数 (敏感性表头如实打印生效成本)。
    pub(crate) params: BacktestParams,
    /// 数据来源 (`binance-rest` / `local-cache`)。
    pub(crate) data_source: String,
    /// 证据卡 (未落盘; 由调用方决定写不写 —— 敏感性扫描不为每档都落一张卡)。
    card: RunCard,
    // ---- 导出 (032+ 可观测性, --export-dir): 逐笔成交 / 权益曲线 / 参数 / 报告全文 ----
    /// 生效配置 (导出 params.json 用; 含三层合并后的全量参数)。
    pub(crate) config: StrategyConfig,
    /// 实际喂给引擎的 K 线序列 (导出窗口元数据用)。
    pub(crate) klines: Vec<ricow_core::Kline>,
    /// 策略标识 (导出文件名前缀)。
    pub(crate) strategy: String,
    /// 导出目录 (None = 不导出; 由 `--export-dir` 传入)。
    pub(crate) export_dir: Option<String>,
    // ---- Web 可视化数据 (P0-2): 与净值曲线同窗对齐, 供回测作业回结构化图表 ----
    /// 每根 bar 的收盘价 (f64; 与 `close_times_ms` 一一对应)。
    pub(crate) closes: Vec<f64>,
    /// 每根 bar 的 close_time 毫秒 (epoch; 价格轴时间戳)。
    pub(crate) close_times_ms: Vec<i64>,
}

/// Web 回测图表的单笔成交标记 (P0-2)。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ChartFill {
    /// 成交时刻 epoch 毫秒。
    pub t: i64,
    pub price: f64,
    pub size: f64,
    /// "buy" / "sell"。
    pub side: String,
}

/// Web 回测图表的单条平仓事件 (039 FR-7): 与指标卡的胜率/已实现盈亏同源。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ChartClosed {
    /// 平仓时刻 epoch 毫秒 (回测 = 该 bar 的收盘时刻)。
    pub t: i64,
    /// 本次平仓的已实现盈亏 (quote 计价, 未扣手续费)。
    pub pnl: f64,
}

/// Web 回测图表数据 (P0-2): 价格轴 = 评测窗口内每根 bar 的收盘价, 权益轴 = 同一批 bar 的
/// 收盘估值 (**不含**曲线初始现金点)。`times`/`price`/`equity`/`benchmark`/`drawdown` 五条序列
/// 等长且逐点同刻 —— 前端可直接按下标配对绘制。时间轴统一 epoch 毫秒; 点数超限时按同一步长
/// 抽稀 (五条同步, 保对齐)。
///
/// 039 增补三条派生序列, 全部**在全分辨率上算完再抽稀**(路径相关的量不能对抽稀结果重算):
/// - `benchmark`: 买入持有对照 (口径 = 023 指标卡 `benchmark_return_pct`, 建仓前为 `None` 空白);
/// - `drawdown`: 逐点回撤 (≤ 0, 0 在峰值; 最小值 = 报告的最大回撤);
/// - `closed`: 平仓事件明细 + 总条数 (明细超 [`CHART_MAX_CLOSED`] 时截断, 由 `closed_total` 报数)。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BacktestChart {
    pub times: Vec<i64>,
    pub price: Vec<f64>,
    pub equity: Vec<f64>,
    /// 买入持有对照金额: 与 `times` 等长, 建仓前为 `None` (前端画成空白段, 不画 0)。
    pub benchmark: Vec<Option<f64>>,
    /// 逐点回撤 (比率, ≤ 0): `(权益 − 历史峰值) / 峰值`。
    pub drawdown: Vec<f64>,
    pub fills: Vec<ChartFill>,
    /// 平仓事件明细 (按时间升序; 只保最近 [`CHART_MAX_CLOSED`] 条)。
    pub closed: Vec<ChartClosed>,
    /// 平仓事件**总**条数: 大于 `closed.len()` 时前端必须明说"仅显示最近 N 条"。
    pub closed_total: u64,
}

/// 曲线抽稀上限 (点): 超过按整步抽稀, 覆盖 3650 天 1m 的极端窗口也不至于拖垮前端。
const CHART_MAX_POINTS: usize = 2000;
/// 成交标记上限: 超长回测的成交清单只保前 N 笔 (表格另见报告文本)。
const CHART_MAX_FILLS: usize = 1000;
/// 平仓明细上限 (039): 与引擎侧 `MAX_CLOSED_TRADES` 同量级 —— 这里再兜一层, 防上游放宽后前端被撑爆。
const CHART_MAX_CLOSED: usize = 1000;

/// 本地 K 线缓存的保留期 (天, 审计 资源-4): 早于该天数的缓存行在回填后清理。
///
/// K 线表只增不删会缓慢膨胀磁盘; 它是**只读缓存**(随时可从交易所重拉), 故可安全过期。
/// 取 400 天: 覆盖一年整的回测窗口还留余量, 又足够把长期积累的陈数据清出去。
/// 过期只删本地副本 —— 需要更早的历史时, 回测会按窗口自动向前翻页重新取数(见上方分页逻辑)。
const KLINE_RETENTION_DAYS: i64 = 400;

/// 单次回测允许拉取的 **K 线根数上限** (审计 低危 #4)。
///
/// 回测把整段 K 线一次性读进 `Vec<Kline>` 并交给引擎逐 bar 回放 —— 内存随根数线性增长,
/// 而根数 = `天数 × 24 / bar 小时数` 原样由调用方给: CLI `--days` 无上界, 一个笔误
/// (`--days 100000 --interval 1m` = 1.44 亿根) 就能在拉数阶段把进程 OOM 掉, 而用户只看到
/// "卡住/被杀"。这里在**拉数据之前**竖起上限, 报错说明按哪个口径超了, 让用户改窗口而不是等 OOM。
///
/// 取值 13,000,000 根: 约对应 1m × 90 天 (≈12.96M) / 1h × 1480 天;`Kline` 约 100 字节/根,
/// 该量级下峰值约 1.3 GB(含预热与副本) —— 已是普通机器能承受、且远超实际策略回测所需的边界。
const MAX_BACKTEST_BARS: u64 = 13_000_000;

/// 审计 低危 #4: 纯函数形式的上限校验(便于单测, 不碰网络)。
///
/// `limit` 是**已换算好的根数**, `days`/`interval` 只用于报错文案。
fn check_bar_budget(limit: u32, days: u32, interval: &str) -> CoreResult<()> {
    if u64::from(limit) > MAX_BACKTEST_BARS {
        return Err(CoreError::InvalidArgument(format!(
            "回测窗口过大: {days} 天 × {interval} 约需 {limit} 根 K 线, 超过上限 {MAX_BACKTEST_BARS} 根 \
             —— 一次性载入会耗尽内存。请缩小 --days / --start..--end 窗口, 或改用更大的 --interval。"
        )));
    }
    Ok(())
}

impl BacktestOutcome {
    /// 抽稀一维序列 (保首尾): `stride` = 1 时原样返回。
    fn downsample(v: &[f64], stride: usize) -> Vec<f64> {
        if stride <= 1 {
            return v.to_vec();
        }
        let mut out: Vec<f64> = v.iter().step_by(stride).copied().collect();
        // 末点强制保留 (与另一条曲线的末点对齐语义一致)。
        if !(v.len() - 1).is_multiple_of(stride) {
            out.push(v[v.len() - 1]);
        }
        out
    }

    /// 组装 Web 可视化数据 (纯转换, 不重跑回测)。
    ///
    /// 对齐口径 (2026-10-05 实测修正): 引擎的 `klines` 是 `[前端预热段] + [评测窗口]` ——
    /// 预热段 (实测 1h×30d = 24 根) 只用于初始化指标, **不产生估值点**; `report.total_bars`
    /// = 评测窗口 bar 数。因此价格/时间必须从**尾部**取 `total_bars` 根, 再与净值曲线逐点对齐;
    /// 若从首部取, 价格会比权益早 24 根 (曲线画出来是错的)。
    pub(crate) fn chart(&self) -> BacktestChart {
        let (times, price, equity) = Self::align_window(
            self.report.total_bars,
            &self.closes,
            &self.close_times_ms,
            &self.report.equity_curve,
        );
        let n = times.len();
        let stride = if n == 0 { 1 } else { n.div_ceil(CHART_MAX_POINTS) };
        // 039: 两条派生序列都在**全分辨率**窗口上算 (抽稀在最后统一做)。
        let benchmark = Self::benchmark_series(
            &times,
            &price,
            self.report.benchmark_entry_time,
            self.report.benchmark_entry_price,
            self.report.entry_equity,
        );
        let drawdown = Self::drawdown_series(&equity);
        let fills = self
            .report
            .fills
            .iter()
            .take(CHART_MAX_FILLS)
            .filter_map(|f| {
                Some(ChartFill {
                    t: f.timestamp.timestamp_millis(),
                    price: f.fill_price.to_f64()?,
                    size: f.fill_size.to_f64()?,
                    side: match f.side {
                        ricow_core::OrderSide::Buy => "buy".into(),
                        ricow_core::OrderSide::Sell => "sell".into(),
                    },
                })
            })
            .collect();
        // 平仓明细: 引擎侧已按"保最近"裁过一次, 这里同规则再兜一层 (截断由 closed_total 报数)。
        let closed_all = &self.report.closed_trades;
        let closed: Vec<ChartClosed> = closed_all
            .iter()
            .rev()
            .take(CHART_MAX_CLOSED)
            .rev()
            .filter_map(|c| {
                Some(ChartClosed { t: c.time.timestamp_millis(), pnl: c.pnl.to_f64()? })
            })
            .collect();
        BacktestChart {
            times: Self::downsample_i64(&times, stride),
            price: Self::downsample(&price, stride),
            equity: Self::downsample(&equity, stride),
            benchmark: Self::downsample_opt(&benchmark, stride),
            drawdown: Self::downsample(&drawdown, stride),
            fills,
            closed,
            closed_total: self.report.closed_trades_total,
        }
    }

    /// 买入持有对照序列 (039 FR-5, 纯函数): 与指标卡 `benchmark_return_pct` **同一口径** ——
    /// 以**首次成交价** `entry_price` 买入、`entry_equity` 为本金, 持有到窗口末。
    ///
    /// - 建仓时刻之前的点 = `None` (前端画空白段; 策略建仓前的空仓期不计入对照, 与 023 注释一致);
    /// - 三个入参任一缺失 (窗口内从未成交) → 整条 `None` (与指标卡 `None` 一致, 不编造);
    /// - 价格非有限或 ≤ 0 → 该点 `None` (不产出 inf/NaN 喂给图表库)。
    fn benchmark_series(
        times_ms: &[i64],
        price: &[f64],
        entry_time: Option<chrono::DateTime<chrono::Utc>>,
        entry_price: Option<Decimal>,
        entry_equity: Option<Decimal>,
    ) -> Vec<Option<f64>> {
        let n = times_ms.len().min(price.len());
        let (Some(entry_time), Some(p0), Some(e0)) = (entry_time, entry_price, entry_equity) else {
            return vec![None; n];
        };
        let (Some(p0), Some(e0)) = (p0.to_f64(), e0.to_f64()) else {
            return vec![None; n];
        };
        if !(p0.is_finite() && p0 > 0.0 && e0.is_finite()) {
            return vec![None; n];
        }
        let entry_ms = entry_time.timestamp_millis();
        (0..n)
            .map(|i| {
                if times_ms[i] < entry_ms {
                    return None;
                }
                let v = e0 * price[i] / p0;
                if v.is_finite() {
                    Some(v)
                } else {
                    None
                }
            })
            .collect()
    }

    /// 逐点回撤序列 (039 FR-6, 纯函数): `(权益 − 历史峰值) / 峰值`, 峰值处为 0, 其余 ≤ 0。
    ///
    /// 与标量 `pnl::max_drawdown` 同口径 (同一"峰值→当前"定义), 故 `min(序列) == −最大回撤`;
    /// 必须喂**全分辨率**净值曲线 —— 对抽稀后的曲线重算会低估 (最深处常落在被抽掉的点上)。
    fn drawdown_series(equity: &[f64]) -> Vec<f64> {
        let mut peak = 0.0f64;
        equity
            .iter()
            .map(|&e| {
                if e > peak {
                    peak = e;
                }
                if peak > 0.0 {
                    (e - peak) / peak
                } else {
                    0.0
                }
            })
            .collect()
    }

    /// 把引擎原始序列对齐成「同刻等长」三序列 (纯函数, 便于单测)。
    ///
    /// 口径: 引擎给出 `[前端预热段] + [评测窗口]` 的 `closes/times`, 而 `equity_curve`
    /// 只覆盖评测窗口且**含首点初始现金** (`= [初始] + 逐 bar 估值`)。于是:
    /// - 窗口 bar 数 `n = min(total_bars, 可画点数, equity.len()-1)`;
    /// - 跳前端预热段 `skip = n_price - n`;
    /// - `equity` 丢初始点, 取 `[1..=n]`, 与价格窗口逐点同刻。
    ///
    /// 返回 `(times, price, equity)`, 三者恒等长 `n` (退化时可为 0)。
    fn align_window(
        total_bars: usize,
        closes: &[f64],
        close_times_ms: &[i64],
        equity_curve: &[Decimal],
    ) -> (Vec<i64>, Vec<f64>, Vec<f64>) {
        let n_price = closes.len().min(close_times_ms.len());
        let n = total_bars.min(n_price).min(equity_curve.len().saturating_sub(1));
        if n == 0 {
            return (Vec::new(), Vec::new(), Vec::new());
        }
        let skip = n_price - n; // 跳过前端预热段
        let times = close_times_ms[skip..skip + n].to_vec();
        let price = closes[skip..skip + n].to_vec();
        let equity = equity_curve[1..=n].iter().map(|v| v.to_f64().unwrap_or(0.0)).collect();
        (times, price, equity)
    }

    /// i64 版抽稀 (与 [`Self::downsample`] 同规则, 保首尾)。
    fn downsample_i64(v: &[i64], stride: usize) -> Vec<i64> {
        if stride <= 1 {
            return v.to_vec();
        }
        let mut out: Vec<i64> = v.iter().step_by(stride).copied().collect();
        if !(v.len() - 1).is_multiple_of(stride) {
            out.push(v[v.len() - 1]);
        }
        out
    }

    /// Option 版抽稀 (039): 与 [`Self::downsample`] 同规则, `None`(空白段)原样透传 ——
    /// 基准线建仓前是空白, 若在这里被压成 0 会凭空造出一段"本金线"。
    fn downsample_opt(v: &[Option<f64>], stride: usize) -> Vec<Option<f64>> {
        if stride <= 1 {
            return v.to_vec();
        }
        let mut out: Vec<Option<f64>> = v.iter().step_by(stride).copied().collect();
        if !(v.len() - 1).is_multiple_of(stride) {
            out.push(v[v.len() - 1]);
        }
        out
    }

    /// 报告标题 (单一口径: 回测正文与敏感性表头都从这里取)。
    pub(crate) fn header(&self, strategy: &str) -> String {
        format!(
            "回测报告: {} {} ({} 天, {} K 线, {})",
            strategy,
            self.pair,
            self.days,
            self.interval,
            if self.is_futures {
                format!(
                    "合约 USDT-M · {} 持仓 · {:.0}x · MMR {:.2}%",
                    self.report.position_mode.as_deref().unwrap_or("one-way"),
                    self.report.leverage.unwrap_or(1.0),
                    self.effective_mmr_pct
                )
            } else {
                "现货".to_string()
            }
        )
    }

    /// 测试参数区块 (032+ 可观测性): 生效配置全量通用 dump (剔除 script 源码, 太长)。
    pub(crate) fn test_params(&self) -> Vec<(String, String)> {
        let mut tp: Vec<(String, String)> = self
            .config
            .params
            .iter()
            .filter(|(k, _)| k.as_str() != "script")
            .map(|(k, v)| (k.clone(), config_value_repr(v)))
            .collect();
        tp.push(("market".into(), self.config.market.clone()));
        tp.push(("position_mode".into(), self.config.position_mode.clone()));
        // 回测窗口参数用 bt_ 前缀: 避免与策略自有参数同名撞键 (如网格策略的 interval 主时钟)。
        tp.push(("bt_days".into(), self.days.to_string()));
        tp.push(("bt_interval".into(), self.interval.clone()));
        tp.push(("bt_close_at_end".into(), self.report.close_at_end_applied.to_string()));
        tp
    }
}

/// 在同步 CPU 段(见审反复核 B11)尽量不占住 axum worker: 多线程运行时用 `tokio::task::block_in_place`
/// 把本 worker 上的其他任务挪到别处, 当前线程运行时(测试)直接内联执行。
///
/// **必须按 flavor 分支**: `block_in_place` 在 `current_thread` 运行时上会 panic,
/// 而 `#[tokio::test]` 默认就是 current_thread —— 不分支持会让单测一跑就炸。
fn block_in_place_if_multithread<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// 回测内核 (032 T025): 窗口计算 → 装载策略(TOML/直跑)→ 三层回测参数 → warmup 声明收集 →
/// 分页拉 K 线(与 CLI 同一数据源, 035 起优先命中本地缓存)→ 引擎撮合 → 结构化结果。
///
/// CLI(`run_backtest`)与 Web 异步作业(`web::backtest_jobs`)共用本函数; 不含任何 stdout。
/// 报告文本、run card 落盘、敏感性扫描都建立在本函数之上 ([`BacktestOutcome`])。
pub(crate) async fn run_backtest_inner(spec: &BacktestRunSpec) -> CoreResult<BacktestOutcome> {
    // 分阶段计时 (性能诊断, stderr): 配置 / 声明 / 拉数 / 引擎回放。
    let t_total = Instant::now();
    let days = spec.days;
    let interval = spec.interval.clone();
    let hours_per_bar = match interval.as_str() {
        "1m" => 1.0 / 60.0,
        "5m" => 5.0 / 60.0,
        "15m" => 0.25,
        "1h" => 1.0,
        "4h" => 4.0,
        "1d" => 24.0,
        other => {
            return Err(CoreError::InvalidArgument(format!(
                "unsupported interval: {other} (1m/5m/15m/1h/4h/1d)"
            )))
        }
    };
    // start/end: 显式窗口 (自然年月分段); end 缺省 = 现在。
    let end_ms: Option<i64> = match spec.end.as_deref() {
        Some(d) => Some(parse_ymd_ms(d)?),
        None => None,
    };
    let (days, end_ms) = match spec.start.as_deref() {
        Some(s) => {
            let s_ms = parse_ymd_ms(s)?;
            let e_ms = end_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
            let d = (((e_ms - s_ms) as f64) / 86_400_000.0).round().max(1.0) as u32;
            (d, Some(e_ms))
        }
        None => (days, end_ms),
    };
    let limit = ((days as f64) * 24.0 / hours_per_bar) as u32;
    // 审计 低危 #4: 在拉数之前挡住"根数爆炸"。`limit` 由调用方的 `days` 直接换算, CLI
    // 未设上界 —— 超大窗口会在 `Vec<Kline>` 累积阶段 OOM。这里提前报错并给出建议, 让用户
    // 改窗口/粒度, 而不是等进程被杀。
    check_bar_budget(limit, days, &interval)?;

    let exchange = crate::commands::bn_exchange()?;
    // 054 P1: 内存代码直跑(AI 生成后未落盘的验证)。编译门禁就在这里 —— 与 Web 保存端点同一个
    // `create_strategy`, 不通过即退出(不拉 K 线、不产生 run card)。
    let mut config = match spec.raw_code.as_deref() {
        Some(code) => {
            let pair =
                spec.pair.as_deref().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
                    CoreError::InvalidArgument("内存代码回测需要显式给出 pair(交易对)".into())
                })?;
            ricow_engine::create_strategy(&spec.strategy, code, pair, spec.params.clone())
                .map_err(CoreError::InvalidArgument)?
        }
        None => load_run_config(
            &spec.root,
            &spec.strategy,
            spec.pair.as_deref(),
            spec.script_path.as_deref(),
            spec.params.clone(),
        )?,
    };
    // 覆盖 market/position_mode (三层最上层; market 同时决定数据源分支, 见下)。
    // CLI 文案保持 "--market/--position-mode" 原样(终端输出逐字不变); Web 层在发起前已先拦非法值。
    if let Some(m) = &spec.market {
        if m != "spot" && m != "futures" {
            return Err(CoreError::InvalidArgument(format!(
                "--market 仅支持 spot|futures, 收到 '{m}'"
            )));
        }
        config.market = m.clone();
    }
    if let Some(p) = &spec.position_mode {
        if p != "one-way" && p != "hedge" {
            return Err(CoreError::InvalidArgument(format!(
                "--position-mode 仅支持 one-way|hedge, 收到 '{p}'"
            )));
        }
        config.position_mode = p.clone();
    }
    // 三层回测参数 (内置默认 < 策略 TOML [backtest] < 调用方覆盖): 解析全量有效值 + 写回 params。
    let params = apply_backtest_overrides(spec.backtest_overrides(), &mut config)?;
    // --interval 是主时钟粒度(通用配置, 与 pair 同类): 写入 params 供策略 need_klines("primary", ...)
    // 声明使用。用户显式 --param interval 优先(不覆盖)。若不写, 策略 primary 声明会 fallback "1h",
    // 与 --interval 拉的 K 线粒度错位 → warmup 换算错 → 高周期指标永不就绪(实测 0 成交)。
    // 清单默认值注入 (032 B) 在 resolve_builtin_script 里先落了 interval 默认 → CLI **显式**给出的
    // --interval 必须再覆盖它 (CLI 运行时配置 > 清单展示默认; 实测 2026-09-26: 不覆盖则
    // `--interval 1m` 被清单 "1h" 压制, 回测按 1h 拉线)。
    if spec.interval_explicit {
        config.params.insert("interval".into(), ConfigValue::String(interval.clone()));
    } else {
        config.params.entry("interval".into()).or_insert(ConfigValue::String(interval.clone()));
    }
    // 030 数据需求声明收集: 构造空 ctx 跑一次 on_init, 策略 need_klines 写入 declarations;
    // 据此推 warmup(预热根数)。引擎不再读 atr_interval/regime_interval 等策略参数名。
    // on_init 幂等约定: 声明阶段只依赖 config, 不依赖 balance/K 线(见 specs/architecture.md)。
    let t_phase = t_total.elapsed();
    let mut declare_strategy = ricow_engine::load_strategy(&config)?;
    let mut declare_ctx = ricow_strategy::BacktestContext::new(
        config.clone(),
        Balance { asset: "USDT".into(), free: Decimal::ZERO, locked: Decimal::ZERO },
    );
    declare_strategy.on_init(&mut declare_ctx);
    let declarations = declare_ctx.declarations();
    let t_declare = t_total.elapsed();
    eprintln!("[timing] 配置+策略编译 = {:.2}s", t_phase.as_secs_f64());
    eprintln!("[timing] 数据需求声明 = {:.3}s", (t_declare - t_phase).as_secs_f64());
    // 主时钟周期 = primary 声明; 未声明(异常)时回退 CLI --interval 粒度。
    let main_tf_ms = declarations
        .iter()
        .find(|d| d.role == "primary")
        .and_then(|d| ricow_strategy::tf_ms_of(&d.tf))
        .unwrap_or((hours_per_bar * 3_600_000.0) as i64);
    let mut warmup_bars: u32 = 0;
    for d in &declarations {
        if d.role != "aux" {
            continue;
        }
        let Some(tf_ms) = ricow_strategy::tf_ms_of(&d.tf) else { continue };
        // 向上取整: aux 最少根数换算成主时钟根数 (与引擎 run_backtest 同口径)。
        let need = ((i64::from(d.min_bars) * tf_ms + main_tf_ms - 1) / main_tf_ms) as u32;
        warmup_bars = warmup_bars.max(need.max(1));
    }
    let fetch_limit = limit + warmup_bars;
    // TOML 策略缺 pair 时用调用方给的 pair 兜底; 两者皆无报错。
    if config.get_str("pair").is_none() {
        let pair = spec.pair.clone().ok_or_else(|| {
            CoreError::InvalidArgument("TOML 策略缺 pair 参数, 需 --pair <pair>".into())
        })?;
        config.params.insert("pair".into(), ConfigValue::String(pair));
    }
    let pair = config.get_str("pair").unwrap().to_string();
    // #010: 默认只接受视野内交易对(默认仅股票类, [market] show_all_pairs 放开)。
    // 越界与拼错都在拉 K 线**之前**拒绝 —— 不给交易所原始 400 报文 (#20 的 pair 分支)。
    crate::commands::pairs::ensure_pair_in_scope(&spec.root, &pair, &config.market).await?;
    // 数据源分支 (三层配置的 market 决定, specs/backtest.md §五): 合约用 fapi 公共数据源,
    // 现货沿用交易所客户端。K 线 JSON 同构, 直接喂同一回测引擎。
    // 数据源市场: 默认跟随策略 market; --klines-market 仅解耦拉数 (策略/引擎语义不变)。
    let kline_market = spec.klines_market.as_deref().unwrap_or(&config.market);
    let fapi = if kline_market == "futures" {
        let f = ricow_binance::FuturesDataClient::new()?;
        // MMR 元数据: 调用方未显式给 mmr_pct 时, 按 symbol 查内置首档表 (exchangeInfo 公共值不可靠,
        // 见 specs/backtest.md §十一 T7); 表外回落 1.0%。
        if spec.mmr_pct.is_none() && config.market == "futures" {
            config
                .params
                .insert("mmr_pct".into(), ConfigValue::Float(ricow_binance::tier1_mmr_pct(&pair)));
        }
        Some(std::sync::Arc::new(f))
    } else {
        None
    };
    // 035: 取数优先命中本地 klines 缓存 —— 仅当窗口**已全部收盘**时启用
    // (`end` 早于 now 至少一根 bar), 保证"实时尾 bar 可能未收盘"不会被缓存固化。
    // 未命中/根数不足 → 直连交易所取数并**回填**缓存 (best-effort, 失败不影响回测)。
    // 缓存键 = 实际拉数的市场 (kline_market), 与 --klines-market 解耦口径一致。
    let market_key = kline_market.to_string();
    let step_ms_i = (hours_per_bar * 3_600_000.0) as i64;
    let now_ms = Utc::now().timestamp_millis();
    let window_end = end_ms.unwrap_or(now_ms);
    let cache_eligible = window_end <= now_ms - step_ms_i;
    let cache_db = crate::commands::open_cache_db(&spec.root).await;
    let mut data_source = "binance-rest";
    let mut klines: Vec<ricow_core::Kline> = Vec::new();
    if cache_eligible {
        if let Some(db) = &cache_db {
            let start_ms = window_end - (fetch_limit as i64) * step_ms_i;
            match db
                .get_klines_range(&market_key, &pair, &interval, start_ms, window_end, fetch_limit)
                .await
            {
                // 缓存覆盖整个窗口 (根数与请求一致) → 直接用, 零网络。
                Ok(cached) if cached.len() as u32 >= fetch_limit => {
                    klines = cached;
                    data_source = "local-cache";
                    tracing::info!(pair = %pair, interval = %interval, bars = klines.len(), "回测命中本地 K 线缓存");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "读 K 线缓存失败, 回退直连交易所"),
            }
        }
    }
    if klines.is_empty() {
        // 050 并发分页取数: 币安 K 线单次上限 1000 根, 年级 1m = 528 页 —— 旧串行翻页实测
        // 527s 回测里占 96.8% (跨境 RTT ~0.95s/页)。改按固定时间片 buffer_unordered 并发拉取,
        // 收齐后排序拼接 (结果与串行逐位一致); 单片失败重试 2 次, 仍失败整次报错 (不静默缺 bar)。
        let window_start = window_end - (fetch_limit as i64) * step_ms_i;
        let windows = ricow_binance::plan_windows(
            window_start,
            window_end,
            step_ms_i,
            ricow_binance::KLINE_PAGE_BARS,
        );
        // 并发度 = 16 (IO 密集, 与 CPU 核数无关)。币安 weight 限速: spot 6000/min、fapi 2400/min,
        // klines 每请求 weight=2。16 并发 × ~1s/页 RTT ≈ 32 req/s = 1920 weight/min,
        // 同时低于两者 (fapi 更严) → 不触发 429 限速, 也留足重试余量。
        let conc = 16usize;
        let pages = windows.len();
        let (got, net_ms) = if let Some(f) = &fapi {
            let f = f.clone();
            let p = pair.clone();
            let iv = interval.clone();
            let t = std::time::Instant::now();
            let got = ricow_binance::fetch_klines_concurrent(&windows, conc, move |_, s, e| {
                let (f, p, iv) = (f.clone(), p.clone(), iv.clone());
                async move { f.get_klines_window(&p, &iv, s, e).await }
            })
            .await?;
            (got, t.elapsed().as_millis())
        } else {
            let ex = exchange.clone();
            let p = pair.clone();
            let iv = interval.clone();
            let t = std::time::Instant::now();
            let got = ricow_binance::fetch_klines_concurrent(&windows, conc, move |_, s, e| {
                let (ex, p, iv) = (ex.clone(), p.clone(), iv.clone());
                async move { ex.get_klines_window(&p, &iv, s, e).await }
            })
            .await?;
            (got, t.elapsed().as_millis())
        };
        klines = ricow_binance::merge_pages(got, fetch_limit as usize);
        eprintln!(
            "[timing] K线拉数 = {:.2}s ({} 片×≤{} 根, 并发 {conc}: 网络+解析+合并 {:.2}s)",
            (t_total.elapsed() - t_declare).as_secs_f64(),
            pages,
            ricow_binance::KLINE_PAGE_BARS,
            net_ms as f64 / 1000.0
        );
        // 回填缓存 (best-effort): 下次同窗口回测即可零网络命中。
        if let Some(db) = &cache_db {
            if let Err(e) = db.insert_klines(&market_key, &pair, &interval, &klines).await {
                tracing::warn!(error = %e, "K 线回填缓存失败 (不影响回测)");
            }
            // 顺手清理过期缓存 (审计 资源-4): 只增不删会让磁盘缓慢膨胀。best-effort, 失败不影响回测。
            let cutoff =
                (Utc::now() - chrono::Duration::days(KLINE_RETENTION_DAYS)).timestamp_millis();
            match db.prune_klines(cutoff).await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(removed = n, "已清理过期 K 线缓存"),
                Err(e) => tracing::warn!(error = %e, "K 线缓存清理失败 (不影响回测)"),
            }
        }
    }
    if klines.is_empty() {
        return Err(CoreError::Exchange(format!("no klines for {pair}")));
    }
    // `--end` 的文档语义是"不含", 但交易所 `endTime` 是**闭区间** —— 会把恰好落在窗口终点的
    // 那根 bar 也取回, 于是"预热带满"与"历史不足(预热被裁剪)"两种路径会差 1 根
    // (2026-09-18 实测: on-4h 8,767 根 vs off-4h 8,766 根) → 按文档语义裁掉终点那一根。
    let klines = match end_ms {
        Some(e) => {
            klines.into_iter().filter(|k| k.open_time.timestamp_millis() < e).collect::<Vec<_>>()
        }
        None => klines,
    };
    if klines.is_empty() {
        return Err(CoreError::Exchange(format!("no klines in window for {pair}")));
    }
    // 038 P1-D: 时间连续性校验。此前不校验 —— 交易所漏 bar / 分页拼接出错 / 本地缓存残缺,
    // 都会把有洞的序列**静默**喂给策略, 指标在错误的时间轴上算出来却产出一份看着正常的报告。
    // 按项目纪律"错误必须暴露": 有缺口**硬报错**(与"预热不足硬报错"同口径)。
    let gaps = ricow_strategy::gaps::find_gaps(&klines, step_ms_i);
    if !gaps.is_empty() {
        return Err(CoreError::InvalidArgument(ricow_strategy::gaps::gap_error_message(
            &pair, &interval, &gaps,
        )));
    }
    // 预热段"取到多少算多少": 交易所历史短于请求的 `warmup_bars` 时(例: 2022-01-01 起算 + 603 天
    // 日线趋势判据预热, 而 SOL 现货自 2020-08 才上线), 若不裁剪, 引擎的 `skip` 会把**请求窗口的
    // 开头**当成预热吃掉 —— 静默缩短报告窗口, 令开/关两组不可比(2026-09-18 实测: on-4h 少 95 天)。
    // 裁剪口径 = 实际取到的、早于窗口起点的 bar 数。
    if warmup_bars > 0 {
        let step_ms = (hours_per_bar * 3_600_000.0) as i64;
        let e_ms = end_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
        let start_ms = e_ms - (limit as i64) * step_ms;
        let available =
            klines.partition_point(|k| k.open_time.timestamp_millis() < start_ms) as u32;
        let actual = warmup_bars.min(available);
        if actual != warmup_bars {
            // 030(2026-09-23): 预热段不足 = 指标初值不可信, 甚至会让判据**永久未就绪**而静默不下单。
            // 按项目纪律"错误必须暴露, 不许静默降级", 这里**硬报错**, 不再 WARN + 裁剪继续跑。
            // (旧行为导致 QQQBUSDT 回测: 日线只有 84 根 < EMA200 需求, 判据永久未就绪 → 0 成交,
            //  却产出一份看起来正常的报告。)
            return Err(CoreError::InvalidArgument(format!(
                "预热段不足, 拒绝回测: 请求 {warmup_bars} 根高周期历史, 交易所只有 {actual} 根 —— \
                 指标初值会失真(用到日线判据时很可能永久未就绪而静默不下单)。\
                 请扩大窗口或减少高周期数据需求(见所用策略的数据声明与周期参数)。"
            )));
        }
    }

    let initial_cash = Decimal::from_f64_retain(params.initial_cash)
        .ok_or_else(|| CoreError::InvalidArgument("initial_cash 非法".into()))?;
    let initial_balance =
        Balance { asset: "USDT".into(), free: initial_cash, locked: Decimal::ZERO };

    let is_futures = config.market == "futures";
    // 生效 MMR (报告显示用): 三层解析 + 可能的交易所首档拉取已写回 params; config move 前取出。
    // (D3: 此前打印恒 2.5, mmr_pct/TOML 覆盖不反映。)
    let effective_mmr_pct = config.get_f64("mmr_pct").unwrap_or(1.0);
    // 035: run card 的策略/参数快照须在 config move 进引擎前采集。
    let card_strategy = RunCardStrategy {
        name: spec.strategy.clone(),
        kind: config.strategy_type.clone(),
        source_sha256: config
            .get_str("script")
            .map(|s| sha256_hex(s.as_bytes()))
            .unwrap_or_else(|| "none".to_string()),
        source_bytes: config.get_str("script").map(str::len).unwrap_or(0),
    };
    let card_params = params_json(&config);
    let card_window_meta = (config.market.clone(), config.position_mode.clone());
    // Web 可视化数据 (P0-2): bar 收盘价与收盘时刻 (与净值曲线同窗对齐)。
    let closes: Vec<f64> = klines.iter().map(|k| k.close.to_f64().unwrap_or(0.0)).collect();
    let close_times_ms: Vec<i64> = klines.iter().map(|k| k.close_time.timestamp_millis()).collect();
    let t_engine0 = t_total.elapsed();
    // 051 复核 B11: 引擎回放是**纯同步 CPU 段**(重采样 / 撮合 / Lua 决策, 段内无 await),
    // 直接放在 async fn 里会占住 axum 的 worker 线程 —— 并发寻优(最多 100 组 × 长窗口)时可能
    // 拖慢同进程的其他端点。生产运行时是 `#[tokio::main]` 多线程, 用 `block_in_place` 把本 worker
    // 上的其他任务挪走; 当前线程运行时(`#[tokio::test]` 默认)上 `block_in_place` **会 panic**,
    // 故按 flavor 分支 —— 非多线程时原样内联(测试语义一字不变)。
    let report = block_in_place_if_multithread(|| {
        Engine::new().backtest(config.clone(), initial_balance, &klines, spec.close_at_end)
    })?;
    eprintln!(
        "[timing] 引擎回放 = {:.2}s ({} 根 bar, 含重采样/撮合/Lua 决策)",
        (t_total.elapsed() - t_engine0).as_secs_f64(),
        klines.len()
    );

    // 035: 可复现 run card —— 策略源码指纹 + 数据窗口 + 参数 + 指标, 供归档/diff/复现。
    // **不在此落盘**: 敏感性扫描会跑多轮, 每轮都落一张卡会污染归档目录; 落盘由调用方决定。
    let card = RunCard {
        schema_version: RUN_CARD_SCHEMA_VERSION,
        generated_at: Utc::now().to_rfc3339(),
        engine_version: env!("CARGO_PKG_VERSION").to_string(),
        strategy: card_strategy,
        params: card_params,
        window: RunCardWindow {
            pair: pair.clone(),
            interval: interval.clone(),
            market: card_window_meta.0,
            position_mode: card_window_meta.1,
            requested_bars: fetch_limit,
            warmup_bars,
            bars: klines.len(),
            first_open_time_ms: klines.first().map(|k| k.open_time.timestamp_millis()),
            last_open_time_ms: klines.last().map(|k| k.open_time.timestamp_millis()),
            end_ms,
            data_source: data_source.to_string(),
        },
        metrics: RunCardMetrics {
            total_trades: report.total_trades,
            rejected_count: report.rejected_count,
            net_pnl: report.net_pnl.to_string(),
            realized_pnl: report.realized_pnl.to_string(),
            total_fees: report.total_fees.to_string(),
            win_rate: report.win_rate,
            max_drawdown: report.max_drawdown.to_string(),
            annual_return: report.annual_return,
            annual_volatility: report.annual_volatility,
            sharpe: report.sharpe,
            sortino: report.sortino,
            calmar: report.calmar,
            profit_factor: report.profit_factor,
            turnover_ratio: report.turnover_ratio,
            equity_change_pct: report.equity_change_pct,
            benchmark_return_pct: report.benchmark_return_pct,
        },
    };
    Ok(BacktestOutcome {
        report,
        pair,
        days,
        interval,
        is_futures,
        initial_cash,
        effective_mmr_pct,
        params,
        data_source: data_source.to_string(),
        card,
        config,
        klines,
        strategy: spec.strategy.clone(),
        export_dir: spec.export_dir.clone(),
        closes,
        close_times_ms,
    })
}

/// 单次回测的完整入口 (Web 可视化用): 跑内核 → 落 run card → 返回**结构化**结果,
/// 文本报告由调用方按需 [`format_backtest_report`] 生成 (P0-2: Web 作业还要图表/指标数据)。
pub(crate) async fn run_backtest_full(spec: BacktestRunSpec) -> CoreResult<BacktestOutcome> {
    let out = run_backtest_inner(&spec).await?;
    // 035: run card 落盘失败只 warn (回测结果本身仍有效, 不因辅助产物回滚一次成功的回测)。
    match write_run_card(&spec.root, &out.card) {
        Ok(p) => tracing::info!(path = %p.display(), "回测 run card 已落盘"),
        Err(e) => tracing::warn!(error = %e, "回测 run card 落盘失败 (不影响回测结果)"),
    }
    Ok(out)
}

/// 单次回测的文本入口 (CLI `ricow backtest` / AI 工具 / Web 作业共用): 跑内核 → 落 run card
/// → 出**唯一口径**文本报告。
pub(crate) async fn run_backtest_core(spec: BacktestRunSpec) -> CoreResult<String> {
    let strategy = spec.strategy.clone();
    let out = run_backtest_full(spec).await?;
    let text = format_backtest_report(
        &out.report,
        &out.header(&strategy),
        out.initial_cash,
        out.is_futures,
        &out.test_params(),
    );
    // 导出 (032+ 可观测性, --export-dir): 参数 / 逐笔成交 / 权益曲线 / 报告全文。
    if let Some(dir) = &out.export_dir {
        export_backtest(
            dir,
            &out.strategy,
            &out.pair,
            &out.config,
            &out.klines,
            &out.report,
            &text,
        )?;
    }
    Ok(text)
}

/// CLI/AI 工具入口包装: 把 [`BacktestArgs`] 组装成 [`BacktestRunSpec`] (数据目录=全局 project_root)
/// 后跑同一内核; 未给敏感性开关时返回的报告文本与 T025 前逐字一致。
pub(crate) async fn run_backtest(args: BacktestArgs) -> CoreResult<String> {
    // 运行门禁(终端 / 对话渠道): 目录审计不通过的 id(未声明的内置副本、清单解析失败的策略…)
    // 一律拒绝 —— 与 Web 端点同一份判定 [`crate::strategies::catalog::run_block`], 免得
    // "网页不让跑但命令行能跑"这种两个口径(2026-10-05)。
    if let Some(why) = crate::strategies::catalog::run_block(&args.strategy) {
        return Err(CoreError::InvalidArgument(why));
    }
    let slippage_ladder = parse_ladder(args.sensitivity.as_deref(), DEFAULT_SLIPPAGE_LADDER)?;
    let fee_ladder = parse_ladder(args.sensitivity_fee.as_deref(), DEFAULT_FEE_LADDER)?;
    let spec = BacktestRunSpec::from_cli_args(crate::commands::project_root(), args);
    // 061: 组合回测分流 — universe 键生效值含 ≥2 个交易对时走组合路径 (统一时间轴多标的)。
    // 配置装载只读磁盘 TOML/注入默认, 轻量; 单标的路径不消费本结果, 行为逐字不变。
    if let Some(pairs) = portfolio_universe(&spec)? {
        if slippage_ladder.is_some() || fee_ladder.is_some() {
            return Err(CoreError::InvalidArgument(
                "组合回测暂不支持敏感性扫描 (--sensitivity/--sensitivity-fee)".into(),
            ));
        }
        return run_portfolio_backtest_cli(&spec, pairs).await;
    }
    if slippage_ladder.is_some() || fee_ladder.is_some() {
        return run_backtest_sensitivity(spec, slippage_ladder, fee_ladder).await;
    }
    run_backtest_core(spec).await
}

/// 061 组合分流判定: 装载生效配置后读 `universe` (引擎通道键, 逗号串)。
/// 少于 2 个交易对 (缺键 / 空串 / 单币) → None = 单标的路径 (行为逐字不变)。
fn portfolio_universe(spec: &BacktestRunSpec) -> CoreResult<Option<Vec<String>>> {
    let config = load_run_config(
        &spec.root,
        &spec.strategy,
        spec.pair.as_deref(),
        spec.script_path.as_deref(),
        spec.params.clone(),
    )?;
    let Some(raw) = config.get_str("universe") else { return Ok(None) };
    let pairs: Vec<String> =
        raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    if pairs.len() < 2 {
        return Ok(None);
    }
    Ok(Some(pairs))
}

/// 061: CLI 组合回测路径 — 多标的 universe 按统一时间轴喂 `run_portfolio_backtest`
/// (与 bs_momentum 组合同一撮合账本)。逐 pair 镜像 [`run_backtest_inner`] 的
/// 窗口/预算/缓存/并发分页拉数/gaps 硬校验/预热硬校验; 报告为自定义组合文本
/// (概览 + 分标的明细 + 策略统计透传); 导出复用 [`export_backtest`]; run card 写一张。
async fn run_portfolio_backtest_cli(
    spec: &BacktestRunSpec,
    pairs: Vec<String>,
) -> CoreResult<String> {
    let t_total = Instant::now();
    let interval = spec.interval.clone();
    let hours_per_bar = match interval.as_str() {
        "1m" => 1.0 / 60.0,
        "5m" => 5.0 / 60.0,
        "15m" => 0.25,
        "1h" => 1.0,
        "4h" => 4.0,
        "1d" => 24.0,
        other => {
            return Err(CoreError::InvalidArgument(format!(
                "unsupported interval: {other} (1m/5m/15m/1h/4h/1d)"
            )))
        }
    };
    let end_ms: Option<i64> = match spec.end.as_deref() {
        Some(d) => Some(parse_ymd_ms(d)?),
        None => None,
    };
    let (days, end_ms) = match spec.start.as_deref() {
        Some(s) => {
            let s_ms = parse_ymd_ms(s)?;
            let e_ms = end_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
            let d = (((e_ms - s_ms) as f64) / 86_400_000.0).round().max(1.0) as u32;
            (d, Some(e_ms))
        }
        None => (spec.days, end_ms),
    };
    let limit = ((days as f64) * 24.0 / hours_per_bar) as u32;
    // 逐 pair 同口径挡"根数爆炸" (每标的各载一份完整序列)。
    check_bar_budget(limit, days, &interval)?;

    let exchange = crate::commands::bn_exchange()?;
    let mut config = load_run_config(
        &spec.root,
        &spec.strategy,
        spec.pair.as_deref(),
        spec.script_path.as_deref(),
        spec.params.clone(),
    )?;
    if let Some(m) = &spec.market {
        if m != "spot" && m != "futures" {
            return Err(CoreError::InvalidArgument(format!(
                "--market 仅支持 spot|futures, 收到 '{m}'"
            )));
        }
        config.market = m.clone();
    }
    if let Some(p) = &spec.position_mode {
        if p != "one-way" && p != "hedge" {
            return Err(CoreError::InvalidArgument(format!(
                "--position-mode 仅支持 one-way|hedge, 收到 '{p}'"
            )));
        }
        config.position_mode = p.clone();
    }
    let params = apply_backtest_overrides(spec.backtest_overrides(), &mut config)?;
    if spec.interval_explicit {
        config.params.insert("interval".into(), ConfigValue::String(interval.clone()));
    } else {
        config.params.entry("interval".into()).or_insert(ConfigValue::String(interval.clone()));
    }
    // pair 兜底 = universe 首项 (引擎通道键, 展示/取数兼容; 组合语义由 Lua 按 universe 驱动)。
    if config.get_str("pair").is_none() {
        config.params.insert("pair".into(), ConfigValue::String(pairs[0].clone()));
    }

    // 声明收集 (warmup): 与单标的路径同口径 — on_init 幂等, 只依赖 config。
    let mut declare_strategy = ricow_engine::load_strategy(&config)?;
    let mut declare_ctx = ricow_strategy::BacktestContext::new(
        config.clone(),
        Balance { asset: "USDT".into(), free: Decimal::ZERO, locked: Decimal::ZERO },
    );
    declare_strategy.on_init(&mut declare_ctx);
    let declarations = declare_ctx.declarations();
    let main_tf_ms = declarations
        .iter()
        .find(|d| d.role == "primary")
        .and_then(|d| ricow_strategy::tf_ms_of(&d.tf))
        .unwrap_or((hours_per_bar * 3_600_000.0) as i64);
    let mut warmup_bars: u32 = 0;
    for d in &declarations {
        if d.role != "aux" {
            continue;
        }
        let Some(tf_ms) = ricow_strategy::tf_ms_of(&d.tf) else { continue };
        let need = ((i64::from(d.min_bars) * tf_ms + main_tf_ms - 1) / main_tf_ms) as u32;
        warmup_bars = warmup_bars.max(need.max(1));
    }
    let fetch_limit = limit + warmup_bars;

    let kline_market = spec.klines_market.as_deref().unwrap_or(&config.market);
    let market_key = kline_market.to_string();
    let fapi = if kline_market == "futures" {
        let f = ricow_binance::FuturesDataClient::new()?;
        if spec.mmr_pct.is_none() && config.market == "futures" {
            config.params.insert(
                "mmr_pct".into(),
                ConfigValue::Float(ricow_binance::tier1_mmr_pct(&pairs[0])),
            );
        }
        Some(std::sync::Arc::new(f))
    } else {
        None
    };
    let step_ms_i = (hours_per_bar * 3_600_000.0) as i64;
    let now_ms = Utc::now().timestamp_millis();
    let window_end = end_ms.unwrap_or(now_ms);
    let cache_eligible = window_end <= now_ms - step_ms_i;
    let cache_db = crate::commands::open_cache_db(&spec.root).await;

    // 逐 pair 取数 (镜像单标的管线: 缓存 → 并发分页 → 裁剪 → gaps → 预热校验)。
    let mut kmap: HashMap<String, Vec<ricow_core::Kline>> = HashMap::new();
    let mut all_cached = true;
    for pair in &pairs {
        crate::commands::pairs::ensure_pair_in_scope(&spec.root, pair, &config.market).await?;
        let mut klines: Vec<ricow_core::Kline> = Vec::new();
        if cache_eligible {
            if let Some(db) = &cache_db {
                let start_ms = window_end - (fetch_limit as i64) * step_ms_i;
                match db
                    .get_klines_range(
                        &market_key,
                        pair,
                        &interval,
                        start_ms,
                        window_end,
                        fetch_limit,
                    )
                    .await
                {
                    Ok(cached) if cached.len() as u32 >= fetch_limit => {
                        klines = cached;
                        tracing::info!(pair = %pair, interval = %interval, bars = klines.len(), "组合回测命中本地 K 线缓存");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "读 K 线缓存失败, 回退直连交易所"),
                }
            }
        }
        if klines.is_empty() {
            all_cached = false;
            let window_start = window_end - (fetch_limit as i64) * step_ms_i;
            let windows = ricow_binance::plan_windows(
                window_start,
                window_end,
                step_ms_i,
                ricow_binance::KLINE_PAGE_BARS,
            );
            let conc = 16usize;
            let pages = windows.len();
            let t_fetch = std::time::Instant::now();
            let got = if let Some(f) = &fapi {
                let f = f.clone();
                let p = pair.clone();
                let iv = interval.clone();
                ricow_binance::fetch_klines_concurrent(&windows, conc, move |_, s, e| {
                    let (f, p, iv) = (f.clone(), p.clone(), iv.clone());
                    async move { f.get_klines_window(&p, &iv, s, e).await }
                })
                .await?
            } else {
                let ex = exchange.clone();
                let p = pair.clone();
                let iv = interval.clone();
                ricow_binance::fetch_klines_concurrent(&windows, conc, move |_, s, e| {
                    let (ex, p, iv) = (ex.clone(), p.clone(), iv.clone());
                    async move { ex.get_klines_window(&p, &iv, s, e).await }
                })
                .await?
            };
            klines = ricow_binance::merge_pages(got, fetch_limit as usize);
            eprintln!(
                "[timing] {pair} K线拉数 = {:.2}s ({} 片×≤{} 根, 并发 {conc})",
                t_fetch.elapsed().as_secs_f64(),
                pages,
                ricow_binance::KLINE_PAGE_BARS
            );
            if let Some(db) = &cache_db {
                if let Err(e) = db.insert_klines(&market_key, pair, &interval, &klines).await {
                    tracing::warn!(error = %e, "K 线回填缓存失败 (不影响回测)");
                }
            }
        }
        if klines.is_empty() {
            return Err(CoreError::Exchange(format!("no klines for {pair}")));
        }
        // `--end` 不含语义: 裁掉终点 bar (与单标的路径同口径)。
        let klines = match end_ms {
            Some(e) => klines
                .into_iter()
                .filter(|k| k.open_time.timestamp_millis() < e)
                .collect::<Vec<_>>(),
            None => klines,
        };
        if klines.is_empty() {
            return Err(CoreError::Exchange(format!("no klines in window for {pair}")));
        }
        let gaps = ricow_strategy::gaps::find_gaps(&klines, step_ms_i);
        if !gaps.is_empty() {
            return Err(CoreError::InvalidArgument(ricow_strategy::gaps::gap_error_message(
                pair, &interval, &gaps,
            )));
        }
        if warmup_bars > 0 {
            let e_ms = end_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
            let start_ms = e_ms - (limit as i64) * step_ms_i;
            let available =
                klines.partition_point(|k| k.open_time.timestamp_millis() < start_ms) as u32;
            let actual = warmup_bars.min(available);
            if actual != warmup_bars {
                return Err(CoreError::InvalidArgument(format!(
                    "预热段不足, 拒绝回测: 标的 {pair} 请求 {warmup_bars} 根高周期历史, \
                     交易所只有 {actual} 根 —— 指标初值会失真。请扩大窗口或减少高周期数据需求。"
                )));
            }
        }
        kmap.insert(pair.clone(), klines);
    }
    let data_source = if all_cached { "local-cache" } else { "binance-rest" };

    let initial_cash = Decimal::from_f64_retain(params.initial_cash)
        .ok_or_else(|| CoreError::InvalidArgument("initial_cash 非法".into()))?;
    let initial_balance =
        Balance { asset: "USDT".into(), free: initial_cash, locked: Decimal::ZERO };
    let universe_repr = pairs.join(",");
    let ticks = ricow_engine::build_interval_ticks(&kmap, step_ms_i);

    // run card 快照须在 config move 进引擎前采集 (与单标的路径同口径)。
    let card_strategy = RunCardStrategy {
        name: spec.strategy.clone(),
        kind: config.strategy_type.clone(),
        source_sha256: config
            .get_str("script")
            .map(|s| sha256_hex(s.as_bytes()))
            .unwrap_or_else(|| "none".to_string()),
        source_bytes: config.get_str("script").map(str::len).unwrap_or(0),
    };
    let card_params = params_json(&config);
    let card_window_meta = (config.market.clone(), config.position_mode.clone());
    let total_bars: usize = kmap.values().map(|v| v.len()).sum();

    let mut strategy = ricow_engine::load_strategy(&config)?;
    let t_engine0 = t_total.elapsed();
    let report = block_in_place_if_multithread(|| {
        ricow_engine::run_portfolio_backtest(
            config.clone(),
            initial_balance,
            &ticks,
            &mut *strategy,
            HashMap::new(),
        )
    });
    eprintln!(
        "[timing] 组合引擎回放 = {:.2}s ({} 个 tick × {} 标的, 共 {} 根 bar)",
        (t_total.elapsed() - t_engine0).as_secs_f64(),
        ticks.len(),
        pairs.len(),
        total_bars
    );

    let meta = PortfolioReportMeta {
        strategy: &spec.strategy,
        universe: &universe_repr,
        days,
        interval: &interval,
        data_source,
        initial_cash,
        market: &config.market,
    };
    let text = format_portfolio_report(&meta, &report, &kmap);
    // 导出: 复用单标的四件套 (fills.csv 已含 pair 列); stem 用 universe 串安全化形态。
    if let Some(dir) = &spec.export_dir {
        let mut merged: Vec<ricow_core::Kline> = kmap.values().flatten().cloned().collect();
        merged.sort_by_key(|k| k.open_time);
        export_backtest(
            dir,
            &spec.strategy,
            &sanitize_ident(&universe_repr),
            &config,
            &merged,
            &report,
            &text,
        )?;
    }
    // run card 写一张 (window.pair = universe 串); 失败只 warn, 不回滚成功的回测。
    let card = RunCard {
        schema_version: RUN_CARD_SCHEMA_VERSION,
        generated_at: Utc::now().to_rfc3339(),
        engine_version: env!("CARGO_PKG_VERSION").to_string(),
        strategy: card_strategy,
        params: card_params,
        window: RunCardWindow {
            pair: universe_repr.clone(),
            interval: interval.clone(),
            market: card_window_meta.0,
            position_mode: card_window_meta.1,
            requested_bars: fetch_limit,
            warmup_bars,
            bars: total_bars,
            first_open_time_ms: kmap
                .values()
                .flat_map(|v| v.iter().map(|k| k.open_time.timestamp_millis()))
                .min(),
            last_open_time_ms: kmap
                .values()
                .flat_map(|v| v.iter().map(|k| k.open_time.timestamp_millis()))
                .max(),
            end_ms,
            data_source: data_source.to_string(),
        },
        metrics: RunCardMetrics {
            total_trades: report.total_trades,
            rejected_count: report.rejected_count,
            net_pnl: report.net_pnl.to_string(),
            realized_pnl: report.realized_pnl.to_string(),
            total_fees: report.total_fees.to_string(),
            win_rate: report.win_rate,
            max_drawdown: report.max_drawdown.to_string(),
            annual_return: report.annual_return,
            annual_volatility: report.annual_volatility,
            sharpe: report.sharpe,
            sortino: report.sortino,
            calmar: report.calmar,
            profit_factor: report.profit_factor,
            turnover_ratio: report.turnover_ratio,
            equity_change_pct: report.equity_change_pct,
            benchmark_return_pct: report.benchmark_return_pct,
        },
    };
    if let Err(e) = write_run_card(&spec.root, &card) {
        tracing::warn!(error = %e, "组合回测 run card 落盘失败 (不影响回测结果)");
    }
    Ok(text)
}

/// 061: 组合报告头部元数据 (窗口/周期/数据源/投入资金)。
#[derive(Clone, Copy)]
struct PortfolioReportMeta<'a> {
    strategy: &'a str,
    universe: &'a str,
    days: u32,
    interval: &'a str,
    data_source: &'a str,
    initial_cash: Decimal,
    market: &'a str,
}

/// 061: 组合回测文本报告 — 概览 (资金/权益/盈亏分解/成本/风险) + 分标的明细
/// (成交/成交额/手续费/期末持仓, 由 fills 按 pair 聚合 + 末 tick 持仓快照) + 策略统计透传。
fn format_portfolio_report(
    meta: &PortfolioReportMeta<'_>,
    report: &ricow_strategy::BacktestReport,
    kmap: &HashMap<String, Vec<ricow_core::Kline>>,
) -> String {
    let PortfolioReportMeta {
        strategy,
        universe,
        days,
        interval,
        data_source,
        initial_cash,
        market,
    } = *meta;
    let opt2 = |v: Option<f64>| v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "n/a".to_string());
    let mut out = String::new();
    out.push_str(&format!("组合回测报告: {strategy} [{universe}]\n"));
    let market_label = if market == "futures" { "合约组合" } else { "现货组合" };
    out.push_str(&format!(
        "  窗口: {days} 天, {interval} K 线, {market_label}, 数据源 {data_source}\n"
    ));
    // ---- 概览 (规范 v1 口径: 绝对值优先, 盈亏两口径分解) ----
    out.push_str("  --- 组合概览 ---\n");
    out.push_str(&format!("  投入资金: {initial_cash} USDT\n"));
    out.push_str(&format!(
        "  期末总权益: {} USDT ({:+.2}%)\n",
        report.final_equity.round_dp(2),
        report.equity_change_pct
    ));
    out.push_str(&format!(
        "  净盈亏 (已实现, 扣费): {} USDT = 已实现 {} − 手续费 {}\n",
        report.net_pnl.round_dp(2),
        report.realized_pnl.round_dp(2),
        report.total_fees.round_dp(2)
    ));
    let unrealized = report.final_equity - initial_cash - report.net_pnl;
    out.push_str(&format!(
        "  期末持仓未实现盈亏: {} USDT (总权益变化 = 净盈亏 + 未实现)\n",
        unrealized.round_dp(2)
    ));
    out.push_str(&format!("  期末现金: {} USDT\n", report.final_cash.round_dp(2)));
    out.push_str(&format!(
        "  成交笔数: {} (拒单 {}), 盈利/亏损笔数: {} / {}\n",
        report.total_trades, report.rejected_count, report.winning_trades, report.losing_trades
    ));
    out.push_str(&format!("  胜率: {:.2}%\n", report.win_rate * 100.0));
    match (report.best_trade, report.worst_trade) {
        (Some(b), Some(w)) => {
            out.push_str(&format!("  最佳/最差单笔: {} / {} USDT\n", b.round_dp(2), w.round_dp(2)))
        }
        _ => out.push_str("  最佳/最差单笔: n/a\n"),
    }
    out.push_str(&format!(
        "  总成交额: {} USDT (单边累计), 手续费 {} USDT (占比 {:.4}%)\n",
        report.total_turnover.round_dp(2),
        report.total_fees.round_dp(2),
        report.fee_ratio * Decimal::from(100)
    ));
    out.push_str(&format!(
        "  最大回撤: {:.2}%, 夏普 {}, 索提诺 {}, Calmar {}\n",
        report.max_drawdown * Decimal::from(100),
        opt2(report.sharpe),
        opt2(report.sortino),
        opt2(report.calmar)
    ));
    // ---- 分标的明细: fills 按 pair 聚合买/卖笔数、成交额、手续费; 期末持仓取末 tick 快照 ----
    out.push_str("  --- 分标的明细 ---\n");
    struct PerPair {
        buys: u64,
        sells: u64,
        turnover: Decimal,
        fees: Decimal,
    }
    let mut agg: HashMap<String, PerPair> = HashMap::new();
    for f in &report.fills {
        let e = agg.entry(f.pair.clone()).or_insert(PerPair {
            buys: 0,
            sells: 0,
            turnover: Decimal::ZERO,
            fees: Decimal::ZERO,
        });
        match f.side {
            ricow_core::OrderSide::Buy => e.buys += 1,
            ricow_core::OrderSide::Sell => e.sells += 1,
        }
        e.turnover += f.fill_price * f.fill_size;
        e.fees += f.fee;
    }
    let final_holdings: HashMap<String, Decimal> = report
        .holdings_snapshots
        .last()
        .map(|snap| snap.iter().cloned().collect())
        .unwrap_or_default();
    let cols: [usize; 6] = [14, 6, 6, 14, 12, 14];
    let mut line = String::from("  ");
    for (i, h) in ["标的", "买", "卖", "成交额", "手续费", "期末持仓"].iter().enumerate()
    {
        line.push_str(&pad_display(h, cols[i]));
    }
    out.push_str(&format!("{}\n", line.trim_end()));
    // 行序 = universe 声明序 (确定性输出)。
    for pair in universe.split(',') {
        let Some(a) = agg.get(pair) else {
            // 无成交的标的: 也如实列一行 (期末持仓可能有值 —— 例如仅赎回未交易)。
            let pos = final_holdings.get(pair).copied().unwrap_or(Decimal::ZERO);
            out.push_str(&format!(
                "  {}{}{}{}{}{}\n",
                pad_display(pair, cols[0]),
                pad_display("0", cols[1]),
                pad_display("0", cols[2]),
                pad_display("0", cols[3]),
                pad_display("0", cols[4]),
                pad_display(&pos.round_dp(6).to_string(), cols[5])
            ));
            continue;
        };
        let pos = final_holdings.get(pair).copied().unwrap_or(Decimal::ZERO);
        out.push_str(&format!(
            "  {}{}{}{}{}{}\n",
            pad_display(pair, cols[0]),
            pad_display(&a.buys.to_string(), cols[1]),
            pad_display(&a.sells.to_string(), cols[2]),
            pad_display(&a.turnover.round_dp(2).to_string(), cols[3]),
            pad_display(&a.fees.round_dp(4).to_string(), cols[4]),
            pad_display(&pos.round_dp(6).to_string(), cols[5])
        ));
    }
    // 期末持仓市值 (按各标的末根收盘价估值; 权益口径 = 现金 + Σ市值 + 理财面值)。
    // 行序 = universe 声明序 (确定性输出)。
    let mut mv_total = Decimal::ZERO;
    let mut mv_parts: Vec<String> = Vec::new();
    for pair in universe.split(',') {
        let Some(size) = final_holdings.get(pair) else { continue };
        if *size <= Decimal::ZERO {
            continue;
        }
        let px = kmap.get(pair).and_then(|v| v.last()).map(|k| k.close).unwrap_or(Decimal::ZERO);
        let mv = *size * px;
        mv_total += mv;
        mv_parts.push(format!("{pair} {}×{}={}", size.round_dp(6), px, mv.round_dp(2)));
    }
    if mv_parts.is_empty() {
        out.push_str("  期末持仓市值: 0 (无持仓)\n");
    } else {
        out.push_str(&format!(
            "  期末持仓市值: {} USDT ({})\n",
            mv_total.round_dp(2),
            mv_parts.join(", ")
        ));
    }
    // ---- 策略统计 (state_snapshot 透传, 引擎不解释键名; 与单标的报告同风格) ----
    if !report.strategy_stats.is_empty() {
        out.push_str("  --- 策略统计 ---\n");
        let mut stats = report.strategy_stats.clone();
        stats.sort();
        for (k, v) in &stats {
            out.push_str(&format!("  {k} = {v}\n"));
        }
    }
    out
}

/// `ConfigValue` → 展示字符串 (报告"测试参数"区块用)。
fn config_value_repr(v: &ConfigValue) -> String {
    match v {
        ConfigValue::String(s) => s.clone(),
        ConfigValue::Float(f) => f.to_string(),
        ConfigValue::Integer(i) => i.to_string(),
        ConfigValue::Boolean(b) => b.to_string(),
    }
}

/// 把回测输入参数与输出明细导出到目录 (032+ 可观测性):
/// - `params.json` —— 生效配置全量 (market/position_mode/params) + 窗口与 K 线根数;
/// - `fills.csv` —— 逐笔成交 (时间戳 = bar 时间, 见 032+ 修复);
/// - `equity.csv` —— 逐 bar 收盘权益曲线;
/// - `report.txt` —— 报告全文。
fn export_backtest(
    dir: &str,
    strategy: &str,
    pair: &str,
    config: &StrategyConfig,
    klines: &[ricow_core::Kline],
    report: &ricow_strategy::BacktestReport,
    text: &str,
) -> CoreResult<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| CoreError::InvalidArgument(format!("导出目录创建失败 {dir}: {e}")))?;
    let stem = format!("{strategy}_{pair}");

    // params.json
    let mut params_map = serde_json::Map::new();
    for (k, v) in &config.params {
        let jv = match v {
            ConfigValue::String(s) => serde_json::Value::String(s.clone()),
            ConfigValue::Float(f) => serde_json::json!(f),
            ConfigValue::Integer(i) => serde_json::json!(i),
            ConfigValue::Boolean(b) => serde_json::Value::Bool(*b),
        };
        params_map.insert(k.clone(), jv);
    }
    let root = serde_json::json!({
        "strategy": strategy,
        "pair": pair,
        "market": config.market,
        "position_mode": config.position_mode,
        "kline_bars": klines.len(),
        "kline_first_open_time": klines.first().map(|k| k.open_time.to_rfc3339()),
        "kline_last_close_time": klines.last().map(|k| k.close_time.to_rfc3339()),
        "close_at_end_applied": report.close_at_end_applied,
        "params": serde_json::Value::Object(params_map),
    });
    std::fs::write(
        std::path::Path::new(dir).join(format!("{stem}_params.json")),
        serde_json::to_string_pretty(&root).unwrap_or_default(),
    )
    .map_err(|e| CoreError::InvalidArgument(format!("导出 params.json 失败: {e}")))?;

    // fills.csv
    let mut csv = String::from(
        "index,timestamp,pair,side,position_side,fill_price,fill_size,fee,client_order_id,exchange_order_id\n",
    );
    for (i, f) in report.fills.iter().enumerate() {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{}\n",
            i,
            f.timestamp.to_rfc3339(),
            f.pair,
            match f.side {
                ricow_core::OrderSide::Buy => "buy",
                ricow_core::OrderSide::Sell => "sell",
            },
            f.position_side.clone().unwrap_or_default(),
            f.fill_price,
            f.fill_size,
            f.fee,
            f.client_order_id,
            f.exchange_order_id
        ));
    }
    std::fs::write(std::path::Path::new(dir).join(format!("{stem}_fills.csv")), csv)
        .map_err(|e| CoreError::InvalidArgument(format!("导出 fills.csv 失败: {e}")))?;

    // equity.csv
    let mut eq = String::from("bar_index,equity\n");
    for (i, e) in report.equity_curve.iter().enumerate() {
        eq.push_str(&format!("{i},{e}\n"));
    }
    std::fs::write(std::path::Path::new(dir).join(format!("{stem}_equity.csv")), eq)
        .map_err(|e| CoreError::InvalidArgument(format!("导出 equity.csv 失败: {e}")))?;

    // report.txt
    std::fs::write(std::path::Path::new(dir).join(format!("{stem}_report.txt")), text)
        .map_err(|e| CoreError::InvalidArgument(format!("导出 report.txt 失败: {e}")))?;

    tracing::info!(target: "backtest", "回测导出完成: {dir}/{stem}_* (params.json / fills.csv / equity.csv / report.txt)");
    Ok(())
}

/// CLI 入口: 跑回测并打印报告(与 AI 工具 `run_backtest` 共用同一主体与同一份格式化)。
pub async fn run(args: BacktestArgs) -> CoreResult<()> {
    let text = run_backtest(args).await?;
    print!("{text}");
    Ok(())
}

// ---- 滑点/费用敏感性 (036; 分析文档第四节「回测乐观多少」) ----
//
// 不引入复杂撮合模型 (YAGNI), 只做一件可直接回答问题的扫描: **同一策略、同一数据窗口**,
// 沿一个成本轴跑多档, 看"成本后是否盈利"这个结论在哪一档翻转。
//
// 为什么值得: 回测里 `slippage_bps` 默认 0 (理想成交), 手续费也只是交易所挂牌价 ——
// 实盘的冲击成本/滑点通常高于假设。跑一遍阶梯就能知道"结论对成本有多敏感"。

/// 滑点阶梯的默认档位 (bps): 0 = 理想(完全无滑点) / 5 / 10。
const DEFAULT_SLIPPAGE_LADDER: &[f64] = &[0.0, 5.0, 10.0];

/// 费用阶梯的默认档位 (bps, 每档 maker=taker 同设): 5 (BN 合约 taker) / 10 (BN 现货基准) / 20 (双倍)。
const DEFAULT_FEE_LADDER: &[f64] = &[5.0, 10.0, 20.0];

/// 解析敏感性阶梯: `None` = 不扫该轴; `Some("")` = 用默认档位; `Some("0,5,10")` = 显式档位。
///
/// 至少 2 档 —— 单档不构成"敏感性"(扫一档等于什么都没说), 宁可当场报错也不给一份假扫描。
fn parse_ladder(raw: Option<&str>, default_ladder: &[f64]) -> CoreResult<Option<Vec<f64>>> {
    let Some(raw) = raw else { return Ok(None) };
    let trimmed = raw.trim();
    let mut levels: Vec<f64> = Vec::new();
    if trimmed.is_empty() {
        levels.extend_from_slice(default_ladder);
    } else {
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let value: f64 = part.parse().map_err(|_| {
                CoreError::InvalidArgument(format!("敏感性档位不是数字: '{part}' (bps, 逗号分隔)"))
            })?;
            if !value.is_finite() || value < 0.0 {
                return Err(CoreError::InvalidArgument(format!(
                    "敏感性档位须为有限非负数 (bps): '{part}'"
                )));
            }
            levels.push(value);
        }
    }
    if levels.len() < 2 {
        return Err(CoreError::InvalidArgument(
            "敏感性阶梯至少需要 2 档 (单档不成敏感性); 例: --sensitivity 0,5,10".into(),
        ));
    }
    Ok(Some(levels))
}

/// 敏感性表的一行 = 一次完整回测的标量。
struct SensitivityRow {
    /// 档位展示文本: 基准行为 `基准`, 其余为 bps 值。
    label: String,
    total_trades: u64,
    net_pnl: Decimal,
    equity_change_pct: f64,
    max_drawdown: Decimal,
    sharpe: Option<f64>,
    win_rate: f64,
    total_fees: Decimal,
}

impl SensitivityRow {
    fn from_outcome(label: String, out: &BacktestOutcome) -> Self {
        Self {
            label,
            total_trades: out.report.total_trades,
            net_pnl: out.report.net_pnl,
            equity_change_pct: out.report.equity_change_pct,
            max_drawdown: out.report.max_drawdown,
            sharpe: out.report.sharpe,
            win_rate: out.report.win_rate,
            total_fees: out.report.total_fees,
        }
    }

    /// 这一档的结论 = **成本后是否盈利** (净盈亏符号)。这是回测要回答的唯一问题, 不另造阈值。
    fn verdict(&self) -> &'static str {
        match self.net_pnl.cmp(&Decimal::ZERO) {
            std::cmp::Ordering::Greater => "盈利",
            std::cmp::Ordering::Less => "亏损",
            std::cmp::Ordering::Equal => "持平",
        }
    }

    fn sign(&self) -> i8 {
        match self.net_pnl.cmp(&Decimal::ZERO) {
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
        }
    }
}

/// 一个成本轴的扫描结果。
struct SensitivityAxis {
    /// 轴名(`滑点` / `费用`)。
    name: &'static str,
    /// 轴补充说明(费用轴: `maker=taker 同设`)。
    note: &'static str,
    rows: Vec<SensitivityRow>,
}

/// `bps` 显示: 整数不带小数点, 小数保留两位 (0 → "0", 2.5 → "2.50")。
fn fmt_bps(v: f64) -> String {
    if (v.fract()).abs() < 1e-9 {
        format!("{}", v as i64)
    } else {
        format!("{v:.2}")
    }
}

/// 表格列宽 (显示宽度): 档位 / 成交 / 净盈亏 / 权益变化 / 最大回撤 / 夏普 / 胜率 / 手续费 / 结论。
const SENS_COLS: [usize; 9] = [8, 8, 14, 14, 12, 8, 10, 12, 8];
const SENS_HEADERS: [&str; 9] =
    ["档位", "成交", "净盈亏", "权益变化%", "最大回撤%", "夏普", "胜率%", "手续费", "结论"];

/// 一行表格。
fn sens_line(cells: [String; 9]) -> String {
    let mut out = String::from("  ");
    for (i, cell) in cells.iter().enumerate() {
        out.push_str(&pad_display(cell, SENS_COLS[i]));
    }
    out.trim_end().to_string()
}

impl SensitivityRow {
    fn to_cells(&self) -> [String; 9] {
        [
            self.label.clone(),
            self.total_trades.to_string(),
            self.net_pnl.to_string(),
            format!("{:+.2}%", self.equity_change_pct),
            format!("{:.2}%", self.max_drawdown * Decimal::from(100)),
            self.sharpe.map(|v| format!("{v:.2}")).unwrap_or_else(|| "n/a".into()),
            format!("{:.2}%", self.win_rate * 100.0),
            self.total_fees.to_string(),
            self.verdict().to_string(),
        ]
    }
}

/// 一个轴的结论段: 阶梯内净盈亏符号是否一致; 不一致就点名翻转处。
fn axis_summary(axis: &SensitivityAxis) -> String {
    if axis.rows.iter().all(|r| r.sign() > 0) {
        return "结论: 阶梯内净盈亏始终为正 —— 该成本区间内结论稳健。".into();
    }
    if axis.rows.iter().all(|r| r.sign() < 0) {
        return "结论: 阶梯内净盈亏始终为负 —— 结论稳健(该窗口本就不赚), 与成本档无关。".into();
    }
    let flips: Vec<String> = axis
        .rows
        .windows(2)
        .filter(|w| w[0].sign() != w[1].sign())
        .map(|w| format!("{} → {} bps", w[0].label, w[1].label))
        .collect();
    format!(
        "结论: 净盈亏符号在 {} 处翻转 —— 结论对成本假设敏感, 回测口径须按实际成本复核后再定。",
        flips.join(" / ")
    )
}

/// 敏感性表头信息 (由基准那次回测取出, 与表格本身解耦以便单测)。
struct SensitivityBase {
    /// 基准报告标题 (与单次回测报告同款)。
    header: String,
    /// 生效成本一行 (三层合并结果)。
    cost_line: String,
    /// 数据来源 (`binance-rest` / `local-cache`)。
    data_source: String,
}

/// 敏感性报告文本 (纯函数, 便于单测)。
fn format_sensitivity_report(base: &SensitivityBase, axes: &[SensitivityAxis]) -> String {
    let mut out = String::new();
    out.push_str("=== 回测敏感性 (滑点/费用) ===\n");
    out.push_str(&base.header);
    out.push('\n');
    out.push_str(&format!(
        "  基准成本 (三层合并: 内置默认 < 策略 [backtest] < 本次覆盖): {}\n",
        base.cost_line
    ));
    out.push_str(&format!("  数据来源: {}\n", base.data_source));
    for axis in axes {
        out.push('\n');
        out.push_str(&format!(
            "--- {}敏感性 (bps{}) ---\n",
            axis.name,
            if axis.note.is_empty() { String::new() } else { format!(", {}", axis.note) }
        ));
        out.push_str(&sens_line(SENS_HEADERS.map(str::to_string)));
        out.push('\n');
        for row in &axis.rows {
            out.push_str(&sens_line(row.to_cells()));
            out.push('\n');
        }
        out.push_str(&format!("  {}\n", axis_summary(axis)));
    }
    out.push('\n');
    out.push_str(
        "说明: 每档都是一次完整回测(同一策略、同一数据窗口); 净盈亏为**成本后**口径(已含手续费与滑点);\n",
    );
    out.push_str("      「基准」行 = 未加敏感性覆盖的那一次(即默认 `ricow backtest` 的口径)。\n");
    out
}

/// 敏感性扫描入口: 先跑一次未覆盖的基准, 再按各轴阶梯逐档跑, 输出对照表。
///
/// 逐档都走 [`run_backtest_inner`](同一撮合与指标口径), 不复制任何回测逻辑;
/// **刻意不为每档落 run card** —— 扫描是探索手段, 归档证据请走单次回测(会落卡)。
pub(crate) async fn run_backtest_sensitivity(
    spec: BacktestRunSpec,
    slippage_ladder: Option<Vec<f64>>,
    fee_ladder: Option<Vec<f64>>,
) -> CoreResult<String> {
    let base = run_backtest_inner(&spec).await?;
    let base_info = SensitivityBase {
        header: base.header(&spec.strategy),
        cost_line: format!(
            "手续费 maker {} / taker {} bps · 滑点 {} bps",
            fmt_bps(base.params.fee_maker_bps),
            fmt_bps(base.params.fee_taker_bps),
            fmt_bps(base.params.slippage_bps),
        ),
        data_source: base.data_source.clone(),
    };
    let mut axes = Vec::new();
    if let Some(ladder) = slippage_ladder {
        let mut rows = vec![SensitivityRow::from_outcome("基准".into(), &base)];
        for bps in ladder {
            let mut level_spec = spec.clone();
            level_spec.slippage_bps = Some(bps);
            let out = run_backtest_inner(&level_spec).await?;
            rows.push(SensitivityRow::from_outcome(fmt_bps(bps), &out));
        }
        axes.push(SensitivityAxis { name: "滑点", note: "", rows });
    }
    if let Some(ladder) = fee_ladder {
        let mut rows = vec![SensitivityRow::from_outcome("基准".into(), &base)];
        for bps in ladder {
            let mut level_spec = spec.clone();
            // 该档**完全决定**费用: 清掉同义覆盖, maker/taker 同设 (与 `--fee` 同口径)。
            level_spec.fee = None;
            level_spec.fee_maker = Some(bps);
            level_spec.fee_taker = Some(bps);
            let out = run_backtest_inner(&level_spec).await?;
            rows.push(SensitivityRow::from_outcome(fmt_bps(bps), &out));
        }
        axes.push(SensitivityAxis { name: "费用", note: "maker=taker 同设", rows });
    }
    Ok(format_sensitivity_report(&base_info, &axes))
}

// ---- 回测 run card (035): 可复现证据落盘 ----
//
// 对标 Vibe-Trading 的 trust-layer run card: 把"这次回测用了什么策略源码 / 什么数据窗口 /
// 什么参数 / 得到什么指标"固化成一份可归档、可 diff 的 JSON, 服务 P4 dogfood 的证据留档。

/// run card 结构版本 (字段增删时 +1; 与 `specs/backtest.md` 同步)。
const RUN_CARD_SCHEMA_VERSION: u32 = 1;

/// 策略源码 SHA-256 (小写 hex)。
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 文件名安全化: 非 `[A-Za-z0-9._-]` 一律替换为 `_`。
fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect()
}

/// 策略参数 JSON (剔除 `script` —— Lua 源码由 `source_sha256` 代表, 不重复落盘)。
fn params_json(config: &StrategyConfig) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in &config.params {
        if k == "script" {
            continue;
        }
        if let Ok(j) = serde_json::to_value(v) {
            out.insert(k.clone(), j);
        }
    }
    out
}

/// run card 的策略区。
///
/// 038 P1-E: 补 `Deserialize` —— 对齐工具要**读回**卡(`ricow align`)。
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RunCardStrategy {
    /// 调用方给出的策略名 (内置 id 或已部署策略名)。
    pub(crate) name: String,
    /// 策略类型 (`lua` / 内置类型名)。
    #[serde(rename = "type")]
    pub(crate) kind: String,
    /// Lua 源码 SHA-256 (小写 hex); 无源码 (不应发生) 时为 `none`。
    pub(crate) source_sha256: String,
    /// Lua 源码字节数。
    pub(crate) source_bytes: usize,
}

/// run card 的数据窗口区。
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RunCardWindow {
    pub(crate) pair: String,
    pub(crate) interval: String,
    pub(crate) market: String,
    pub(crate) position_mode: String,
    /// 请求取数根数 (窗口 + 预热)。
    pub(crate) requested_bars: u32,
    pub(crate) warmup_bars: u32,
    /// 实际喂给引擎的 K 线根数 (裁掉终点 bar 后)。
    pub(crate) bars: usize,
    pub(crate) first_open_time_ms: Option<i64>,
    pub(crate) last_open_time_ms: Option<i64>,
    /// 窗口终点 (毫秒, 不含); None = 到"现在"。
    pub(crate) end_ms: Option<i64>,
    /// 数据来源 (`binance-rest`; 2.2 本地缓存落地后可命中 `local-cache`)。
    pub(crate) data_source: String,
}

/// run card 的指标区 (回测报告标量; Decimal 一律转字符串保精度)。
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RunCardMetrics {
    pub(crate) total_trades: u64,
    pub(crate) rejected_count: u64,
    pub(crate) net_pnl: String,
    pub(crate) realized_pnl: String,
    pub(crate) total_fees: String,
    pub(crate) win_rate: f64,
    pub(crate) max_drawdown: String,
    pub(crate) annual_return: Option<f64>,
    pub(crate) annual_volatility: Option<f64>,
    pub(crate) sharpe: Option<f64>,
    pub(crate) sortino: Option<f64>,
    pub(crate) calmar: Option<f64>,
    pub(crate) profit_factor: Option<f64>,
    pub(crate) turnover_ratio: f64,
    pub(crate) equity_change_pct: f64,
    pub(crate) benchmark_return_pct: Option<f64>,
}

/// 一次回测的可复现证据卡。
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RunCard {
    pub(crate) schema_version: u32,
    pub(crate) generated_at: String,
    pub(crate) engine_version: String,
    pub(crate) strategy: RunCardStrategy,
    pub(crate) params: serde_json::Map<String, serde_json::Value>,
    pub(crate) window: RunCardWindow,
    pub(crate) metrics: RunCardMetrics,
}

/// run card 保留份数上限 (审计 资源-5): 每次回测写一个时间戳 JSON, 文件数无限增长。
///
/// 保留最近 N 份(按文件名里的时间戳前缀排序, 即写入时间序), 更早的随写入顺手删掉。
/// 取 200: 足够回看近期对比(证据卡单文件很小), 又给目录一个明确上界。
const RUN_CARD_KEEP: usize = 200;

/// 把 run card 写到 `<root>/run/backtest/<ts>-<strategy>-<pair>.json`, 返回落盘路径。
fn write_run_card(root: &Path, card: &RunCard) -> CoreResult<PathBuf> {
    let dir = root.join("run").join("backtest");
    std::fs::create_dir_all(&dir)
        .map_err(|e| CoreError::InvalidArgument(format!("创建 run card 目录失败: {e}")))?;
    let fname = format!(
        "{}-{}-{}.json",
        Utc::now().timestamp_millis(),
        sanitize_ident(&card.strategy.name),
        sanitize_ident(&card.window.pair)
    );
    let path = dir.join(fname);
    let json = serde_json::to_string_pretty(card)
        .map_err(|e| CoreError::Parse(format!("run card 序列化失败: {e}")))?;
    std::fs::write(&path, json)
        .map_err(|e| CoreError::InvalidArgument(format!("写 run card 失败: {e}")))?;
    // 顺手清理超量旧卡 (best-effort): 不影响本次写入结果, 失败只记日志。
    prune_run_cards(&dir);
    Ok(path)
}

/// 是否本模块自己写的 run card 文件 (`<数字>-...json` 形态)。
///
/// 单独抽出来是因为**两处**都依赖它: [`prune_run_cards`] 只删这类文件(目录里若混入用户
/// 手放的东西不能误删), [`read_run_cards`] 也只读这类文件(免得把别的 json 当成卡解析失败)。
fn is_run_card_file(p: &Path) -> bool {
    p.extension().and_then(|s| s.to_str()) == Some("json")
        && std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
        && p.file_name()
            .and_then(|s| s.to_str())
            .map(|n| {
                n.split('-')
                    .next()
                    .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_digit()))
            })
            .unwrap_or(false)
}

/// 读回全部 run card, 按写入时间**倒序**(最新在前) —— 038 P1-E 的对齐工具要用。
///
/// 坏卡(解析失败 / 结构不兼容)直接**跳过**并 warn: 一份坏文件不该让工具彻底不可用。
/// 返回 `(路径, 卡)` 便于调用方把"用了哪张卡"如实印出来(证据可追溯)。
pub(crate) fn read_run_cards(root: &Path) -> Vec<(PathBuf, RunCard)> {
    let dir = root.join("run").join("backtest");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> =
        entries.flatten().map(|e| e.path()).filter(|p| is_run_card_file(p)).collect();
    // 文件名 `<毫秒时间戳>-...` 前缀变长前字典序 = 时间序; 倒序取最新在前。
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    let mut out = Vec::new();
    for p in files {
        match std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<RunCard>(&t).map_err(|e| e.to_string()))
        {
            Ok(card) => out.push((p, card)),
            Err(e) => tracing::warn!(path = %p.display(), "跳过无法解析的 run card: {e}"),
        }
    }
    out
}

/// 只保留最近 [`RUN_CARD_KEEP`] 份 run card, 更早的删除 (审计 资源-5)。返回删除数。
///
/// 文件名以 `timestamp_millis-` 开头 → 按名字**字符串排序**即等价于按写入时间排序
/// (同位数毫秒时间戳字典序 = 数值序), 无需解析时间。只认 `.json` 且以数字前缀命名的
/// 文件 —— 别的一概不碰(目录里若混入用户手放的东西不能误删)。
fn prune_run_cards(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut cards: Vec<std::path::PathBuf> =
        entries.flatten().map(|e| e.path()).filter(|p| is_run_card_file(p)).collect();
    if cards.len() <= RUN_CARD_KEEP {
        return 0;
    }
    cards.sort();
    let mut removed = 0;
    for p in &cards[..cards.len() - RUN_CARD_KEEP] {
        if std::fs::remove_file(p).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::display_width;
    use crate::commands::test_util::ENV_LOCK;

    /// 051 复核 B11: 引擎回放的 CPU 段包装 —— **两种运行时形态都必须给出同样的结果**。
    /// 生产是 `#[tokio::main]` 多线程(走 `block_in_place`); `#[tokio::test]` 是当前线程运行时,
    /// 那里 `block_in_place` **会 panic**, 故必须走内联分支。这个用例就是钉住这条分支 ——
    /// 少了它, 一次"顺手改成无条件 block_in_place"会让全部回测单测当场炸掉, 而且崩因离现场很远。
    #[tokio::test]
    async fn test_block_in_place_helper_works_on_current_thread_runtime() {
        // 当前线程运行时: 走内联分支, 值照常传回。
        assert_eq!(block_in_place_if_multithread(|| 1 + 1), 2);
        let s = block_in_place_if_multithread(|| String::from("ok"));
        assert_eq!(s, "ok");
    }

    /// 具名多线程运行时: 走 `block_in_place` 分支, 结果一致且不 panic。
    #[test]
    fn test_block_in_place_helper_works_on_multithread_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("建多线程运行时");
        let got = rt.block_on(async { block_in_place_if_multithread(|| "mt") });
        assert_eq!(got, "mt");
        // 运行时之外(无 current handle)也要能跑 —— 走内联分支。
        assert_eq!(block_in_place_if_multithread(|| 42), 42);
    }

    /// 审计 低危 #4: 根数上限校验 —— 常规窗口放行, 越界窗口报错且文案点名建议。
    #[test]
    fn test_check_bar_budget_allows_reasonable_and_rejects_huge() {
        // 90 天 1h ≈ 2160 根 → 放行。
        assert!(check_bar_budget(2_160, 90, "1h").is_ok());
        // 恰好在上限 → 放行(边界闭区间)。
        assert!(check_bar_budget(MAX_BACKTEST_BARS as u32, 90, "1m").is_ok());
        // 超上限一根 → 拒。
        let err = check_bar_budget(MAX_BACKTEST_BARS as u32 + 1, 100_000, "1m").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("回测窗口过大"), "{msg}");
        assert!(msg.contains("--days"), "报错应给出可执行的改法: {msg}");
        // 极端笔误: 100000 天 1m (u32 内可表示) 也应被挡。
        let huge = ((100_000f64) * 24.0 / (1.0 / 60.0)) as u32;
        assert!(check_bar_budget(huge, 100_000, "1m").is_err());
    }

    /// P0-2 回归(2026-10-05): 复刻实测口径 —— 744 根 klines(前 24 根预热) + 720 评测 bar。
    /// 价格必须取**尾部** 720 根与权益逐点对齐, 且丢掉曲线初始现金点。
    #[test]
    fn test_align_window_skips_front_warmup_and_drops_initial_equity() {
        let n_price = 744usize;
        let total_bars = 720usize;
        let closes: Vec<f64> = (0..n_price).map(|i| 100.0 + i as f64).collect();
        let times: Vec<i64> = (0..n_price).map(|i| 1_000_000 + i as i64 * 3_600_000).collect();
        // equity = [初始现金] + 720 个 per-bar 估值。
        let mut eq: Vec<Decimal> = vec![Decimal::from(10_000i64)];
        for i in 0..total_bars {
            eq.push(Decimal::from(10_000i64 + i as i64));
        }
        let (t, p, e) = BacktestOutcome::align_window(total_bars, &closes, &times, &eq);
        assert_eq!((t.len(), p.len(), e.len()), (total_bars, total_bars, total_bars));
        // 价格窗口 = 尾部 720 根(首个 = closes[24] 而非 closes[0])。
        assert_eq!(p[0], closes[24]);
        assert_eq!(t[0], times[24]);
        assert_eq!(p[p.len() - 1], closes[743]);
        assert_eq!(t[t.len() - 1], times[743]);
        // 权益丢初始点: 首值 = eq[1] = 初始现金; 末值 = 第 720 个 per-bar 估值。
        assert_eq!(e[0], 10_000.0);
        assert_eq!(e[e.len() - 1], 10_719.0);
    }

    /// 无预热段: 窗口 = 全部, 三序列等长且逐点同刻。
    #[test]
    fn test_align_window_no_warmup() {
        let closes: Vec<f64> = (0..5).map(|i| i as f64).collect();
        let times: Vec<i64> = (0..5).map(|i| i as i64).collect();
        let mut eq = vec![Decimal::from(0i64)];
        for i in 0..5 {
            eq.push(Decimal::from(i as i64));
        }
        let (t, p, e) = BacktestOutcome::align_window(5, &closes, &times, &eq);
        assert_eq!((t.len(), p.len(), e.len()), (5, 5, 5));
        assert_eq!(p[0], closes[0]);
        assert_eq!(t[0], times[0]);
        assert_eq!(e[0], 0.0);
    }

    /// 退化输入一律回空(前端据此不画图), 不 panic、不越界。
    #[test]
    fn test_align_window_degenerate_is_empty() {
        let (t, p, e) = BacktestOutcome::align_window(0, &[], &[], &[]);
        assert!(t.is_empty() && p.is_empty() && e.is_empty());
        // 只有初始点、无 per-bar 估值 → 0 点。
        let (t2, p2, e2) =
            BacktestOutcome::align_window(5, &[1.0, 2.0], &[1, 2], &[Decimal::from(1i64)]);
        assert!(t2.is_empty() && p2.is_empty() && e2.is_empty());
        // total_bars 大于价格序列 → 被夹到可用长度, 不越界。
        let (t3, p3, e3) = BacktestOutcome::align_window(
            999,
            &[1.0, 2.0, 3.0],
            &[10, 20, 30],
            &[Decimal::from(0i64), Decimal::from(1i64), Decimal::from(2i64), Decimal::from(3i64)],
        );
        assert_eq!((t3.len(), p3.len(), e3.len()), (3, 3, 3));
        assert_eq!(t3, vec![10i64, 20, 30]);
    }

    /// 039 FR-5: 基准线口径 = 023 指标卡 —— 建仓前空白, 建仓点起按 本金 × 价/建仓价 等比放大。
    #[test]
    fn test_benchmark_series_starts_at_entry_and_matches_scalar() {
        let times = vec![100i64, 200, 300, 400];
        let price = vec![10.0, 20.0, 30.0, 40.0];
        let entry_time = chrono::DateTime::from_timestamp_millis(300).expect("合法时间戳");
        let out = BacktestOutcome::benchmark_series(
            &times,
            &price,
            Some(entry_time),
            Some(Decimal::from(20i64)),
            Some(Decimal::from(1_000i64)),
        );
        assert_eq!(out.len(), times.len());
        // 建仓前 (t < 300) 是空白, 不是 0 —— 画成 0 会凭空多一段"本金线"。
        assert_eq!(out[0], None);
        assert_eq!(out[1], None);
        assert_eq!(out[2], Some(1_500.0), "1000 × 30/20");
        assert_eq!(out[3], Some(2_000.0), "1000 × 40/20");
        // 末点换算成收益率 == 指标卡口径 (100 × (40/20 − 1) = 100%)。
        let last_pct = (out[3].unwrap() / 1_000.0 - 1.0) * 100.0;
        assert!((last_pct - 100.0).abs() < 1e-9, "基准收益率 = {last_pct}");
    }

    /// 039 FR-5: 窗口内从未成交 / 入参缺失 / 建仓价非法 → 整条空白, 不编造基准。
    #[test]
    fn test_benchmark_series_all_none_when_unavailable() {
        let times = vec![1i64, 2];
        let price = vec![10.0, 11.0];
        let ts = chrono::DateTime::from_timestamp_millis(1).expect("合法时间戳");
        // 从未成交: `benchmark_entry_time` 为 None(组合路径亦如此)。
        assert_eq!(
            BacktestOutcome::benchmark_series(&times, &price, None, None, None),
            vec![None, None]
        );
        // 缺本金 / 缺价 / 价为 0 / 价非有限 → 一律空白(不产出 inf/NaN 喂图表库)。
        for (p, e) in [
            (Some(Decimal::from(10i64)), None),
            (None, Some(Decimal::from(100i64))),
            (Some(Decimal::ZERO), Some(Decimal::from(100i64))),
        ] {
            let out = BacktestOutcome::benchmark_series(&times, &price, Some(ts), p, e);
            assert_eq!(out, vec![None, None], "p={p:?} 应整条空白");
        }
    }

    /// 039 FR-6: 逐点回撤与标量 `max_drawdown` 同口径 —— 峰值处 0, 序列最小值 = −最大回撤。
    /// 全分辨率语义: 必须喂原始曲线(抽稀后重算会低估), 这里直接对照 `ricow_strategy::pnl`。
    #[test]
    fn test_drawdown_series_matches_scalar_max_drawdown() {
        let equity = [100.0, 110.0, 90.0, 95.0, 80.0];
        let dd = BacktestOutcome::drawdown_series(&equity);
        assert_eq!(dd[0], 0.0, "首个点即峰值 → 0");
        assert_eq!(dd[1], 0.0, "新高 → 0");
        assert!((dd[2] + 20.0 / 110.0).abs() < 1e-12, "110 → 90");
        assert!((dd[4] + 30.0 / 110.0).abs() < 1e-12, "110 → 80");
        let scalar = ricow_strategy::max_drawdown(
            &equity.iter().map(|v| Decimal::try_from(*v).unwrap()).collect::<Vec<_>>(),
        )
        .to_f64()
        .unwrap();
        assert!(
            (-dd.iter().cloned().fold(f64::INFINITY, f64::min) - scalar).abs() < 1e-12,
            "序列最深处 {dd:?} 应等于 −{scalar}"
        );
        // 单调上涨 / 空序列: 无回撤。
        assert_eq!(BacktestOutcome::drawdown_series(&[1.0, 2.0, 3.0]), vec![0.0, 0.0, 0.0]);
        assert!(BacktestOutcome::drawdown_series(&[]).is_empty());
    }

    /// 039: `None` 抽稀必须透传(基准线建仓前的空白段不能被压成 0), 且保首尾。
    #[test]
    fn test_downsample_opt_keeps_ends_and_transparent_none() {
        let v = vec![Some(0.0), None, Some(2.0), None, Some(4.0), None];
        // stride=2 → 取 idx 0/2/4, 末点(idx5)非整数倍 → 补一个。
        assert_eq!(
            BacktestOutcome::downsample_opt(&v, 2),
            vec![Some(0.0), Some(2.0), Some(4.0), None]
        );
        // stride=1 原样; 偶数长度不被补点。
        assert_eq!(BacktestOutcome::downsample_opt(&v, 1), v);
        let even = vec![Some(0.0), None];
        assert_eq!(BacktestOutcome::downsample_opt(&even, 2), vec![Some(0.0), None]);
    }

    #[test]
    fn test_parse_param_bool_and_number() {
        // 回归(2026-09-18): true/false 必须解析成 Boolean —— 落到 String 时 Lua 的
        // ctx:config_bool 会恒读成 false, 导致 `--param xxx=true` 静默失效。
        assert!(matches!(
            parse_param("enter_at_start=true"),
            Some((_, ConfigValue::Boolean(true)))
        ));
        assert!(matches!(
            parse_param("enter_at_start=false"),
            Some((_, ConfigValue::Boolean(false)))
        ));
        assert!(matches!(parse_param("atr_mult=2.5"), Some((_, ConfigValue::Float(_)))));
        assert!(matches!(parse_param("pair=SOLUSDT"), Some((_, ConfigValue::String(_)))));
        assert!(parse_param("novalue").is_none());
    }

    #[test]
    // ENV_LOCK 串行化 RICOW_ROOT 的读写, 防止并行测试读到彼此的环境变量(见 mod.rs 的 ENV_LOCK 说明)。
    fn test_resolve_config_toml_priority() {
        // strategies/<name>.toml 命中 → TOML 加载; --param 透传覆盖 TOML 参数。
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("RICOW_ROOT", "/tmp/ricow-bt-test");
        let dir = crate::commands::ensure_strategies_dir().unwrap();
        std::fs::write(
            dir.join("demo.toml"),
            r#"
[strategy]
name = "demo"
type = "linear_position_grid"
enabled = true
exchange = "binance"

[strategy.params]
pair = "ETH"
atr_mult = 0.02
"#,
        )
        .unwrap();
        let _exchange = crate::commands::bn_exchange().unwrap();
        let args = BacktestArgs {
            strategy: "demo".into(),
            params: vec!["min_spacing_pct=0.01".into()],
            ..Default::default()
        };
        let cfg = resolve_config(&args).unwrap();
        assert_eq!(cfg.strategy_type, "lua", "内置名 TOML 应 Lua 化");
        assert_eq!(cfg.get_str("pair"), Some("ETH"));
        assert_eq!(cfg.get_f64("atr_mult"), Some(0.02));
        assert_eq!(cfg.get_f64("min_spacing_pct"), Some(0.01), "--param 应覆盖 TOML");
        assert!(cfg.get_str("script").unwrap().contains("on_tick"), "应注入内置脚本");
        std::env::remove_var("RICOW_ROOT");
    }

    #[test]
    // ENV_LOCK 串行化 RICOW_ROOT 的读写, 防止并行测试读到彼此的环境变量(见 mod.rs 的 ENV_LOCK 说明)。
    fn test_resolve_config_missing_pair_falls_back_to_args() {
        // TOML 无 pair → run 阶段用 --pair 兜底 (resolve_config 本身不报错)。
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("RICOW_ROOT", "/tmp/ricow-bt-test2");
        let dir = crate::commands::ensure_strategies_dir().unwrap();
        std::fs::write(
            dir.join("nopair.toml"),
            r#"
[strategy]
name = "nopair"
type = "linear_position_grid"
enabled = true
exchange = "binance"
"#,
        )
        .unwrap();
        let _exchange = crate::commands::bn_exchange().unwrap();
        let args = BacktestArgs {
            strategy: "nopair".into(),
            pair: Some("BNBUSDT".into()),
            ..Default::default()
        };
        let cfg = resolve_config(&args).unwrap();
        assert!(cfg.get_str("pair").is_none(), "TOML 无 pair 时 resolve 不注入");
        std::env::remove_var("RICOW_ROOT");
    }

    #[test]
    fn test_run_card_sha256_and_sanitize() {
        // 空串 SHA-256 已知向量。
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(sanitize_ident("shannon_spot_grid"), "shannon_spot_grid");
        assert_eq!(sanitize_ident("ETH/USDT:x"), "ETH_USDT_x", "非法字符应替换为 _");
    }

    /// 审计 资源-5: run card 只保留最近 N 份, 更早的删掉; 非本函数产物不碰。
    #[test]
    fn test_prune_run_cards_keeps_latest_and_ignores_foreign_files() {
        let dir = std::env::temp_dir().join(format!(
            "ricow-runcard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 造 RUN_CARD_KEEP + 10 份合法卡 (时间戳递增) + 2 份"外来文件"。
        let total = RUN_CARD_KEEP + 10;
        for i in 0..total {
            let ts = 1_700_000_000_000i64 + i as i64;
            std::fs::write(dir.join(format!("{ts}-s-ETHUSDT.json")), "{}").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), "keep me").unwrap();
        std::fs::write(dir.join("manual.json"), "{}").unwrap();

        let removed = prune_run_cards(&dir);
        assert_eq!(removed, 10, "应删掉超量的 10 份");

        let cards: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(cards.iter().filter(|n| n.ends_with("-s-ETHUSDT.json")).count(), RUN_CARD_KEEP);
        // 最早的 10 份被删, 最新的仍在。
        assert!(
            !cards.contains(&format!("{}-s-ETHUSDT.json", 1_700_000_000_000i64)),
            "最早的应被删"
        );
        assert!(
            cards.contains(&format!("{}-s-ETHUSDT.json", 1_700_000_000_000i64 + total as i64 - 1)),
            "最新的必须留下"
        );
        // 外来文件不动。
        assert!(cards.contains(&"notes.txt".to_string()), "非 json 不该碰");
        assert!(cards.contains(&"manual.json".to_string()), "非时间戳命名的 json 不该碰");

        // 未超量时一条不删。
        assert_eq!(prune_run_cards(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_card_params_json_excludes_script() {
        let mut params = HashMap::new();
        params.insert("pair".into(), ConfigValue::String("ETHUSDT".into()));
        params.insert("script".into(), ConfigValue::String("-- lua 源码".into()));
        params.insert("order_size".into(), ConfigValue::Float(0.02));
        let cfg = StrategyConfig {
            name: "t".into(),
            strategy_type: "lua".into(),
            enabled: true,
            exchange: "binance".into(),
            params,
            dry_run_started_at: None,
            live_enabled: false,
            market: "spot".into(),
            position_mode: "one-way".into(),
            backtest: None,
        };
        let j = params_json(&cfg);
        assert!(!j.contains_key("script"), "script 不应落盘 (由 source_sha256 代表)");
        assert_eq!(j.get("pair").and_then(|v| v.as_str()), Some("ETHUSDT"));
        assert_eq!(j.get("order_size").and_then(|v| v.as_f64()), Some(0.02));
    }

    // ---- 敏感性扫描 (036) ----

    /// 造一行敏感性结果 (只看净盈亏符号与展示)。
    fn sens_row(label: &str, net: i64) -> SensitivityRow {
        SensitivityRow {
            label: label.into(),
            total_trades: 1,
            net_pnl: Decimal::from(net),
            equity_change_pct: 0.0,
            max_drawdown: Decimal::ZERO,
            sharpe: None,
            win_rate: 0.0,
            total_fees: Decimal::ZERO,
        }
    }

    #[test]
    fn test_parse_ladder_defaults_and_errors() {
        // 未给开关 = 不扫。
        assert!(parse_ladder(None, DEFAULT_SLIPPAGE_LADDER).unwrap().is_none());
        // 只给开关不给档位 = 用默认阶梯。
        let d = parse_ladder(Some(""), DEFAULT_SLIPPAGE_LADDER).unwrap().unwrap();
        assert_eq!(d, vec![0.0, 5.0, 10.0]);
        let f = parse_ladder(Some("  "), DEFAULT_FEE_LADDER).unwrap().unwrap();
        assert_eq!(f, vec![5.0, 10.0, 20.0], "空白同样落默认");
        // 显式档位(含小数与多余空格)。
        let e = parse_ladder(Some(" 0, 2.5 ,10 "), DEFAULT_SLIPPAGE_LADDER).unwrap().unwrap();
        assert_eq!(e, vec![0.0, 2.5, 10.0]);
        // 单档不成敏感性。
        assert!(parse_ladder(Some("5"), DEFAULT_SLIPPAGE_LADDER).is_err());
        // 非数字 / 负数 / 默认档位被逗号清空 → 都当场报错, 不给假扫描。
        assert!(parse_ladder(Some("a,b"), DEFAULT_SLIPPAGE_LADDER).is_err());
        assert!(parse_ladder(Some("-1,5"), DEFAULT_SLIPPAGE_LADDER).is_err());
        assert!(parse_ladder(Some(","), DEFAULT_SLIPPAGE_LADDER).is_err());
    }

    #[test]
    fn test_axis_summary_steady_and_flip() {
        let steady_up = SensitivityAxis {
            name: "滑点",
            note: "",
            rows: vec![sens_row("基准", 100), sens_row("5", 40), sens_row("10", 3)],
        };
        assert!(axis_summary(&steady_up).contains("始终为正"));

        let steady_down = SensitivityAxis {
            name: "滑点",
            note: "",
            rows: vec![sens_row("基准", -100), sens_row("5", -40)],
        };
        assert!(axis_summary(&steady_down).contains("始终为负"));

        // 翻转: 点名翻转落在哪两档之间 (基准 → 10 bps)。
        let flip = SensitivityAxis {
            name: "费用",
            note: "maker=taker 同设",
            rows: vec![sens_row("基准", 100), sens_row("5", 20), sens_row("10", -30)],
        };
        let s = axis_summary(&flip);
        assert!(s.contains("翻转"), "{s}");
        assert!(s.contains("5 → 10 bps"), "{s}");
    }

    #[test]
    fn test_fmt_bps_and_display_width() {
        assert_eq!(fmt_bps(0.0), "0");
        assert_eq!(fmt_bps(10.0), "10");
        assert_eq!(fmt_bps(2.5), "2.50");
        // CJK 全角按 2 列算, 表头才能对齐。
        assert_eq!(display_width("档位"), 4);
        assert_eq!(display_width("abc"), 3);
        assert_eq!(pad_display("档位", 8).chars().count(), 6, "2 个全角字 + 4 个补位空格");
        assert_eq!(display_width(&pad_display("档位", 8)), 8);
    }

    #[test]
    fn test_sensitivity_table_includes_axes_and_rows() {
        let base = SensitivityBase {
            header: "回测报告: demo ETHUSDT (90 天, 1h K 线, 现货)".into(),
            cost_line: "手续费 maker 10 / taker 10 bps · 滑点 0 bps".into(),
            data_source: "local-cache".into(),
        };
        let axes = vec![
            SensitivityAxis {
                name: "滑点",
                note: "",
                rows: vec![sens_row("基准", 100), sens_row("10", -5)],
            },
            SensitivityAxis {
                name: "费用",
                note: "maker=taker 同设",
                rows: vec![sens_row("10", -5)],
            },
        ];
        let text = format_sensitivity_report(&base, &axes);
        assert!(text.contains("回测敏感性"));
        assert!(text.contains("local-cache"), "数据来源要如实打印: {text}");
        assert!(text.contains("--- 滑点敏感性 (bps) ---"), "{text}");
        assert!(text.contains("--- 费用敏感性 (bps, maker=taker 同设) ---"), "{text}");
        // 两轴都在, 每轴都有表头行与结论段。
        assert_eq!(text.matches("档位").count(), 2);
        assert_eq!(text.matches("结论:").count(), 2);
        assert!(text.contains("净盈亏为**成本后**口径"));
    }
}
