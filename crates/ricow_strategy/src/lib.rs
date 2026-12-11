//! `ricow_strategy` — 策略契约层: Strategy/Context trait / 回测上下文 / 本地存储 / PnL。
//!
//! 平台不做投资风控(019-R5, 2026-09-16): 盈亏/仓位政策由策略自管;
//! 仅保留固定 100 单/秒的 [`OrderGuard`] 工程护栏防程序失控。
//!
//! 070 起策略由 Rust 编写: 内置策略在 `ricow_strategies` crate, 经 [`resolver`]
//! 工厂注册表实例化; API 规范见 `specs/strategy-api.md`。

mod align;
mod backtest;
mod config;
mod context;
mod db;
pub mod events;
pub mod resolver;
mod fee;
/// 038 P1-D: K 线时间连续性校验(数据缺口检测)—— 纯逻辑, 供回测取数后调用。
pub mod gaps;
/// 指标库 (specs/strategy-api.md): Rust 策略直接调用, 不经 Context。
pub mod indicators_api;
mod metrics;
mod multiframe;
mod name;
mod order_guard;
mod pnl;
mod strategy;

pub use align::{
    align_order, align_price_to_tick, floor_to_step, is_owned, ownership_prefix,
    prepare_live_order, AlignedOrder, MAX_CLIENT_ORDER_ID_LEN,
};
pub use backtest::{BacktestContext, BacktestReport, HedgeSides};
pub use config::{
    is_engine_channel_key, BacktestParams, BacktestToml, ConfigValue, StrategyConfig,
};
pub use context::{Context, DryRunContext, LiveContext, Prepared};
pub use db::{
    Database, FillRecord, FillWithMode, OrderRecord, PnlSnapshotRecord, PositionRecord,
    PreviewRecord, SqlxResultExt, WebMessageRecord, WebSessionRecord, WEB_ROLE_ASSISTANT,
    WEB_ROLE_HOST, WEB_ROLE_USER,
};
pub use fee::FeeModel;
pub use multiframe::{resample_complete, tf_key, tf_ms_of, TfCache};
pub use name::{
    prefix_conflict, suggest_strategy_name, validate_strategy_name, MAX_STRATEGY_NAME_LEN,
};
pub use order_guard::{OrderGuard, OrderGuardError, DEFAULT_MAX_ORDERS_PER_SEC, RATE_WINDOW_MS};
// 039: 平仓明细类型随 `BacktestReport` 公开字段一起出圈 (明细表用它); `max_drawdown` 公开
// 是为了让图表侧的回撤序列能**机械对照**标量口径 (前端曲线的"最深点 = −最大回撤"由测试锁死)。
pub use pnl::{max_drawdown, ClosedTrade, PnlTracker, MAX_CLOSED_TRADES};
pub use strategy::Strategy;
pub use resolver::{resolver, set_resolver, StrategyResolver};
