//! `ricow` CLI 入口 — clap 命令分发。

mod commands;
mod strategies;
mod supervisor;

use clap::{Parser, Subcommand};

use commands::{align, backtest, ctrl, daemon, db, exposure, instances, logs, market, pairs, run};

#[derive(Parser)]
#[command(name = "ricow", version, about = "ricow 本地量化终端 (回测 / Dry Run / 实盘)")]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // CLI 子命令参数结构体天生偏大, 变体大小差异无实际代价
enum Command {
    /// 启动策略 (经 daemon 后台运行; 前台调试用 run)
    Start(ctrl::StartArgs),
    /// 停止策略 (优雅停机; 清理由策略 on_stop 执行)
    Stop(ctrl::StopArgs),
    /// **紧急按住全部**: 停止当前所有运行中的实例, 但 daemon 继续运行 (057-G4)
    ///
    /// 与 `stop --close-all` 的分工: `--close-all` 平**单个**实例的仓; 本命令按**全部**实例。
    /// 平仓是独立的不可逆动作, 必须显式加 `--close-all`。
    Kill(ctrl::KillArgs),
    /// 重启策略 (stop + start)
    Restart(ctrl::RestartArgs),
    /// 列出策略实例与状态
    List(instances::ListArgs),
    /// 查看状态 (无参列出全部; 带 name 查看单实例详情)
    Status(instances::StatusArgs),
    /// 查看单实例运行信息 (含成交统计与日志路径)
    Info(instances::InfoArgs),
    /// 查看成交记录 (按策略过滤)
    Fills(instances::FillsArgs),
    /// 跨策略组合敞口 (只读: 各标的净头寸 + 挂单数, 数据源 = 本地库)
    Exposure(exposure::ExposureArgs),
    /// 实盘/回测对齐 (只读): 同一窗口内回测指标 vs 实盘成交, 偏差自己暴露; 不改任何数据
    Align(align::AlignArgs),
    /// 策略进程管理器 (start/stop/status/run)
    Daemon(daemon::DaemonArgs),
    /// 前台运行策略 (Dry Run, 退出前无自动重启)
    Run(run::RunArgs),
    /// 命令行回测
    Backtest(backtest::BacktestArgs),
    /// 参数优化 (044): 网格/随机搜索包回测 → 打分表 → 可选写回 TOML
    Optimize(commands::optimize::OptimizeArgs),
    /// 实时行情
    Ticker(market::TickerArgs),
    /// 盘口
    Orderbook(market::OrderbookArgs),
    /// 交易对视野 (默认只列股票类; --all 列全部)
    Pairs(pairs::PairsArgs),
    /// K 线库管理
    Db(db::DbArgs),
    /// 日志 (读 logs/<name>.log, --follow 尾随)
    Logs(logs::LogsArgs),
}

#[tokio::main]
async fn main() {
    // rustls 的 crypto provider 必须**显式**选择: 依赖图里 aws-lc-rs(经 tokio-rustls 默认特性)与
    // ring(reqwest 的 rustls-tls)并存时, rustls 无法自动判定, WebSocket 建 TLS 会 panic
    // ("Could not automatically determine the process-level CryptoProvider")。
    // 实测(2026-09-14, 真实 demo 冒烟): reqwest 0.13 引入后暴露; REST 侧因显式指定 provider 而不受影响。
    if rustls::crypto::ring::default_provider().install_default().is_err() {
        // 已被其它组件装过 → 保持既有选择(clap 的 --help 不该因此受影响, 静默即可)
    }

    // 070: 装配 Rust 策略工厂注册表 (loader 对非内置 type 经此路由到策略工厂)。
    ricow_strategy::set_resolver(&ricow_strategies::Registry);

    // 日志一律写 stderr: stdout 留给命令输出。
    // 043: RICOW_LOG_FORMAT=json 时输出 JSON 行(结构化采集用); 其余值/缺省 = 纯文本不变。
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info".into());
    let json_logs = std::env::var("RICOW_LOG_FORMAT")
        .map(|v| v.trim().eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    if json_logs {
        tracing_subscriber::fmt()
            .json()
            .with_writer(std::io::stderr)
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_writer(std::io::stderr).with_env_filter(filter).init();
    }

    let cli = Cli::parse();
    let result = match cli.command {
        // 070: 裸入口不再进 AI 对话, 改为打印帮助 (子命令均为本地操作)。
        None => {
            use clap::CommandFactory;
            let _ = Cli::command().print_help();
            println!();
            Ok(())
        }
        Some(Command::Start(args)) => ctrl::start(args).await,
        Some(Command::Stop(args)) => ctrl::stop(args).await,
        Some(Command::Kill(args)) => ctrl::kill(args).await,
        Some(Command::Restart(args)) => ctrl::restart(args).await,
        Some(Command::List(args)) => instances::list(args).await,
        Some(Command::Status(args)) => instances::status(args).await,
        Some(Command::Info(args)) => instances::info(args).await,
        Some(Command::Fills(args)) => instances::fills(args).await,
        Some(Command::Exposure(args)) => exposure::run(args).await,
        Some(Command::Align(args)) => align::run(args).await,
        Some(Command::Daemon(args)) => daemon::run(args).await,
        Some(Command::Run(args)) => run::run(args).await,
        Some(Command::Backtest(args)) => backtest::run(args).await,
        Some(Command::Optimize(args)) => commands::optimize::run(args).await,
        Some(Command::Ticker(args)) => market::ticker(args).await,
        Some(Command::Orderbook(args)) => market::orderbook(args).await,
        Some(Command::Pairs(args)) => pairs::pairs(args).await,
        Some(Command::Db(args)) => db::run(args).await,
        Some(Command::Logs(args)) => logs::run(args),
    };

    if let Err(e) = result {
        let msg = e.to_string();
        eprintln!("错误: {msg}");
        // #016: README §6 承诺的排障路径 —— network error 分支补可复制的连通性检查与代理提示
        // (国内用户撞到的第一个错通常正是它)。
        if msg.contains("network error") {
            eprintln!(
                "提示: 网络错误时先确认代理是否生效: `curl https://api.binance.com/api/v3/time` 应返回 JSON; \
                 国内网络通常需设置 HTTPS_PROXY / HTTP_PROXY 环境变量后重试 (见 README §6)。"
            );
        }
        std::process::exit(1);
    }
}
