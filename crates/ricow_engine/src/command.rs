//! 命令分发: 组合 loader / market / backtest / keys 完成引擎动作。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::Utc;
use futures::{Stream, StreamExt};
use ricow_core::{
    Balance, CoreError, CoreResult, Exchange, Kline, Market, OrderAction, OrderAck, OrderFill,
    OrderRequest, OrderSide, OrderStatus, OrderUpdate, Position, UserEvent,
};
use ricow_strategy::events;
use ricow_strategy::{
    is_owned, Context, Database, DryRunContext, LiveContext, OrderRecord, PnlSnapshotRecord,
    PnlTracker, PositionRecord, Prepared, Strategy, StrategyConfig,
};
use rust_decimal::Decimal;

use crate::backtest_runner::run_backtest;
use crate::live::{
    must_refuse_start, orphan_query_refuse_message, orphan_refuse_message, plan_cleanup,
    residual_owned, split_owned, CleanupOutcome, OnceGate,
};
use crate::loader::load_strategy;
use crate::market;
use crate::notify::{Notifier, NotifyEvent};
use crate::oms::{OmsCounts, OrderRegistry, RecordVerdict};

/// 引擎入口 — 无状态命令分发。
pub struct Engine;

/// 记一条**实例级**运行事件(启动 / 停止)。
///
/// 事件流是旁路: 写失败由 [`events::EventWriter::emit`] 自己吞掉(并只提醒一次),
/// 这里刻意不返回 `Result` —— 观测能力缺失不该阻断交易。
fn emit_run_event(
    w: &events::EventWriter,
    kind: &str,
    strategy: &str,
    mode: &str,
    reason: Option<String>,
) {
    let mut ev = events::RunEvent::new(kind, strategy, mode, chrono::Utc::now().timestamp_millis());
    ev.reason = reason;
    w.emit(&ev);
}

/// 停机原因 (由调用方注入的信号决定; 用于日志与实例台账)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// 收到停机指令 (`ricow stop` / daemon 下发)
    Requested,
    /// 管理器已不在 (stdin 管道 EOF) —— 自愈路径
    ManagerGone,
    /// 前台调试被中断 (Ctrl-C)
    Interrupted,
    /// 行情流结束 (交易所连接断开, 视为异常)
    StreamEnded,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            StopReason::Requested => "停机指令",
            StopReason::ManagerGone => "管理器已退出 (管道 EOF)",
            StopReason::Interrupted => "用户中断 (Ctrl-C)",
            StopReason::StreamEnded => "行情流中断",
        };
        write!(f, "{s}")
    }
}

/// 停机请求 (来自 stdin 指令 / daemon 下发 / Ctrl-C)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StopRequest {
    /// 停机原因 (None = 尚未请求)
    pub reason: Option<StopReason>,
    /// 是否在停机清理时平掉策略持仓 (`stop --close-all`)
    pub close_all: bool,
}

/// 停机信号接收端: `Some(req)` 表示请求停机。
pub type StopSignal = tokio::sync::watch::Receiver<Option<StopRequest>>;

/// 引擎运行模式 (026 FR-002/D5)。
///
/// `as_str()` 是**落库口径** (`orders.mode` / `positions.mode`): 稳定短串, 与界面文案解耦;
/// `label()` 是**面向用户的标签**, 与 CLI `Mode::label()` 逐字一致 (日志文案零变化)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    DryRun,
    Demo,
    Live,
}

impl RunMode {
    /// 落库口径。改动它会打断既有数据, 不得随文案调整。
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::DryRun => "dry_run",
            RunMode::Demo => "demo",
            RunMode::Live => "live",
        }
    }

    /// 面向用户的模式名 (打印时必须如实, 绝不把 demo 说成实盘)。
    pub fn label(self) -> &'static str {
        match self {
            RunMode::DryRun => "dry run",
            RunMode::Demo => "测试网模拟盘(demo)",
            RunMode::Live => "实盘",
        }
    }
}

/// 运行的观测上下文 (035): 运行模式标签 + 可选事件流写入器。
///
/// 两者都在 CLI 侧装配 (`run.rs`), 引擎只消费; 打包成一个参数是为了不让 `run_live`
/// 的签名继续膨胀 (独立传参时 8 个, 超过 clippy 阈值)。
#[derive(Clone)]
pub struct RunTelemetry {
    /// 运行模式: 日志标签 (`label()`) 与落库口径 (`as_str()`) 的唯一来源。
    pub mode: RunMode,
    /// 运行事件流: `None` = 不记事件 (库内调用 / 单测)。
    pub events: Option<Arc<events::EventWriter>>,
}

/// 停机清理后吸干用户流的窗口: 兜底平仓的成交只能靠用户流送达 (少了它会漏记成交)。
const CLEANUP_DRAIN_WINDOW: Duration = Duration::from_secs(5);

/// 资金费补拉回溯窗口 (014 D3): 7 天 —— 资金费 8h 一条, 足够覆盖停机时长。
const FUNDING_LOOKBACK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 资金费增量拉取间隔 (014 D4): 30 分钟 —— 资金费 8h 结算一次, 该粒度足够且无变现频压力。
const FUNDING_POLL_SECS: u64 = 1800;

/// 行情陈旧判定阈值 (秒): 深度流正常 100ms 一帧, 超过此阈值无任何行情帧 = 流已死或挂起
/// (审计 H-4 看门狗)。WS 守护层内部重连对主循环透明, `Quote(None)` 分支实际不可达,
/// 该阈值是断线的最后一道可观测防线。
const QUOTE_STALE_SECS: u64 = 120;
/// 看门狗巡检间隔 (秒)。
const WATCHDOG_INTERVAL_SECS: u64 = 30;

/// 持仓/余额**周期性 REST 对账**间隔 (秒): 5 分钟 (审计 中危 #9)。
///
/// 用户数据流守护层对主循环**透明重连**(见 `futures_ws::run_user_data_ws` /
/// `ws::run_user_stream`), 重连窗口内被动成交的用户流帧会永久丢失 —— 引擎不知道有这笔成交,
/// 持仓/现金视图停在对账前的旧值, 策略可能据此重复开仓。限价单没有 `any_filled`
/// 补偿路径(市价单有), 只能靠周期对账兜底: 每 5 分钟拉一次 REST 持仓/余额,
/// 把漂移的视图拉回来 (不打印成"成交", 只对齐存量)。
const RECONCILE_INTERVAL_SECS: u64 = 300;

/// 实盘行情静默期兜底心跳间隔 (035, 竞品优势 #10): quote 流**未断但静默**时也周期性决策,
/// 防网格挂单空窗/重挂被无限期推迟。行情正常时心跳空转冗余 (策略自身幂等), 语义无损。
const QUOTE_HEARTBEAT_SECS: u64 = 30;

/// v4 停机排空超时 (秒): 主循环退出后等在途异步下单结果回灌的上限。
/// 超时未回的按「结果未知」逐笔进登记表 (与传输失败同口径, 收尾提示用户核对)。
const ORDER_DRAIN_TIMEOUT_SECS: u64 = 5;

/// v4 在途下单并发上限默认值 (策略 params `max_inflight_orders` 可覆盖)。
/// 定位是**失控护栏** (防策略 bug 无限产单压垮连接), 不是交易所限流。
const DEFAULT_MAX_INFLIGHT_ORDERS: usize = 16;

/// 审核 F3: 在途满时排队队列的上限 —— 排队只推迟不拒绝, 无上限则失控产单会无界积压,
/// 且陈旧订单会在价格早已移动后才提交 (做市场景比拒单更危险)。超限订单**本地拒单**
/// (确定未发出, 经统一回灌通道以 Rejected ack 告知策略)。
const MAX_QUEUED_ORDERS: usize = 64;

/// 下单意图留底 (v4): spawn 提交任务前记录, 结果回灌时无论成败都可入账。
#[derive(Debug, Clone)]
struct OrderIntent {
    cid: String,
    pair: String,
    side: OrderSide,
    size: Decimal,
}

/// v4 回灌结果的来源 (决定事件流是否已由提交路径自记、以及往返采样口径)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderResultSource {
    /// 后台任务提交: 发生交易所往返, 事件流由回灌处理器补记。
    Submitted,
    /// 撤单指令同步路径: `place_order` 内部已记事件流。
    CancelSync,
    /// 对齐/护栏本地拒单: `prepare_order` 已记事件流, 未走网络。
    LocalReject,
    /// 排队超限本地拒单 (审核 F3/复审 #3): 不经过 prepare_order 的事件出口,
    /// 由回灌处理器补记 KIND_ORDER_REJECTED (拒单必须进事件流)。
    QueueOverflow,
}

/// 后台提交任务回灌主循环的结果载荷 (`LiveEvent::OrderResult`)。
struct OrderResultMsg {
    intent: OrderIntent,
    /// Ok = ack (含交易所侧拒单); Err = 传输失败 (结果未知)。
    result: CoreResult<OrderAck>,
    /// 提交往返 (µs): 计时在 spawn 任务内, 只覆盖交易所调用
    /// (v4 口径: 不再含对齐/护栏本地开销)。
    latency_us: u64,
    source: OrderResultSource,
}

/// v4 异步下单提交器: 回灌通道 + 在途账本 + 超限排队。
struct LiveSubmitter {
    tx: tokio::sync::mpsc::UnboundedSender<OrderResultMsg>,
    /// cid → 意图 (在途账本; 停机排空超时据此逐笔记「结果未知」)。
    inflight: HashMap<String, OrderIntent>,
    /// 在途上限满时的排队项 (已完成 prepare, 只待提交)。
    queued: VecDeque<(Arc<dyn Exchange>, OrderRequest)>,
    max_inflight: usize,
    /// 停机排空态 (复审 #4): 置真后结果回灌只释放在途名额, **不再**补发排队订单。
    draining: bool,
}

impl LiveSubmitter {
    fn new(tx: tokio::sync::mpsc::UnboundedSender<OrderResultMsg>, max_inflight: usize) -> Self {
        Self { tx, inflight: HashMap::new(), queued: VecDeque::new(), max_inflight, draining: false }
    }

    /// 提交已准备的订单: 有在途名额 → spawn 后台提交; 无名额 → 排队 (结果回灌后 drain);
    /// 排队也满 → 本地拒单回灌 (审核 F3: 失控护栏不允许无界积压)。
    fn enqueue(&mut self, exchange: Arc<dyn Exchange>, req: OrderRequest) {
        if self.inflight.len() >= self.max_inflight {
            if self.queued.len() >= MAX_QUEUED_ORDERS {
                tracing::warn!(
                    target: "engine", cid = %req.client_order_id, cap = MAX_QUEUED_ORDERS,
                    "在途排队已满, 订单未提交 (本地拒单)"
                );
                let ack = OrderAck {
                    exchange_order_id: String::new(),
                    client_order_id: req.client_order_id.clone(),
                    pair: req.pair.clone(),
                    side: req.side,
                    price: req.price.unwrap_or(Decimal::ZERO),
                    size: req.size,
                    filled_size: Decimal::ZERO,
                    status: OrderStatus::Rejected,
                };
                let intent = OrderIntent {
                    cid: ack.client_order_id.clone(),
                    pair: ack.pair.clone(),
                    side: ack.side,
                    size: ack.size,
                };
                let _ = self.tx.send(OrderResultMsg {
                    intent,
                    result: Ok(ack),
                    latency_us: 0,
                    source: OrderResultSource::QueueOverflow,
                });
                return;
            }
            self.queued.push_back((exchange, req));
            return;
        }
        let intent = OrderIntent {
            cid: req.client_order_id.clone(),
            pair: req.pair.clone(),
            side: req.side,
            size: req.size,
        };
        self.inflight.insert(intent.cid.clone(), intent.clone());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let t = std::time::Instant::now();
            // v4: Replace 走原子换单单出口 (仅合约 WS order.modify 实现; 其余默认报错, 不拆两步)
            let result = match req.action {
                ricow_core::OrderAction::Replace => match req.replace.as_ref() {
                    Some(rp) => exchange.replace_order(&req, &rp.cancel_client_order_id).await,
                    None => Err(ricow_core::CoreError::InvalidArgument(
                        "Replace 缺少待撤旧单号".into(),
                    )),
                },
                _ => exchange.place_order(req).await,
            };
            let _ = tx.send(OrderResultMsg {
                intent,
                result,
                latency_us: t.elapsed().as_micros() as u64,
                source: OrderResultSource::Submitted,
            });
        });
    }

    /// 一条结果回灌后: 释放在途名额并 drain 排队 (保持提交管道满载)。
    /// 停机排空态例外 (复审 #4): 只释名额不补发 —— 停机语义 = 不再向交易所提交新订单,
    /// 剩余排队项由排空收尾统一清空留痕。
    fn on_result_arrived(&mut self, cid: &str) {
        self.inflight.remove(cid);
        if self.draining {
            return;
        }
        if let Some((ex, req)) = self.queued.pop_front() {
            self.enqueue(ex, req);
        }
    }
}

/// 实盘双流事件 (行情 / 用户数据流 / 停机信号 / 资金费对账 / 持仓对账 / 静默心跳 / 通知摘要 / 异步下单结果)。
enum LiveEvent {
    Stop(Option<StopRequest>),
    Quote(Option<ricow_core::OrderBookUpdate>),
    /// v4 行情提速: bookTicker 实时顶价帧 (None = 流结束, 降级为仅盘口流, 不停机)。
    BookTick(Option<ricow_core::BookTicker>),
    User(Option<UserEvent>),
    /// v4 主循环异步化: 后台下单结果回灌 (登记/落库/拒单回传/乐观持仓更新统一在此处置)。
    OrderResult(OrderResultMsg),
    /// 资金费增量拉取 (014 FR-003): 不驱动策略 tick, 只对账落库。
    Funding,
    /// 行情健康巡检 (审计 H-4): 行情超过 [`QUOTE_STALE_SECS`] 无帧时 error 告警。
    Watchdog,
    /// 持仓/余额周期性 REST 对账 (审计 中危 #9): 补齐用户流重连窗口内丢失的成交造成的视图漂移。
    Reconcile,
    /// 035 行情静默兜底心跳: 用最后一次 orderbook 调 on_tick, 不虚构行情事实。
    Heartbeat,
    /// 042 通知摘要心跳: 周期向用户推送运行摘要 (IM 心跳/日报)。
    SummaryTick,
}

/// 拉取资金费流水并落库 (014 FR-003): 水位 = db `MAX(funding_time)`(无记录则回溯 `FUNDING_LOOKBACK_MS`)。
///
/// 资金费是**事后对账**, 不参与下单决策 —— 失败只 warn, 绝不中断交易循环。返回新插入条数。
///
/// 审计 中危 #16: 失败上报口径与 `persist_order_ack` / `persist_fill_facts` **对齐** ——
/// `error` 级日志 + `outcome.persist_errors` 计数 + `outcome.last_error`。
/// 原来三处失败都只 `warn` + `return 0`, 结果是**持续失败没有任何升级、用户侧不可见**:
/// 资金费流水静默缺失, 而 PnL 归因(净盈亏/费用)看着照常"成功"。资金费漏记正是"看着盈利、
/// 实际被资金费吃掉"的经典成因, 因此必须让它在 `RunOutcome` 里留痕(退出时可如实报告),
/// 而不是只躺在日志里。
async fn poll_funding_income(
    exchange: &Arc<dyn Exchange>,
    db: &Database,
    strategy_name: &str,
    outcome: &mut RunOutcome,
) -> u64 {
    let start = match db.latest_funding_time().await {
        // 减 1ms 避免与已入库的同一条重复请求 (落库本身幂等, 这里只是省一次往返)
        Ok(Some(t)) => t.saturating_sub(1),
        Ok(None) => Utc::now().timestamp_millis() - FUNDING_LOOKBACK_MS,
        Err(e) => {
            outcome.persist_errors += 1;
            let msg = e.to_string();
            tracing::error!(target: "engine", name = %strategy_name, "资金费水位查询失败: {msg}");
            outcome.last_error = Some(format!("资金费水位查询失败: {msg}"));
            return 0;
        }
    };
    let rows = match exchange.funding_income(start, 1000).await {
        Ok(r) => r,
        Err(e) => {
            outcome.persist_errors += 1;
            let msg = e.to_string();
            tracing::error!(target: "engine", name = %strategy_name, "资金费拉取失败: {msg}");
            outcome.last_error = Some(format!("资金费拉取失败: {msg}"));
            return 0;
        }
    };
    let mut inserted = 0u64;
    for r in &rows {
        match db.insert_funding_fee(strategy_name, r).await {
            Ok(true) => inserted += 1,
            Ok(false) => {}
            Err(e) => {
                outcome.persist_errors += 1;
                let msg = e.to_string();
                tracing::error!(target: "engine", name = %strategy_name, "资金费落库失败: {msg}");
                outcome.last_error = Some(format!("资金费落库失败: {msg}"));
            }
        }
    }
    inserted
}

/// 持仓距强平告警 (014 FR-005): 低于阈值 → `warn`; 交易所未给强平价 → 如实标注"未知"(不猜)。
/// **只提示不动作** —— 自动减仓/平仓不在本职责范围 (风控护栏 004 的边界不加宽)。
fn warn_near_liquidation(
    positions: &[Position],
    strategy_name: &str,
    pair: &str,
    threshold: f64,
    notifier: Option<&Notifier>,
) {
    for p in positions {
        let mark = if p.mark_price > Decimal::ZERO { p.mark_price } else { p.entry_price };
        let side_tag = format!("{:?}", p.side);
        match p.liquidation_price {
            Some(liq) => match crate::live::liquidation_distance(mark, liq, p.side) {
                Some(d) if d < threshold => {
                    tracing::warn!(
                        target: "risk", name = %strategy_name, pair = %pair, side = ?p.side, size = %p.size,
                        liq = %liq, mark = %mark,
                        "接近强平: 距离 {:.2}% (阈值 {:.1}%, 已穿越为负)", d * 100.0, threshold * 100.0
                    );
                    // 003: 出站通知 (同 pair/方向去重, 距离恢复后由下方 clear_liq 复位)
                    if let Some(n) = notifier {
                        n.notify(NotifyEvent::LiqWarn {
                            pair: pair.to_string(),
                            side: side_tag,
                            mark,
                            liq,
                            distance_pct: d,
                            threshold_pct: threshold,
                        });
                    }
                }
                Some(d) => {
                    tracing::debug!(
                        target: "risk", name = %strategy_name, pair = %pair, "距强平 {:.2}%", d * 100.0
                    );
                    // 距离恢复到阈值外 → 复位去重标记, 下次再逼近可再告警
                    if let Some(n) = notifier {
                        n.clear_liq(pair, &side_tag);
                    }
                }
                None => {}
            },
            None => tracing::info!(
                target: "risk", name = %strategy_name, pair = %pair, side = ?p.side,
                "持仓未提供强平价, 距离未知"
            ),
        }
    }
}

/// 停机清理后短暂消费用户流: 把清理期间产生的成交 (兜底平仓) 回写上下文并落库。
///
/// 返回吸干到的**本实例**成交笔数。窗口内无事件即提前结束 (撤单不产生成交, 不会被白等满)。
#[allow(clippy::too_many_arguments)] // 参数聚合重构另行立项(021 只清存量告警, 不改结构)
async fn drain_user_events(
    stream: &mut Pin<Box<dyn Stream<Item = UserEvent> + Send>>,
    ctx: &mut LiveContext,
    strategy: &mut dyn Strategy,
    db: Option<&Database>,
    strategy_name: &str,
    prefix: &str,
    outcome: &mut RunOutcome,
    // 037 P0-B: 会话订单登记表 —— 停机清理窗口内的成交/回报**同样是本次会话的账**,
    // 不喂给它的话, 刚撤的单/刚平的仓会在收尾账目里被误报成"仍挂单"。
    registry: &mut OrderRegistry,
    window: Duration,
    notifier: Option<&Notifier>,
    mode: RunMode,
) -> u64 {
    let deadline = tokio::time::Instant::now() + window;
    let mut n = 0u64;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            break;
        }
        match tokio::time::timeout(remain, stream.next()).await {
            Ok(Some(UserEvent::Fill(fill))) => {
                if !is_owned(&fill.client_order_id, prefix) {
                    continue;
                }
                n += 1;
                // 037 P0-B: 增量口径, 与本笔 `fill_size` 一致
                registry.apply_fill(
                    &fill.client_order_id,
                    fill.fill_size,
                    Utc::now().timestamp_millis(),
                );
                ctx.record_fill(&fill);
                outcome.fills += 1;
                if let Some(db) = db {
                    if let Err(e) = db.insert_fill(strategy_name, &fill).await {
                        outcome.persist_errors += 1;
                        let msg = e.to_string();
                        tracing::error!(target: "engine", name = %strategy_name, "清理成交落库失败: {msg}");
                        outcome.last_error = Some(format!("清理成交落库失败: {msg}"));
                    }
                    // 026 时点②: 订单状态 + PnL 快照 (与成交同批落库)
                    persist_fill_facts(db, outcome, strategy_name, &fill, ctx.pnl(), mode).await;
                }
                if let Some(n) = notifier {
                    n.notify(NotifyEvent::Fill {
                        pair: fill.pair.clone(),
                        side: format!("{:?}", fill.side),
                        price: fill.fill_price,
                        size: fill.fill_size,
                        fee: fill.fee,
                    });
                }
                strategy.on_fill(ctx, fill);
            }
            // 026 时点③: 清理期间的订单状态变化 (撤单/过期) 同样要可见 —— 此前被静默丢弃
            Ok(Some(UserEvent::Order(upd))) => {
                if !is_owned(&upd.client_order_id, prefix) {
                    continue;
                }
                // 037 P0-B: 累计口径, 与 `OrderUpdate.filled_size` 一致
                registry.apply_user_order(
                    &upd.client_order_id,
                    upd.status,
                    upd.filled_size,
                    Utc::now().timestamp_millis(),
                );
                if let Some(db) = db {
                    persist_order_update(db, outcome, strategy_name, &upd, mode).await;
                }
            }
            Ok(None) => break,
            // 窗口用尽 (无更多事件)
            Err(_) => break,
        }
    }
    n
}

/// 定向持仓的可读描述 (日志/快照用)。
fn describe_positions(positions: &[Position]) -> String {
    if positions.is_empty() {
        return "无持仓".to_string();
    }
    positions
        .iter()
        .map(|p| format!("{} {} @{}", p.side, p.size, p.entry_price))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// 时点① 下单回执 → 订单当前状态行 (026 FR-003/T010)。
///
/// `price` / `size` 就是**委托价 / 委托量**: 只有此刻拿得到, 之后各时点不得改写 (见 `upsert_order`)。
fn order_row_of_ack(
    strategy_name: &str,
    ack: &OrderAck,
    mode: RunMode,
    now_ms: i64,
) -> OrderRecord {
    OrderRecord {
        strategy_id: strategy_name.to_string(),
        exchange_order_id: ack.exchange_order_id.clone(),
        client_order_id: ack.client_order_id.clone(),
        pair: ack.pair.clone(),
        side: ack.side.to_string(),
        price: ack.price,
        size: ack.size,
        filled_size: ack.filled_size,
        status: ack.status.to_string(),
        mode: mode.as_str().to_string(),
        created_at: now_ms,
        updated_at: now_ms,
    }
}

/// 时点② 成交回报 → 订单当前状态行 (026 FR-003/T011)。
///
/// **如实登记的局限 (plan P2)**: 成交消息不带委托价/委托量, 交易所原文里的累计成交量与订单状态
/// 在 `Exchange::subscribe_user_events` 就已被丢弃 —— 故此处按本次成交写 `filled`,
/// `filled_size` = 本次成交量。市价单/全额成交正确; **分笔部分成交**会显示为已全成且累计量偏小,
/// 随后由时点③ 的 `OrderUpdate`(带累计量) 纠正。行不存在时(早于本特性下的单 / 重启后)
/// `price`/`size` 只能以成交价/成交量为近似。
fn order_row_of_fill(
    strategy_name: &str,
    fill: &OrderFill,
    mode: RunMode,
    now_ms: i64,
) -> OrderRecord {
    OrderRecord {
        strategy_id: strategy_name.to_string(),
        exchange_order_id: fill.exchange_order_id.clone(),
        client_order_id: fill.client_order_id.clone(),
        pair: fill.pair.clone(),
        side: fill.side.to_string(),
        price: fill.fill_price,
        size: fill.fill_size,
        filled_size: fill.fill_size,
        status: OrderStatus::Filled.to_string(),
        mode: mode.as_str().to_string(),
        created_at: now_ms,
        updated_at: fill.timestamp.timestamp_millis(),
    }
}

/// 时点③ 订单状态变化 → 订单当前状态行 (026 FR-003/T012): 撤单/过期/部分成交此前完全不可见。
///
/// `OrderUpdate` 不带方向/委托价/委托量: `side` 留空(空串 = 未知, upsert 不改写既有行的 `side`),
/// `price` 取成交均价, `size` 取 `filled_size + remaining_size`(该单总量)。
fn order_row_of_update(
    strategy_name: &str,
    upd: &OrderUpdate,
    mode: RunMode,
    now_ms: i64,
) -> OrderRecord {
    OrderRecord {
        strategy_id: strategy_name.to_string(),
        exchange_order_id: upd.exchange_order_id.clone(),
        client_order_id: upd.client_order_id.clone(),
        pair: upd.pair.clone(),
        side: String::new(),
        price: upd.avg_price.unwrap_or(Decimal::ZERO),
        size: upd.filled_size + upd.remaining_size,
        filled_size: upd.filled_size,
        status: upd.status.to_string(),
        mode: mode.as_str().to_string(),
        created_at: now_ms,
        updated_at: upd.timestamp.timestamp_millis(),
    }
}

/// 时点④ 持仓事实 → 净持仓行 (026 FR-003/T013)。
///
/// 净仓 = 多 − 空 (与 `LiveContext::position` 同口径, 空为负); 多空并存时 `entry_price`
/// 取首个非零成本价 (如实近似, 不虚构加权算法)。空切片 = 已平仓 → 落一行 `size = 0`。
fn position_row_of(
    strategy_name: &str,
    pair: &str,
    positions: &[Position],
    mode: RunMode,
    now_ms: i64,
) -> PositionRecord {
    let mut size = Decimal::ZERO;
    let mut entry_price = Decimal::ZERO;
    for p in positions {
        match p.side {
            OrderSide::Buy => size += p.size,
            OrderSide::Sell => size -= p.size,
        }
        if entry_price.is_zero() && !p.entry_price.is_zero() {
            entry_price = p.entry_price;
        }
    }
    PositionRecord {
        strategy_id: strategy_name.to_string(),
        pair: pair.to_string(),
        size,
        entry_price,
        mode: mode.as_str().to_string(),
        updated_at: now_ms,
    }
}

/// 时点① 落库 (T010)。错误处置与 `insert_fill` 逐字同构 (T014):
/// 只计数 + error 日志 + 记 `last_error`, 不上抛、不阻塞、不改执行结果。
async fn persist_order_ack(
    db: &Database,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    ack: &OrderAck,
    mode: RunMode,
) {
    let rec = order_row_of_ack(strategy_name, ack, mode, Utc::now().timestamp_millis());
    if let Err(e) = db.upsert_order(&rec).await {
        outcome.persist_errors += 1;
        let msg = e.to_string();
        tracing::error!(target: "engine", name = %strategy_name, "下单落库失败: {msg}");
        outcome.last_error = Some(format!("下单落库失败: {msg}"));
    }
}

/// 时点② 落库 (T011): 订单状态 + PnL 快照 (取 `ctx.pnl()`, **同源不重算**)。
async fn persist_fill_facts(
    db: &Database,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    fill: &OrderFill,
    pnl: &PnlTracker,
    mode: RunMode,
) {
    let now_ms = Utc::now().timestamp_millis();
    let rec = order_row_of_fill(strategy_name, fill, mode, now_ms);
    if let Err(e) = db.upsert_order(&rec).await {
        outcome.persist_errors += 1;
        let msg = e.to_string();
        tracing::error!(target: "engine", name = %strategy_name, "成交订单落库失败: {msg}");
        outcome.last_error = Some(format!("成交订单落库失败: {msg}"));
    }
    let snap = PnlSnapshotRecord {
        strategy_id: strategy_name.to_string(),
        timestamp: now_ms,
        realized_pnl: pnl.realized_pnl(),
        fees: pnl.total_fees(),
        net_pnl: pnl.net_pnl(),
        trade_count: pnl.trade_count() as i64,
    };
    if let Err(e) = db.insert_pnl_snapshot(&snap).await {
        outcome.persist_errors += 1;
        let msg = e.to_string();
        tracing::error!(target: "engine", name = %strategy_name, "盈亏快照落库失败: {msg}");
        outcome.last_error = Some(format!("盈亏快照落库失败: {msg}"));
    }
}

/// 时点③ 落库 (T012)。
async fn persist_order_update(
    db: &Database,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    upd: &OrderUpdate,
    mode: RunMode,
) {
    let rec = order_row_of_update(strategy_name, upd, mode, Utc::now().timestamp_millis());
    if let Err(e) = db.upsert_order(&rec).await {
        outcome.persist_errors += 1;
        let msg = e.to_string();
        tracing::error!(target: "engine", name = %strategy_name, "订单状态落库失败: {msg}");
        outcome.last_error = Some(format!("订单状态落库失败: {msg}"));
    }
}

/// 时点④ 落库 (T013)。
async fn persist_position(
    db: &Database,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    pair: &str,
    positions: &[Position],
    mode: RunMode,
) {
    let rec = position_row_of(strategy_name, pair, positions, mode, Utc::now().timestamp_millis());
    if let Err(e) = db.upsert_position(&rec).await {
        outcome.persist_errors += 1;
        let msg = e.to_string();
        tracing::error!(target: "engine", name = %strategy_name, "持仓落库失败: {msg}");
        outcome.last_error = Some(format!("持仓落库失败: {msg}"));
    }
}

/// 034 事件驱动决策 (dry-run): 下单出口 (on_tick 与 on_fill 返回的订单共用)。
/// 只提交 + 落库 + **收集**拒单回传, **不** drain 撮合成交 —— 调用方在合适时点 drain 并派发。
///
/// v4 接口对齐: `on_order_update` 不再同步回调, 返回的 updates 由调用方**延迟一拍**回灌
/// (与实盘异步提交时序一致: 策略在下一拍才看到 ack, 而非产单当拍)。
async fn submit_orders_dry(
    ctx: &mut DryRunContext,
    orders: Vec<OrderRequest>,
    outcome: &mut RunOutcome,
    db: Option<&Database>,
    strategy_name: &str,
) -> Vec<OrderUpdate> {
    let mut updates = Vec::new();
    for req in orders {
        outcome.orders_submitted += 1;
        match ctx.place_order(req) {
            Ok(ack) if ack.status == OrderStatus::Rejected => {
                // 风控/参数对齐拒单: 与"下单失败"区分计数 (策略循环不中断)
                // 026 时点① 只记**已提交**的单 —— 拒单未到交易所, 不产生订单行
                outcome.rejections += 1;
                // 审计 #3: 拒单回传给策略 (v4: 经队列延迟一拍, 见 run_dry_run)。
                updates.push(ack.to_update(Utc::now()));
            }
            Ok(ack) => {
                if ack.status == OrderStatus::Cancelled {
                    updates.push(ack.to_update(Utc::now()));
                }
                if let Some(db) = db {
                    persist_order_ack(db, outcome, strategy_name, &ack, RunMode::DryRun).await;
                }
            }
            Err(e) => {
                // 下单失败如实记录并计数 (不再静默吞掉)
                outcome.order_errors += 1;
                let msg = e.to_string();
                tracing::error!(target: "engine", name = %strategy_name, "下单失败: {msg}");
                outcome.last_error = Some(format!("下单失败: {msg}"));
            }
        }
    }
    updates
}

/// 034 事件驱动决策 (dry-run): 单笔成交的完整处置 + on_fill 后续订单的有界递归。
///
/// 手工 Box 装箱以支持 async 递归: on_fill 返回的订单立即提交, 其即时成交在同一
/// 事件内继续派发 (深度上限 [`crate::backtest_runner::MAX_FILL_DECISION_DEPTH`],
/// 防"成交即市价反手"病态策略无限递归); on_fill 返回空 = 旧行为, 零递归。
#[allow(clippy::too_many_arguments)]
fn handle_dry_fill<'a>(
    ctx: &'a mut DryRunContext,
    strategy: &'a mut dyn Strategy,
    fill: OrderFill,
    depth: u32,
    outcome: &'a mut RunOutcome,
    db: Option<&'a Database>,
    notifier: Option<&'a Notifier>,
    strategy_name: &'a str,
    pair: &'a str,
    // v4: 拒单回传进队列延迟一拍 (与 run_dry_run 主循环同一时序口径)。
    pending_updates: &'a mut Vec<OrderUpdate>,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        if depth > crate::backtest_runner::MAX_FILL_DECISION_DEPTH {
            tracing::warn!(
                target: "engine",
                depth,
                name = %strategy_name,
                "on_fill 递归决策深度超限, 停止派发 (疑似'成交即反手'病态逻辑)"
            );
            return;
        }
        outcome.fills += 1;
        if let Some(db) = db {
            if let Err(e) = db.insert_fill(strategy_name, &fill).await {
                outcome.persist_errors += 1;
                let msg = e.to_string();
                tracing::error!(target: "engine", name = %strategy_name, "成交落库失败: {msg}");
                outcome.last_error = Some(format!("成交落库失败: {msg}"));
            }
            // 026 时点②: 订单状态 + PnL 快照 (与成交同批落库)
            persist_fill_facts(db, outcome, strategy_name, &fill, ctx.pnl(), RunMode::DryRun).await;
        }
        if let Some(n) = notifier {
            n.notify(NotifyEvent::Fill {
                pair: fill.pair.clone(),
                side: format!("{:?}", fill.side),
                price: fill.fill_price,
                size: fill.fill_size,
                fee: fill.fee,
            });
        }
        let follow_ups = strategy.on_fill(ctx, fill);
        // 030 断点续接: 成交后立即持久化策略状态(关机/中止后重启可继续)。
        if let Some(db) = db {
            for (k, v) in strategy.state_snapshot() {
                if let Err(e) = db.strategy_state_set(strategy_name, &k, &v).await {
                    outcome.persist_errors += 1;
                    tracing::error!(target: "engine", key = %k, "策略状态落库失败: {e}");
                }
            }
        }
        // 026 时点④: dry run 的持仓事实 = 虚拟持仓 (None = 已平 → 落 size 0)
        if let Some(db) = db {
            persist_position(
                db,
                outcome,
                strategy_name,
                pair,
                ctx.position(pair).as_slice(),
                RunMode::DryRun,
            )
            .await;
        }
        if follow_ups.is_empty() {
            return;
        }
        pending_updates.extend(submit_orders_dry(ctx, follow_ups, outcome, db, strategy_name).await);
        let next_fills = ctx.drain_fills();
        for f in next_fills {
            handle_dry_fill(
                ctx,
                strategy,
                f,
                depth + 1,
                outcome,
                db,
                notifier,
                strategy_name,
                pair,
                pending_updates,
            )
            .await;
        }
    })
}

/// 035 实盘决策 tick 的共用出口 (Quote 与 Heartbeat 共用, FR-002):
/// on_tick 产单 → v4 异步提交 (结果经 `LiveEvent::OrderResult` 回灌统一处置)。
#[allow(clippy::too_many_arguments)] // 与 handle_order_result 同形态, 参数聚合另行立项
async fn live_decision_tick(
    ctx: &mut LiveContext,
    strategy: &mut dyn Strategy,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    notifier: Option<&Notifier>,
    // 042: 停摆通知阈值 (`notify_stall_bars`); 策略 `stat_stall_bars` ≥ 阈值时派发一次 stall 通知
    notify_stall_bars: u64,
    // 037 P0-B: 会话内订单登记 (旁路观测, 与交易路径同出口推进)。
    registry: &mut OrderRegistry,
    // v4: 异步提交器 (回灌通道 + 在途账本)。
    submitter: &mut LiveSubmitter,
) {
    let orders = strategy.on_tick(ctx);
    // 042: 策略停机/停摆状态量通知 (notify_once 去重, 每 tick 重复调用安全)
    if let Some(n) = notifier {
        if strategy.halted() {
            n.notify(NotifyEvent::Halted { detail: "策略运行期置停机标记".into() });
        }
        if let Some(bars) = strategy.stall_bars() {
            if bars >= notify_stall_bars {
                n.notify(NotifyEvent::Stall { bars, threshold: notify_stall_bars });
            }
        }
    }
    submit_orders_live(ctx, orders, outcome, strategy_name, registry, submitter);
}

/// v4 实盘下单提交出口 (on_tick 与 on_fill 产单共用):
/// - 撤单指令 (`CancelPending`) 保持**同步**路径 —— 归属撤单 (`cancel_owned_orders`
///   只撤本实例前缀单, 禁用 cancelAll, v4 拍板); 结果仍经 `OrderResult` 通道统一登记。
/// - 其余订单: `prepare_order` (cid 打戳/对齐/护栏, 无网络) → spawn 后台提交。
///   主循环不再被下单往返阻塞 —— 慢下单期间 ticks 照常推进 (量化验收项)。
fn submit_orders_live(
    ctx: &mut LiveContext,
    orders: Vec<OrderRequest>,
    outcome: &mut RunOutcome,
    strategy_name: &str,
    registry: &mut OrderRegistry,
    submitter: &mut LiveSubmitter,
) {
    for req in orders {
        outcome.orders_submitted += 1;
        let now_ms = Utc::now().timestamp_millis();
        if req.action == OrderAction::CancelPending {
            // 留底在 place_order 消耗 req 之前取 (传输失败时只有这份能指认"当时想撤什么")。
            let intent = OrderIntent {
                cid: req.client_order_id.clone(),
                pair: req.pair.clone(),
                side: req.side,
                size: req.size,
            };
            let t = std::time::Instant::now();
            let placed = ctx.place_order(req);
            let _ = submitter.tx.send(OrderResultMsg {
                intent,
                result: placed,
                latency_us: t.elapsed().as_micros() as u64,
                source: OrderResultSource::CancelSync,
            });
            continue;
        }
        // 留底在 prepare_order 消耗 req 之前取 (与 037 P0-B 口径一致: 策略侧原始单号)。
        let intent = OrderIntent {
            cid: req.client_order_id.clone(),
            pair: req.pair.clone(),
            side: req.side,
            size: req.size,
        };
        match ctx.prepare_order(req) {
            Prepared::Ready(exchange, req) => submitter.enqueue(exchange, req),
            Prepared::Rejected(ack) => {
                // 对齐/护栏拒单: 无需网络, 但同样延迟一拍经统一通道回灌
                // (与实盘异步时序一致: 策略在 ack 到达前不会看到 on_order_update)。
                let intent = OrderIntent {
                    cid: ack.client_order_id.clone(),
                    pair: ack.pair.clone(),
                    side: ack.side,
                    size: ack.size,
                };
                let _ = submitter.tx.send(OrderResultMsg {
                    intent,
                    result: Ok(ack),
                    latency_us: 0,
                    source: OrderResultSource::LocalReject,
                });
            }
            Prepared::Failed(e) => {
                // 本地配置错误 (未知 exchange 前缀): 与原同步路径 Err 分支同口径 ——
                // 按「结果未知」入账 (保守: 绝不声称"一定没提交")。
                outcome.order_errors += 1;
                let msg = e.to_string();
                registry.record_unknown(
                    &intent.cid,
                    &intent.pair,
                    intent.side,
                    intent.size,
                    &msg,
                    now_ms,
                );
                tracing::error!(
                    target: "engine", name = %strategy_name,
                    "下单失败(结果未知, 请核对交易所): {msg}"
                );
                outcome.last_error = Some(format!("下单失败: {msg}"));
            }
        }
    }
}

/// v4 OrderResult 回灌处置 (主循环与停机排空共用): 登记 → 计数 → 落库 → 拒单回传 →
/// ack 即时成交乐观更新本地持仓 (替代旧同步 `refresh_positions`; 用户流与周期 Reconcile 仍是权威)。
#[allow(clippy::too_many_arguments)] // 与 live_decision_tick 同形态, 参数聚合另行立项
async fn handle_order_result(
    msg: OrderResultMsg,
    ctx: &mut LiveContext,
    strategy: &mut dyn Strategy,
    outcome: &mut RunOutcome,
    db: Option<&Database>,
    strategy_name: &str,
    mode: RunMode,
    exchange: &Arc<dyn Exchange>,
    market: &Market,
    pair: &str,
    is_futures: bool,
    hedge: bool,
    liq_warn_threshold: f64,
    notifier: Option<&Notifier>,
    registry: &mut OrderRegistry,
    order_latency_us: &mut Vec<u64>,
    submitter: &mut LiveSubmitter,
) {
    let now_ms = Utc::now().timestamp_millis();
    // 先释放在途名额并 drain 排队 (提交管道保持满载)。
    submitter.on_result_arrived(&msg.intent.cid);
    // 038 P1-F 口径变更 (v4): 统计**真实走交易所**的往返 (下单 + 归属撤单); 本地拒单无网络不计样本。
    if !matches!(msg.source, OrderResultSource::LocalReject | OrderResultSource::QueueOverflow) {
        order_latency_us.push(msg.latency_us);
    }
    if msg.source == OrderResultSource::Submitted {
        // 异步路径绕过了 `place_order`, 事件流在此补记 (与同步路径逐字同口径)。
        match &msg.result {
            Ok(ack) => ctx.emit_order_placed(ack),
            Err(e) => ctx.emit_submit_failed(&format!("下单请求失败: {e}")),
        }
    }
    match msg.result {
        Ok(ack) => {
            if ack.client_order_id.is_empty() && ack.status == OrderStatus::Cancelled {
                // 撤单指令 (OrderAction::CancelPending): 语义 = 撤销本实例**全部**挂单,
                // 但不回传单号 → 登记表整体归零, 免得收尾把它们误报成"仍在挂单"。
                let n = registry.mark_all_canceled(now_ms);
                if n > 0 {
                    tracing::info!(
                        target: "engine", name = %strategy_name,
                        "撤单指令: 登记表中 {} 笔在途订单标记为已撤", n
                    );
                }
            } else if registry.record_ack(&ack, now_ms) == Some(RecordVerdict::DuplicateLive) {
                tracing::warn!(
                    target: "engine", name = %strategy_name,
                    client_order_id = %ack.client_order_id,
                    "重复单号: 该单号仍有未了结订单时被再次提交 (策略侧 bug 信号)"
                );
            }
            if ack.status == OrderStatus::Rejected {
                outcome.rejections += 1;
                // 复审 #3: 排队超限拒单不经过 prepare_order 的事件出口, 在此补记
                // KIND_ORDER_REJECTED —— 拒单必须进事件流 (与对齐/护栏拒单同口径)。
                if msg.source == OrderResultSource::QueueOverflow {
                    ctx.emit_order_rejected(
                        &ack.pair,
                        ack.side,
                        ack.size,
                        "排队超限 (在途与排队均满), 订单未提交",
                    );
                }
                strategy.on_order_update(ctx, ack.to_update(Utc::now()));
            } else {
                // 026 时点①: 委托价/委托量在提交时落库
                if ack.status == OrderStatus::Cancelled {
                    strategy.on_order_update(ctx, ack.to_update(Utc::now()));
                }
                if let Some(db) = db {
                    persist_order_ack(db, outcome, strategy_name, &ack, mode).await;
                }
                if ack.filled_size > Decimal::ZERO {
                    // 下单即有成交 → 立刻对齐本地快照 (016 FR-B): v4 改为**乐观推进**
                    // (旧同步 REST 刷新阻塞主循环, 是本次改造要消灭的瓶颈)。
                    // hedge / 现货: ack 推导不出两侧仓与现金腿 → 回退 REST 刷新 (低频路径, 保正确)。
                    let optimistic = if is_futures && !hedge {
                        ctx.apply_ack_fill(&ack.pair, ack.side, ack.filled_size, ack.price)
                    } else {
                        None
                    };
                    match optimistic {
                        Some(positions) => {
                            if let Some(db) = db {
                                persist_position(
                                    db, outcome, strategy_name, pair, &positions, mode,
                                )
                                .await;
                            }
                        }
                        None => {
                            let refreshed = refresh_positions(
                                exchange,
                                market,
                                pair,
                                ctx,
                                is_futures,
                                strategy_name,
                                liq_warn_threshold,
                                notifier,
                            )
                            .await;
                            // 026 时点④: 只落**查到的事实**; None = 查询失败 → 不落库
                            if let (Some(db), Some(positions)) = (db, refreshed) {
                                persist_position(
                                    db,
                                    outcome,
                                    strategy_name,
                                    pair,
                                    &positions,
                                    mode,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }
        Err(e) => {
            outcome.order_errors += 1;
            let emsg = e.to_string();
            let intent = &msg.intent;
            if matches!(e, CoreError::InvalidArgument(_)) {
                // 审核 F6: 本地能力/参数拒绝 = **确定未发出** (交易所侧不可能有这张单) ——
                // 不记「结果未知」、不提示核对交易所 (旧单未被撤的事实也不该被幻影未知掩盖)。
                tracing::error!(target: "engine", name = %strategy_name, "下单未提交(本地拒绝): {emsg}");
                outcome.last_error = Some(format!("下单未提交: {emsg}"));
            } else {
                // 037 P0-B: 传输层失败 = **结果未知** —— 交易所可能已收到并挂单。
                // 如实登记并在收尾提示用户核对 (此前这里是静默的, 只能靠运气)。
                registry.record_unknown(
                    &intent.cid,
                    &intent.pair,
                    intent.side,
                    intent.size,
                    &emsg,
                    now_ms,
                );
                tracing::error!(
                    target: "engine", name = %strategy_name,
                    "下单失败(结果未知, 请核对交易所): {emsg}"
                );
                outcome.last_error = Some(format!("下单失败: {emsg}"));
            }
        }
    }
}

/// 成交后刷新持仓: 合约走定向持仓覆盖; 现货走 base 可用余额包装 (空余额 = 清仓, 不留陈旧仓)。
///
/// 返回**已写入上下文的持仓事实**: `Some(空切片)` = 确实无仓(已平), `None` = 查询失败
/// (无法确定, 调用方据此**不落库**, 绝不把"查不到"写成本地"已平仓")。
#[allow(clippy::too_many_arguments)] // 参数聚合重构另行立项(021 只清存量告警, 不改结构)
async fn refresh_positions(
    exchange: &Arc<dyn Exchange>,
    market: &Market,
    pair: &str,
    ctx: &LiveContext,
    is_futures: bool,
    strategy_name: &str,
    liq_warn_threshold: f64,
    notifier: Option<&Notifier>,
) -> Option<Vec<Position>> {
    if is_futures {
        match exchange.get_positions_directional(pair).await {
            Ok(ps) => {
                warn_near_liquidation(&ps, strategy_name, pair, liq_warn_threshold, notifier);
                ctx.set_positions(pair, &ps);
                Some(ps)
            }
            Err(e) => {
                tracing::warn!(target: "engine", pair = %pair, "成交后刷新合约持仓失败: {e}");
                None
            }
        }
    } else {
        let positions: Vec<Position> =
            spot_position_of(exchange, market, pair).await.into_iter().collect();
        ctx.set_positions(pair, &positions);
        // 现货: **现金与持仓都要刷** —— 策略按 `equity = 现金 + 持仓价值` 定目标比例,
        // 只刷持仓不刷现金会让它以为"只有币没有钱"(现金停在启动快照), 从而每 tick 再卖一半,
        // 几何级数把持仓卖光 (2026-09-13 demo 实测: 2.016 ETH 被 1.0079→0.5039→0.252→… 清空,
        // 而策略意图只是卖一半回到 50%)。合约侧现金在钱包/保证金模型里, 不走这条。
        for asset in [market.base_asset.clone(), market.quote_asset.clone()] {
            match exchange.get_balance(&asset).await {
                Ok(bal) => ctx.update_balance(&asset, bal),
                Err(e) => tracing::warn!(
                    target: "engine", pair = %pair,
                    "成交后刷新现货余额失败 ({asset}): {e}"
                ),
            }
        }
        Some(positions)
    }
}

/// 现货持仓快照: base 资产可用余额包装为多头持仓 (现货无成本价概念, entry/mark 记 0); 空仓 → None。
async fn spot_position_of(
    exchange: &Arc<dyn Exchange>,
    market: &Market,
    pair: &str,
) -> Option<Position> {
    let bal = exchange.get_balance(&market.base_asset).await.ok()?;
    if bal.free <= Decimal::ZERO {
        return None;
    }
    Some(Position {
        pair: pair.to_string(),
        side: OrderSide::Buy,
        size: bal.free,
        entry_price: Decimal::ZERO,
        mark_price: Decimal::ZERO,
        liquidation_price: None,
        unrealized_pnl: Decimal::ZERO,
        leverage: None,
    })
}

/// 一次运行的结果 (供 CLI 输出与实例台账记录)。
#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    pub stop_reason: Option<StopReason>,
    /// 收到的行情 tick 数
    pub ticks: u64,
    /// 策略提交的订单数 (含失败)
    pub orders_submitted: u64,
    /// 下单失败数 (不再静默吞掉, 见 008 T004)
    pub order_errors: u64,
    /// 成交笔数 (含停机清理产生的)
    pub fills: u64,
    /// 被拒订单数 (风控拒单 / 交易所最小数量与名义不足的对齐拒单)
    pub rejections: u64,
    /// 落库失败数 (成交 / 订单 / 持仓 / 盈亏快照)
    pub persist_errors: u64,
    /// 周期对账修正的持仓漂移次数 (审计 中危 #9): 疑似用户流重连窗口内成交未送达,
    /// 视图被 REST 对账拉回。>0 表示本次运行发生过对账修正, 供收尾如实提示。
    pub reconciliation_fixes: u64,
    /// 最近一次错误信息 (如实反映, 不夸大)
    pub last_error: Option<String>,
    /// 策略是否实现了停机清理 (`on_stop`); false 时需提示用户手工处理
    pub on_stop_implemented: bool,
    /// 实盘停机清理结果 (撤单兜底/平仓/残留); Dry Run 无交易所挂单, 恒 None
    pub cleanup: Option<CleanupOutcome>,
    /// 启动接管遗留挂单的结果 (037 P0-A); Dry Run 不执行接管 → 恒 None。
    /// 非 None 时 `canceled` 即"上一轮非正常退出的痕迹"笔数。
    pub orphan: Option<CleanupOutcome>,
    /// 会话内订单登记账目 (037 P0-B): 提交/在途/成交/未知/重复。
    /// 只有走交易所的路径 (demo/live) 才有意义; Dry Run 恒为零值。
    pub oms: OmsCounts,
    /// 下单往返延迟统计 (038 P1-F): P50/P95/P99/最大, 微秒。
    /// 只在走交易所的路径上有样本; Dry Run 与"一次都没下单"的运行恒为 `None`。
    pub order_latency: Option<crate::latency::LatencyStats>,
}

impl Engine {
    pub fn new() -> Self {
        Self
    }

    /// 运行 Dry Run: 行情驱动策略, 虚拟撮合。
    ///
    /// - `db`: 成交落库目标; `None` 时仅内存运行 (不落库)。
    /// - `stop`: 停机信号; `None` 时只在行情流结束或错误时退出。
    pub async fn run_dry_run(
        &self,
        config: StrategyConfig,
        exchange: Arc<dyn Exchange>,
        initial_balance: Balance,
        db: Option<&Database>,
        mut stop: Option<StopSignal>,
        // 运行事件流 (035 / 3.3): `None` = 不记事件(单测/库内调用); 实例运行由 CLI 注入。
        events: Option<Arc<ricow_strategy::events::EventWriter>>,
    ) -> CoreResult<RunOutcome> {
        // 出站通知 (003): 未配 `params.notify_webhook` → None (不打通道)
        let notifier = Notifier::from_config(&config);
        let pair = config.get_str("pair").unwrap_or("ETH").to_string();
        let strategy_name = config.name.clone();
        // 026: dry run 的模式是固定的 —— 不对外暴露 mode 参数 (调用方无从传错), 落库口径由 RunMode 决定
        let mode = RunMode::DryRun;

        let mut ctx = DryRunContext::new(exchange.clone(), config.clone(), initial_balance);
        // 预装 K 线历史见 on_init 之后 —— 须先跑声明阶段收集 need_klines。
        if let Some(w) = events.as_ref() {
            ctx.set_events(w.clone(), mode.as_str());
            emit_run_event(w, events::KIND_STARTED, &strategy_name, mode.as_str(), None);
        }

        let mut strategy = load_strategy(&config)?;
        // 030 断点续接: 把上次会话保存的策略状态注回 (无记录 = 首次运行)。
        if let Some(db) = db {
            match db.strategy_state_all(&strategy_name).await {
                Ok(items) if !items.is_empty() => {
                    tracing::info!(target: "engine", name = %strategy_name, keys = items.len(), "注入已保存的策略状态");
                    strategy.state_restore(items);
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(target: "engine", name = %strategy_name, "读策略状态失败: {e}");
                }
            }
        }
        strategy.on_init(&mut ctx);

        // 按策略声明 (need_klines) 预装 K 线历史 —— 不读任何策略参数名。
        {
            let mut by_tf: std::collections::HashMap<String, (bool, u32)> =
                std::collections::HashMap::new();
            for d in ctx.declarations() {
                let e = by_tf.entry(d.tf.clone()).or_insert((false, 0));
                e.0 |= d.role == "primary";
                e.1 = e.1.max(d.min_bars);
            }
            for (tf, (is_primary, need)) in by_tf {
                match exchange.get_klines(&pair, &tf, need).await {
                    Ok(bars) if !bars.is_empty() => {
                        let tf_ms = ricow_strategy::tf_ms_of(&tf).unwrap_or(3_600_000) as i64;
                        let complete = ricow_strategy::resample_complete(&bars, tf_ms);
                        tracing::info!(target: "engine", tf = %tf, n = complete.len(), "预装 K 线历史");
                        ctx.set_tf_klines(&pair, &tf, complete);
                        if is_primary {
                            ctx.update_klines(&pair, bars);
                        }
                    }
                    Ok(_) => tracing::warn!(target: "engine", tf = %tf, "K 线历史为空"),
                    Err(e) => tracing::warn!(target: "engine", tf = %tf, "取 K 线历史失败: {e}"),
                }
            }
        }

        let mut stream = market::subscribe_orderbook(&exchange, &pair).await?;
        tracing::info!(target: "engine", name = %config.name, pair = %pair, "dry run started");

        let mut outcome = RunOutcome::default();
        // v4 接口对齐: dry-run 的 ack 延迟一拍回灌 (与实盘异步提交时序一致) —— 待回灌队列。
        let mut pending_updates: Vec<OrderUpdate> = Vec::new();

        loop {
            let update = match stop.as_mut() {
                Some(rx) => {
                    tokio::select! {
                        biased;
                        res = rx.changed() => {
                            // 停机信号: 记原因后跳出 (不处理本次行情)
                            outcome.stop_reason = match res {
                                Ok(()) => rx.borrow().as_ref().and_then(|r| r.reason),
                                // 发送端已关闭 = 管理器进程消失
                                Err(_) => Some(StopReason::ManagerGone),
                            };
                            break;
                        }
                        upd = stream.next() => upd,
                    }
                }
                None => stream.next().await,
            };

            let Some(update) = update else { break };

            let ob = market::to_orderbook(update);
            ctx.update_orderbook(&pair, ob);
            outcome.ticks += 1;

            // 030: 用最新价刷新"当前未收盘"K 线 —— 这是实盘侧 ctx:klines 从空到有的来源。
            if let Some(px) = ctx.price(&pair) {
                ctx.tick_kline(&pair, px, chrono::Utc::now().timestamp_millis());
            }

            // v4: 先回灌上一拍的 ack (策略在新决策前看到拒单, 与实盘"OrderResult 先于下一拍决策"一致)。
            for upd in pending_updates.drain(..) {
                strategy.on_order_update(&mut ctx, upd);
            }

            let orders = strategy.on_tick(&mut ctx);
            let updates =
                submit_orders_dry(&mut ctx, orders, &mut outcome, db, &strategy_name).await;
            pending_updates.extend(updates);

            let fills = ctx.drain_fills();
            for fill in fills {
                // 034: 单笔成交完整处置 (含 on_fill 返回订单的立即提交与递归派发)。
                handle_dry_fill(
                    &mut ctx,
                    strategy.as_mut(),
                    fill,
                    0,
                    &mut outcome,
                    db,
                    notifier.as_ref(),
                    &strategy_name,
                    &pair,
                    &mut pending_updates,
                )
                .await;
            }
        }

        // v4: 停机清理前先回灌残留 ack (最后一拍的拒单不丢 —— 策略清理逻辑可能依赖)。
        for upd in pending_updates.drain(..) {
            strategy.on_order_update(&mut ctx, upd);
        }
        // 停机清理: 策略实现了 on_stop 才会调 (是否实现由脚本决定, 引擎不虚构清理行为)
        outcome.on_stop_implemented = strategy.has_on_stop();
        strategy.on_stop(&mut ctx);
        // 030 断点续接: 停机时持久化最终状态(不清仓, 状态留给下次启动)。
        if let Some(db) = db {
            for (k, v) in strategy.state_snapshot() {
                if let Err(e) = db.strategy_state_set(&strategy_name, &k, &v).await {
                    outcome.persist_errors += 1;
                    tracing::error!(target: "engine", key = %k, "策略状态落库失败: {e}");
                }
            }
        }

        // 清理回调产生的成交同样落库 + 回调 (与主循环一致)
        for fill in ctx.drain_fills() {
            outcome.fills += 1;
            if let Some(db) = db {
                if let Err(e) = db.insert_fill(&strategy_name, &fill).await {
                    outcome.persist_errors += 1;
                    let msg = e.to_string();
                    tracing::error!(target: "engine", name = %strategy_name, "清理成交落库失败: {msg}");
                    outcome.last_error = Some(format!("清理成交落库失败: {msg}"));
                }
                // 026 时点②: 订单状态 + PnL 快照 (与成交同批落库)
                persist_fill_facts(db, &mut outcome, &strategy_name, &fill, ctx.pnl(), mode).await;
            }
            if let Some(n) = &notifier {
                n.notify(NotifyEvent::Fill {
                    pair: fill.pair.clone(),
                    side: format!("{:?}", fill.side),
                    price: fill.fill_price,
                    size: fill.fill_size,
                    fee: fill.fee,
                });
            }
            strategy.on_fill(&mut ctx, fill);
            // 026 时点④: 清理后的持仓事实同样是虚拟持仓
            if let Some(db) = db {
                persist_position(
                    db,
                    &mut outcome,
                    &strategy_name,
                    &pair,
                    ctx.position(&pair).as_slice(),
                    mode,
                )
                .await;
            }
        }

        if outcome.stop_reason.is_none() {
            outcome.stop_reason = Some(StopReason::StreamEnded);
        }

        tracing::info!(
            target: "engine", name = %strategy_name,
            reason = %outcome.stop_reason.map(|r| r.to_string()).unwrap_or_default(),
            ticks = outcome.ticks, fills = outcome.fills, errors = outcome.order_errors,
            "dry run stopped"
        );
        if let Some(w) = events.as_ref() {
            emit_run_event(
                w,
                events::KIND_STOPPED,
                &strategy_name,
                mode.as_str(),
                Some(format!(
                    "{} · ticks={} fills={} 下单错误={}",
                    outcome.stop_reason.map(|r| r.to_string()).unwrap_or_default(),
                    outcome.ticks,
                    outcome.fills,
                    outcome.order_errors
                )),
            );
        }
        Ok(outcome)
    }

    /// 运行实盘 (011): 真实账户事实源 + 真实下单/成交 + 停机清理。
    ///
    /// 与 `run_dry_run` 并列 (plan D1): 账户事实源与停机清理语义不同, 不合并到同一条循环。
    /// - `close_all`: 停机清理时是否市价平掉策略持仓;
    /// - 用户数据流断线 = **异常停机** (plan P1; 断线后成交无法回灌, 静默继续会误判仓位);
    /// - 用户流事件只回写成交, **不驱动 tick** (plan P2, 与 Dry Run 的 tick 语义一致)。
    pub async fn run_live(
        &self,
        config: StrategyConfig,
        exchange: Arc<dyn Exchange>,
        db: Option<&Database>,
        stop: Option<StopSignal>,
        close_all: bool,
        // 观测上下文 (035): 运行模式如实标注 + 可选事件流; 两者都由 CLI 装配。
        telemetry: RunTelemetry,
    ) -> CoreResult<RunOutcome> {
        let RunTelemetry { mode, events } = telemetry;
        let pair = config.get_str("pair").unwrap_or("ETHUSDT").to_string();
        let strategy_name = config.name.clone();

        // ① 启动装配: 交易所过滤器 (下单参数对齐依据) —— 拉不到即拒绝启动, 不做无过滤器的盲下单
        let markets = exchange.get_markets().await.map_err(|e| {
            CoreError::Exchange(format!("实盘启动失败: 拉取交易所过滤器 (exchangeInfo) 失败: {e}"))
        })?;
        let market =
            markets.iter().find(|m| m.symbol.eq_ignore_ascii_case(&pair)).cloned().ok_or_else(
                || {
                    CoreError::InvalidArgument(format!(
                        "实盘启动失败: 交易所列表未含交易对 {pair} (无法确定下单过滤器)"
                    ))
                },
            )?;

        // ①' 交易所环境注入: `fee_side`/`min_notional` 是回测配置项, 实盘以交易所实际值为准
        // (exchangeInfo 过滤器 + 实际费率); 费率查询失败 = WARN + 保留配置声明值, 不阻断启动。
        let mut config = config;
        let fee = match exchange.get_trade_fee(&pair).await {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!(
                    target: "engine", name = %strategy_name, pair = %pair,
                    "查询交易所费率失败, fee_side 保留回测配置声明值: {e}"
                );
                None
            }
        };
        for note in crate::live::apply_exchange_env(&mut config, &market, fee) {
            tracing::info!(target: "engine", name = %strategy_name, "实盘交易所环境: {note}");
        }

        let rt = tokio::runtime::Handle::current();
        let mut ctx = LiveContext::new(exchange.clone(), config.clone(), rt);
        // 预装 K 线历史见 on_init 之后 —— 须先跑声明阶段收集 need_klines。
        if let Some(w) = events.as_ref() {
            ctx.set_events(w.clone(), mode.as_str());
            emit_run_event(
                w,
                events::KIND_STARTED,
                &strategy_name,
                mode.as_str(),
                Some(format!("pair={pair} close_all={close_all}")),
            );
        }

        ctx.set_markets(&markets);
        let prefix = ctx.order_prefix().to_string();

        // 市场分派 (012): 合约需定向持仓与合约语义的平仓参数
        let is_futures = config.market.eq_ignore_ascii_case("futures");
        let hedge = is_futures && config.position_mode.eq_ignore_ascii_case("hedge");
        // 强平距离告警阈值 (014 FR-005): params `liq_warn_pct`, 默认 15% (只提示不动作)
        let liq_warn_threshold = config.get_f64("liq_warn_pct").unwrap_or(15.0) / 100.0;
        // 出站通知 (003): 未配 `params.notify_webhook` → None (完全不打通道, 保守默认)
        let notifier = Notifier::from_config(&config);
        if notifier.is_some() {
            tracing::info!(target: "notify", name = %strategy_name, "通知已启用 (成交/接近强平/停机残留)");
        }

        // ② 账户快照 (真实事实源; 不生成虚拟资金)
        //    现货: base/quote 余额 + base 可用余额包装为多头持仓
        //    合约: 报价资产可用余额 + 定向持仓(one-way 一条 / hedge 两侧)
        // 026: 结果台账提前声明 —— 账户快照 (时点④ 起始持仓) 也要落库
        let mut outcome = RunOutcome::default();
        let base_asset = market.base_asset.clone();
        let quote_asset = market.quote_asset.clone();
        let quote_free = match exchange.get_balance(&quote_asset).await {
            Ok(b) => {
                ctx.update_balance(&quote_asset, b.clone());
                Some(b.free)
            }
            Err(e) => {
                tracing::warn!(target: "engine", name = %strategy_name, "启动读取 {quote_asset} 余额失败: {e}");
                None
            }
        };
        let position_desc = if is_futures {
            match exchange.get_positions_directional(&pair).await {
                Ok(positions) => {
                    let desc = describe_positions(&positions);
                    warn_near_liquidation(
                        &positions,
                        &strategy_name,
                        &pair,
                        liq_warn_threshold,
                        notifier.as_ref(),
                    );
                    ctx.set_positions(&pair, &positions);
                    // 026 时点④: 启动快照即当前真实持仓 (查询失败分支不落库 —— 不把"查不到"写成"已平仓")
                    if let Some(db) = db {
                        persist_position(db, &mut outcome, &strategy_name, &pair, &positions, mode)
                            .await;
                    }
                    desc
                }
                Err(e) => {
                    tracing::warn!(target: "engine", name = %strategy_name, "启动读取合约持仓失败: {e}");
                    "查询失败".to_string()
                }
            }
        } else {
            match exchange.get_balance(&base_asset).await {
                Ok(b) => {
                    ctx.update_balance(&base_asset, b.clone());
                    let positions: Vec<Position> =
                        spot_position_of(&exchange, &market, &pair).await.into_iter().collect();
                    let desc = describe_positions(&positions);
                    ctx.set_positions(&pair, &positions);
                    // 026 时点④: 现货起始持仓 (空 = 确实无仓)
                    if let Some(db) = db {
                        persist_position(db, &mut outcome, &strategy_name, &pair, &positions, mode)
                            .await;
                    }
                    desc
                }
                Err(e) => {
                    tracing::warn!(target: "engine", name = %strategy_name, "启动读取 {base_asset} 余额失败: {e}");
                    "查询失败".to_string()
                }
            }
        };
        tracing::info!(
            target: "engine", name = %strategy_name, pair = %pair, market = %config.market,
            quote = %format_args!("{quote_asset} {}", quote_free.map(|d| d.to_string()).unwrap_or_else(|| "?".into())),
            position = %position_desc,
            "实盘账户快照"
        );
        // ②b 启动接管遗留挂单 (037 P0-A / FR-1) —— 取代此前的"只 warn 不处置"。
        //
        // 为什么必须处置: 本实例归属(`clientOrderId` 带 `<策略名>-` 前缀)的挂单在**启动时**
        // 存在, 只可能来自"上一次运行非正常退出"(崩溃/强杀/断电 —— 正常停机走 ④ 会撤尽)。
        // 若不撤就继续, 策略 `on_init` 很可能对同一价位再下一张同样的单 → 敞口翻倍。
        //
        // 口径: 撤销归属单 / 非归属单只上报 / 复查残留; **live 残留或无法枚举 → 拒绝启动**
        // (与时钟预检同口径: 安全前置不成立时不进实盘), demo 只警告继续。
        {
            let mut orphan = CleanupOutcome::default();
            // `enumeration_ok`: 能否确认"有哪些挂单"。查不到就无法建立安全前置。
            let mut enumeration_ok = true;
            match exchange.get_open_orders(&pair).await {
                Ok(orders) if !orders.is_empty() => {
                    let (owned, foreign) = split_owned(&orders, &prefix);
                    for o in &foreign {
                        tracing::warn!(
                            target: "engine", name = %strategy_name,
                            "启动时发现非本实例挂单 (只上报, 不撤): {} size={} side={}",
                            o.client_order_id, o.size, o.side
                        );
                    }
                    if !owned.is_empty() {
                        tracing::warn!(
                            target: "engine", name = %strategy_name,
                            total = orders.len(), owned = owned.len(),
                            "启动接管: 发现上一轮遗留的本实例挂单, 逐个撤销"
                        );
                    }
                    for o in &owned {
                        let res = exchange
                            .cancel_order(&pair, &o.client_order_id)
                            .await
                            .map_err(|e| e.to_string());
                        let reason = match &res {
                            Ok(()) => "启动接管: 撤销上一轮遗留挂单".to_string(),
                            Err(e) => format!("启动接管撤单失败: {e}"),
                        };
                        orphan.record_cancel(&o.client_order_id, res);
                        if let Some(w) = events.as_ref() {
                            let mut ev = events::RunEvent::new(
                                events::KIND_ORPHAN_CANCELED,
                                &strategy_name,
                                mode.as_str(),
                                Utc::now().timestamp_millis(),
                            );
                            ev.pair = Some(pair.clone());
                            ev.side = Some(format!("{:?}", o.side));
                            ev.size = Some(o.size.to_string());
                            ev.client_order_id = Some(o.client_order_id.clone());
                            ev.reason = Some(reason);
                            w.emit(&ev);
                        }
                    }
                    // 复查 (与停机清理同口径: 查询失败如实记录, 绝不声称"已清干净")
                    match exchange.get_open_orders(&pair).await {
                        Ok(after) => orphan.residual = residual_owned(&after, &prefix),
                        Err(e) => {
                            enumeration_ok = false;
                            orphan.cancel_failed.push(("<启动复查挂单失败>".into(), e.to_string()));
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    enumeration_ok = false;
                    orphan.cancel_failed.push(("<启动查询挂单失败>".into(), e.to_string()));
                    tracing::warn!(target: "engine", name = %strategy_name, "启动查询挂单失败: {e}");
                }
            }
            // 安全前置不成立 → 拒绝启动 (仅 live; demo 只警告继续)
            if must_refuse_start(matches!(mode, RunMode::Live), &orphan.residual, enumeration_ok) {
                if enumeration_ok {
                    return Err(CoreError::Exchange(orphan_refuse_message(
                        &strategy_name,
                        &pair,
                        &orphan.residual,
                    )));
                }
                let err = orphan
                    .cancel_failed
                    .first()
                    .map(|(_, e)| e.clone())
                    .unwrap_or_else(|| "未知原因".into());
                return Err(CoreError::Exchange(orphan_query_refuse_message(
                    &strategy_name,
                    &pair,
                    &err,
                )));
            }
            if !orphan.canceled.is_empty() || !orphan.cancel_failed.is_empty() {
                tracing::info!(
                    target: "engine", name = %strategy_name,
                    canceled = orphan.canceled.len(), failed = orphan.cancel_failed.len(),
                    residual = orphan.residual.len(), "启动接管完成"
                );
            }
            if orphan.has_residual() {
                tracing::error!(
                    target: "engine", name = %strategy_name,
                    residual = orphan.residual.len(),
                    "启动接管后仍有本实例残留挂单 (非 live 模式: 已按警告继续, 实盘会拒绝启动)"
                );
            }
            outcome.orphan = Some(orphan);
        }

        // ③ 策略与双流 (行情 + 用户数据流)
        let mut strategy = load_strategy(&config)?;
        // 030 断点续接: 把上次会话保存的策略状态注回 (无记录 = 首次运行)。
        if let Some(db) = db {
            match db.strategy_state_all(&strategy_name).await {
                Ok(items) if !items.is_empty() => {
                    tracing::info!(target: "engine", name = %strategy_name, keys = items.len(), "注入已保存的策略状态");
                    strategy.state_restore(items);
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(target: "engine", name = %strategy_name, "读策略状态失败: {e}");
                }
            }
        }
        strategy.on_init(&mut ctx);

        // 按策略声明 (need_klines) 预装 K 线历史 —— 不读任何策略参数名。
        {
            let mut by_tf: std::collections::HashMap<String, (bool, u32)> =
                std::collections::HashMap::new();
            for d in ctx.declarations() {
                let e = by_tf.entry(d.tf.clone()).or_insert((false, 0));
                e.0 |= d.role == "primary";
                e.1 = e.1.max(d.min_bars);
            }
            for (tf, (is_primary, need)) in by_tf {
                match exchange.get_klines(&pair, &tf, need).await {
                    Ok(bars) if !bars.is_empty() => {
                        let tf_ms = ricow_strategy::tf_ms_of(&tf).unwrap_or(3_600_000) as i64;
                        let complete = ricow_strategy::resample_complete(&bars, tf_ms);
                        tracing::info!(target: "engine", tf = %tf, n = complete.len(), "预装 K 线历史");
                        ctx.set_tf_klines(&pair, &tf, complete);
                        if is_primary {
                            ctx.update_klines(&pair, bars);
                        }
                    }
                    Ok(_) => tracing::warn!(target: "engine", tf = %tf, "K 线历史为空"),
                    Err(e) => tracing::warn!(target: "engine", tf = %tf, "取 K 线历史失败: {e}"),
                }
            }
        }

        let mut quote_stream = market::subscribe_orderbook(&exchange, &pair).await?;
        // v4 coalesce: 流重泵入本地通道 —— 处理一帧后 `try_recv` 排空已到达的陈旧帧,
        // 决策永远基于最新盘口 (select! 直接持流时无法非阻塞排水)。
        let (qtx, mut qrx) = tokio::sync::mpsc::channel::<ricow_core::OrderBookUpdate>(256);
        tokio::spawn(async move {
            while let Some(u) = quote_stream.next().await {
                if qtx.send(u).await.is_err() {
                    break;
                }
            }
        });
        // v4 行情提速: bookTicker 实时顶价 (市场不支持/订阅失败 → 只跑盘口流, 不影响正确性)。
        let mut book_rx: Option<tokio::sync::mpsc::Receiver<ricow_core::BookTicker>> =
            match exchange.subscribe_book_ticker(&pair).await {
                Ok(mut s) => {
                    let (btx, brx) = tokio::sync::mpsc::channel::<ricow_core::BookTicker>(256);
                    tokio::spawn(async move {
                        while let Some(b) = s.next().await {
                            if btx.send(b).await.is_err() {
                                break;
                            }
                        }
                    });
                    Some(brx)
                }
                Err(e) => {
                    tracing::debug!(target: "engine", error = %e, "bookTicker 不可用, 沿用盘口流");
                    None
                }
            };
        // #014: 订阅失败退避重试一次 —— 首启常撞瞬时 DNS/代理抖动(约 30s 内自愈),
        // 失败即退是正确的安全行为, 但零重试 + glibc 原文报错让一次抖动变成一次假故障。
        let mut user_stream = match exchange.subscribe_user_events().await {
            Ok(s) => s,
            Err(first) => {
                tracing::warn!(target: "engine", error = %first, "订阅用户数据流失败, 2 秒后重试一次");
                tokio::time::sleep(Duration::from_secs(2)).await;
                exchange.subscribe_user_events().await.map_err(|e| {
                    CoreError::Exchange(format!(
                        "实盘启动失败: 订阅用户数据流失败(已自动重试 1 次, 仍失败): {e} \
                         —— 多为 DNS 解析失败或网络/代理抖动, 可稍后重试; 持续失败请检查网络与代理(README §6)"
                    ))
                })?
            }
        };
        // 资金费补拉 (014 FR-003): 启动先补齐历史, 运行期再按 30 分钟增量拉取
        if is_futures {
            if let Some(db) = db {
                let n = poll_funding_income(&exchange, db, &strategy_name, &mut outcome).await;
                if n > 0 {
                    tracing::info!(target: "engine", name = %strategy_name, inserted = n, "启动补拉资金费流水");
                }
            }
        }
        let mut funding_tick = tokio::time::interval(Duration::from_secs(FUNDING_POLL_SECS));
        funding_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut watchdog_tick = tokio::time::interval(Duration::from_secs(WATCHDOG_INTERVAL_SECS));
        watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 持仓/余额周期对账 (审计 中危 #9): 补齐用户流重连窗口内丢失成交造成的视图漂移。
        // 首拍立即触发一次(`interval` 语义), 正好在启动装配完成后做一次基线对齐。
        let mut reconcile_tick =
            tokio::time::interval(Duration::from_secs(RECONCILE_INTERVAL_SECS));
        reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 行情健康跟踪: 最近一帧的时刻 + 陈旧告警是否已发出 (恢复后重置, 避免告警风暴)
        let mut last_quote_at = std::time::Instant::now();
        let mut quote_stale_reported = false;
        // 周期对账纠正过的漂移次数 (审计 中危 #9): 只累计用于收尾观测, 计入 outcome。
        let mut reconciliation_drift_fixes: u64 = 0;
        // 会话内订单登记 (037 P0-B): 引擎视角的订单生命周期账目。纯内存、无 IO、无 await
        // —— 它是**旁路观测**, 绝不给交易路径增加阻塞面; 任何失败都只如实降级。
        let mut registry = OrderRegistry::new();
        // 下单往返耗时样本 (038 P1-F): 微秒; 只在**走交易所**的路径上有意义 (Dry Run 是虚拟撮合)。
        // 纯内存追加, 无 IO —— 与 registry 同属旁路观测, 不给交易路径增阻塞面。
        let mut order_latency_us: Vec<u64> = Vec::new();
        // v4 观测: 决策端到端样本 (行情帧到达 → on_tick 完成, 微秒)。
        // 与下单往返分列 —— 混在一起会让"提交提速"被决策开销掩盖。
        let mut decision_latency_us: Vec<u64> = Vec::new();
        // v4 主循环异步化: 异步下单提交器 (后台任务结果经 OrderResult 回灌主循环)。
        let (order_tx, mut order_rx) =
            tokio::sync::mpsc::unbounded_channel::<OrderResultMsg>();
        let max_inflight = config
            .get_f64("max_inflight_orders")
            .unwrap_or(DEFAULT_MAX_INFLIGHT_ORDERS as f64)
            .max(1.0) as usize;
        let mut submitter = LiveSubmitter::new(order_tx, max_inflight);
        // 035: 行情静默期兜底心跳 (首拍即触发, 由 orderbook 为空守卫拦下, 见 Heartbeat 分支)
        let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(QUOTE_HEARTBEAT_SECS));
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 042: 通知摘要心跳 (IM 心跳/日报); `notify_heartbeat_secs` 0 = 关闭
        let notify_heartbeat_secs =
            config.get_f64("notify_heartbeat_secs").unwrap_or(86_400.0).max(0.0) as u64;
        let notify_heartbeat_on = notify_heartbeat_secs > 0;
        let mut summary_tick =
            tokio::time::interval(Duration::from_secs(notify_heartbeat_secs.max(1)));
        summary_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 042: 停摆通知阈值 (`notify_stall_bars`, 默认 1440 bars); live_decision_tick 内消费
        let notify_stall_bars =
            config.get_f64("notify_stall_bars").unwrap_or(1440.0).max(0.0) as u64;
        let started_at = std::time::Instant::now();
        tracing::info!(target: "engine", name = %strategy_name, pair = %pair, mode = %mode.label(), "live run started");
        // 042: 启动通知 (未配 webhook 时 no-op)
        if let Some(n) = &notifier {
            n.notify(NotifyEvent::Started { mode: mode.label().to_string(), pair: pair.clone() });
        }

        let mut stop_rx = stop;
        // 停机时是否平仓: 启动参数与停机指令二者取或 (`start --live` 后 `stop --close-all` 也生效)
        let mut close_all_at_stop = close_all;

        loop {
            let ev = match stop_rx.as_mut() {
                Some(rx) => tokio::select! {
                    biased;
                    res = rx.changed() => LiveEvent::Stop(match res {
                        Ok(()) => *rx.borrow(),
                        // 发送端已关闭 = 管理器进程消失 (按无平仓意图处理)
                        Err(_) => Some(StopRequest {
                            reason: Some(StopReason::ManagerGone),
                            close_all: false,
                        }),
                    }),
                    // 042: 摘要心跳优先于行情 —— biased 下行情流 (100ms) 恒就绪会饿死排后的分支
                    _ = summary_tick.tick(), if notify_heartbeat_on => LiveEvent::SummaryTick,
                    upd = qrx.recv() => LiveEvent::Quote(upd),
                    bt = async {
                        match book_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending::<Option<ricow_core::BookTicker>>().await,
                        }
                    } => LiveEvent::BookTick(bt),
                    ev = user_stream.next() => LiveEvent::User(ev),
                    // v4: 异步下单结果回灌 (tx 由主循环持有, recv 不会返回 None)。
                    msg = order_rx.recv() => LiveEvent::OrderResult(msg.expect("下单结果通道不应关闭")),
                    _ = funding_tick.tick() => LiveEvent::Funding,
                    _ = watchdog_tick.tick() => LiveEvent::Watchdog,
                    _ = reconcile_tick.tick() => LiveEvent::Reconcile,
                    _ = heartbeat_tick.tick() => LiveEvent::Heartbeat,
                },
                None => tokio::select! {
                    biased;
                    _ = summary_tick.tick(), if notify_heartbeat_on => LiveEvent::SummaryTick,
                    upd = qrx.recv() => LiveEvent::Quote(upd),
                    bt = async {
                        match book_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending::<Option<ricow_core::BookTicker>>().await,
                        }
                    } => LiveEvent::BookTick(bt),
                    ev = user_stream.next() => LiveEvent::User(ev),
                    msg = order_rx.recv() => LiveEvent::OrderResult(msg.expect("下单结果通道不应关闭")),
                    _ = funding_tick.tick() => LiveEvent::Funding,
                    _ = watchdog_tick.tick() => LiveEvent::Watchdog,
                    _ = reconcile_tick.tick() => LiveEvent::Reconcile,
                    _ = heartbeat_tick.tick() => LiveEvent::Heartbeat,
                },
            };

            match ev {
                LiveEvent::Stop(req) => {
                    match req {
                        Some(r) => {
                            close_all_at_stop |= r.close_all;
                            outcome.stop_reason = Some(r.reason.unwrap_or(StopReason::Requested));
                        }
                        None => outcome.stop_reason = Some(StopReason::Requested),
                    }
                    break;
                }
                LiveEvent::OrderResult(msg) => {
                    // v4: 异步下单结果统一处置 (登记/落库/拒单回传/乐观持仓更新)。
                    handle_order_result(
                        msg,
                        &mut ctx,
                        strategy.as_mut(),
                        &mut outcome,
                        db,
                        &strategy_name,
                        mode,
                        &exchange,
                        &market,
                        &pair,
                        is_futures,
                        hedge,
                        liq_warn_threshold,
                        notifier.as_ref(),
                        &mut registry,
                        &mut order_latency_us,
                        &mut submitter,
                    )
                    .await;
                }
                LiveEvent::Funding => {
                    if is_futures {
                        if let Some(db) = db {
                            let n =
                                poll_funding_income(&exchange, db, &strategy_name, &mut outcome)
                                    .await;
                            if n > 0 {
                                tracing::info!(target: "engine", name = %strategy_name, inserted = n, "资金费流水增量入库");
                            }
                        }
                    }
                }
                LiveEvent::Watchdog => {
                    // 审计 H-4: WS 守护层内部重连对本循环透明, Quote(None) 实际不可达;
                    // 行情超过阈值无帧 = 流已死/半开挂起。error 告警 + 落 last_error 供
                    // 台账/通知可查 (恢复后 info 并重置)。告警不打断策略循环 —— 下单本身
                    // 依赖行情价, 运维收到告警后可人工停机。
                    let stale = last_quote_at.elapsed();
                    if stale >= Duration::from_secs(QUOTE_STALE_SECS) {
                        if !quote_stale_reported {
                            quote_stale_reported = true;
                            let msg = format!(
                                "行情陈旧: 已 {}s 未收到任何盘口帧 (阈值 {}s), 疑似行情流断线/挂起; 策略仍在运行, 请人工核实网络与行情状态",
                                stale.as_secs(),
                                QUOTE_STALE_SECS
                            );
                            tracing::error!(target: "engine", name = %strategy_name, pair = %pair, "{}", msg);
                            outcome.last_error = Some(msg);
                        }
                    } else if quote_stale_reported {
                        quote_stale_reported = false;
                        tracing::info!(target: "engine", name = %strategy_name, pair = %pair, "行情已恢复");
                    }
                }
                LiveEvent::Reconcile => {
                    // 审计 中危 #9: 用户流守护层对主循环透明重连, 重连窗口内的被动成交
                    // 用户流帧会永久丢失 (限价单无 `any_filled` 补偿路径)。每 5 分钟拉一次
                    // REST 持仓/余额, 把漂移的本地视图拉回真实值 —— 不打印成"成交"
                    // (那会污染 PnL/账本), 只对齐**存量**视图, 消除"按错误持仓重复开仓"的风险。
                    let before = ctx.position(&pair).map(|p| p.size);
                    let refreshed = refresh_positions(
                        &exchange,
                        &market,
                        &pair,
                        &ctx,
                        is_futures,
                        &strategy_name,
                        liq_warn_threshold,
                        notifier.as_ref(),
                    )
                    .await;
                    if let Some(ps) = refreshed {
                        let after = ps.first().map(|p| p.size).unwrap_or_default();
                        if let Some(b) = before {
                            if (after - b).abs() > Decimal::ZERO {
                                // 漂移被对账纠正: 存量视图与用户流账本不一致, 说明有成交
                                // 未经由用户流送达 (重连窗口丢失)。warn 留痕, 不改 fills 计数。
                                tracing::warn!(
                                    target: "engine", name = %strategy_name, pair = %pair,
                                    before = %b, after = %after,
                                    "持仓对账修正漂移 (疑似用户流重连窗口内成交未送达)"
                                );
                                reconciliation_drift_fixes += 1;
                            }
                        }
                    }
                }
                LiveEvent::Quote(None) => {
                    outcome.stop_reason = Some(StopReason::StreamEnded);
                    outcome.last_error = Some("行情流中断 (WebSocket 断开)".into());
                    break;
                }
                LiveEvent::Quote(Some(update)) => {
                    // v4: 决策延迟计时起点 = 帧到达主循环 (不含 WS→主循环的通道排队)。
                    let t_frame = std::time::Instant::now();
                    last_quote_at = std::time::Instant::now();
                    quote_stale_reported = false;
                    // v4 coalesce: 先应用本帧, 再 `try_recv` 排空已到达的后续盘口帧 ——
                    // 增量语义**不能丢帧**, 全部合并进盘口后只触发一次决策 (决策永远用最新价)。
                    let mut upd = update;
                    loop {
                        let ob = market::to_orderbook(upd);
                        ctx.update_orderbook(&pair, ob);
                        match qrx.try_recv() {
                            Ok(next) => upd = next,
                            Err(_) => break,
                        }
                    }
                    outcome.ticks += 1;
                    // 030: 用最新价刷新"当前未收盘"K 线 —— 这是实盘侧 ctx:klines 从空到有的来源。
                    if let Some(px) = ctx.price(&pair) {
                        ctx.tick_kline(&pair, px, chrono::Utc::now().timestamp_millis());
                    }

                    // 035: 决策出口与心跳共用 (FR-002); v4: 产单经异步提交器回灌。
                    live_decision_tick(
                        &mut ctx,
                        &mut *strategy,
                        &mut outcome,
                        &strategy_name,
                        notifier.as_ref(),
                        notify_stall_bars,
                        &mut registry,
                        &mut submitter,
                    )
                    .await;
                    decision_latency_us.push(t_frame.elapsed().as_micros() as u64);
                }
                LiveEvent::BookTick(None) => {
                    // bookTicker 流结束 (守护层理论不退出; 真退出只降级, 不停机 —— 盘口流仍是权威)
                    if book_rx.is_some() {
                        tracing::warn!(target: "engine", name = %strategy_name, "bookTicker 流结束, 降级为仅盘口流");
                    }
                    book_rx = None;
                }
                LiveEvent::BookTick(Some(bt)) => {
                    // coalesce: 顶价帧是完整快照语义, 排空陈旧帧只保留最新一帧
                    let mut latest = bt;
                    if let Some(rx) = book_rx.as_mut() {
                        while let Ok(next) = rx.try_recv() {
                            latest = next;
                        }
                    }
                    ctx.set_best_prices(&pair, latest.bid_price, latest.ask_price, latest.event_ms);
                }
                LiveEvent::Heartbeat => {
                    // 035 FR-003: 静默期兜底 —— 用最后一次 orderbook 决策, 不虚构行情事实。
                    // 启动后从未收到 quote (orderbook 为空) 时跳过; 不 tick_kline、不计 ticks。
                    if ctx.price(&pair).is_none() {
                        continue;
                    }
                    tracing::debug!(target: "engine", name = %strategy_name, "行情静默心跳触发决策");
                    live_decision_tick(
                        &mut ctx,
                        &mut *strategy,
                        &mut outcome,
                        &strategy_name,
                        notifier.as_ref(),
                        notify_stall_bars,
                        &mut registry,
                        &mut submitter,
                    )
                    .await;
                }
                LiveEvent::SummaryTick => {
                    // 042: 通知摘要心跳 —— interval 首拍即触发, 跳过 (刚启动无需心跳)
                    if started_at.elapsed() < Duration::from_secs(notify_heartbeat_secs.max(1)) {
                        continue;
                    }
                    if let Some(n) = &notifier {
                        n.notify(NotifyEvent::Heartbeat {
                            uptime_secs: started_at.elapsed().as_secs(),
                            fills: outcome.fills,
                            ticks: outcome.ticks,
                        });
                    }
                }
                LiveEvent::User(None) => {
                    // 用户数据流断线: 成交无法回灌 → 异常停机 (plan P1), 不静默继续
                    outcome.stop_reason = Some(StopReason::StreamEnded);
                    outcome.last_error = Some("用户数据流中断: 成交无法回灌, 已按异常停机".into());
                    break;
                }
                LiveEvent::User(Some(ev)) => match ev {
                    UserEvent::Fill(fill) => {
                        if !is_owned(&fill.client_order_id, &prefix) {
                            // 用户流是全账户的: 非本实例成交不参与本策略 PnL/落库
                            tracing::debug!(
                                target: "engine", name = %strategy_name,
                                "忽略非本实例成交: {}", fill.client_order_id
                            );
                            continue;
                        }
                        ctx.record_fill(&fill);
                        outcome.fills += 1;
                        // 037 P0-B: 会话订单登记随成交推进 (增量口径, 与本笔 fill_size 一致)
                        registry.apply_fill(
                            &fill.client_order_id,
                            fill.fill_size,
                            Utc::now().timestamp_millis(),
                        );
                        if let Some(db) = db {
                            if let Err(e) = db.insert_fill(&strategy_name, &fill).await {
                                outcome.persist_errors += 1;
                                let msg = e.to_string();
                                tracing::error!(target: "engine", name = %strategy_name, "成交落库失败: {msg}");
                                outcome.last_error = Some(format!("成交落库失败: {msg}"));
                            }
                            // 026 时点②: 订单状态 + PnL 快照 (与成交同批落库)
                            persist_fill_facts(
                                db,
                                &mut outcome,
                                &strategy_name,
                                &fill,
                                ctx.pnl(),
                                mode,
                            )
                            .await;
                        }
                        if let Some(n) = &notifier {
                            n.notify(NotifyEvent::Fill {
                                pair: fill.pair.clone(),
                                side: format!("{:?}", fill.side),
                                price: fill.fill_price,
                                size: fill.fill_size,
                                fee: fill.fee,
                            });
                        }
                        // 审计 #4: 策略在成交回调里判断"是否已清仓", 而持仓刷新原本在本行之后,
                        // 回调读到的是**成交前**的旧仓位(清仓那笔判不出 -> finished 永不置位)。
                        // 回调前先刷一次, 使"策略看到的持仓"与本次成交口径一致; 失败不阻塞回调。
                        let _ = refresh_positions(
                            &exchange,
                            &market,
                            &pair,
                            &ctx,
                            is_futures,
                            &strategy_name,
                            liq_warn_threshold,
                            notifier.as_ref(),
                        )
                        .await;
                        // 034 事件驱动: on_fill 返回的订单立即提交 (实盘新成交经用户流
                        // 再次触发 on_fill, 天然闭环, 无需本地递归)。
                        // v4: 与 on_tick 产单同走异步提交出口 (结果经 OrderResult 回灌)。
                        let follow_ups = strategy.on_fill(&mut ctx, fill);
                        submit_orders_live(
                            &mut ctx,
                            follow_ups,
                            &mut outcome,
                            &strategy_name,
                            &mut registry,
                            &mut submitter,
                        );
                        // 030 断点续接: 成交后立即持久化策略状态(关机/中止后重启可继续)。
                        if let Some(db) = db {
                            for (k, v) in strategy.state_snapshot() {
                                if let Err(e) = db.strategy_state_set(&strategy_name, &k, &v).await
                                {
                                    outcome.persist_errors += 1;
                                    tracing::error!(target: "engine", key = %k, "策略状态落库失败: {e}");
                                }
                            }
                        }
                        // 成交后刷新持仓 (P3: 不做高频轮询, 只在成交后刷; 覆盖式避免陈旧仓位)
                        let refreshed = refresh_positions(
                            &exchange,
                            &market,
                            &pair,
                            &ctx,
                            is_futures,
                            &strategy_name,
                            liq_warn_threshold,
                            notifier.as_ref(),
                        )
                        .await;
                        // 026 时点④: 只落**查到的事实**; None = 查询失败 → 不落库 (不拿陈旧快照冒充现状)
                        if let (Some(db), Some(positions)) = (db, refreshed) {
                            persist_position(
                                db,
                                &mut outcome,
                                &strategy_name,
                                &pair,
                                &positions,
                                mode,
                            )
                            .await;
                        }
                    }
                    // 026 时点③: 撤单/过期/部分成交此前完全不可见 —— 交易所回报的订单状态变化必须落到本地库
                    UserEvent::Order(upd) => {
                        if !is_owned(&upd.client_order_id, &prefix) {
                            continue;
                        }
                        // 037 P0-B: 会话订单登记随订单状态回报推进 (累计口径, 与 filled_size 一致)
                        registry.apply_user_order(
                            &upd.client_order_id,
                            upd.status,
                            upd.filled_size,
                            Utc::now().timestamp_millis(),
                        );
                        if let Some(db) = db {
                            persist_order_update(db, &mut outcome, &strategy_name, &upd, mode)
                                .await;
                        }
                    }
                },
            }
        }

        // v4 停机排空: 等在途异步下单结果回灌 (超时 5s), 然后才做停机清理 ——
        // 清理的撤单/残留判定基于登记表当前状态, 必须先把在途结果落账。
        // 超时未回灌的按「结果未知」逐笔入账 (与传输失败同口径, 收尾提示用户核对);
        // 排队未提交的单从未发往交易所, 只如实记数不列未知。
        // 复审 #4: 排空态下结果回灌只释放在途名额、不再补发排队订单 ——
        // 停机语义 = 不再向交易所提交新订单, 排队项截止时统一清空留痕。
        {
            submitter.draining = true;
            let drain_deadline =
                tokio::time::Instant::now() + Duration::from_secs(ORDER_DRAIN_TIMEOUT_SECS);
            while !submitter.inflight.is_empty() {
                let remaining =
                    drain_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let msg = match tokio::time::timeout(remaining, order_rx.recv()).await {
                    Ok(Some(m)) => m,
                    // 通道关闭 (不应发生) 或超时 → 剩余在途按超时处置
                    _ => break,
                };
                handle_order_result(
                    msg,
                    &mut ctx,
                    strategy.as_mut(),
                    &mut outcome,
                    db,
                    &strategy_name,
                    mode,
                    &exchange,
                    &market,
                    &pair,
                    is_futures,
                    hedge,
                    liq_warn_threshold,
                    notifier.as_ref(),
                    &mut registry,
                    &mut order_latency_us,
                    &mut submitter,
                )
                .await;
            }
            if !submitter.inflight.is_empty() {
                let now_ms = Utc::now().timestamp_millis();
                tracing::warn!(
                    target: "engine", name = %strategy_name,
                    inflight = submitter.inflight.len(),
                    timeout_s = ORDER_DRAIN_TIMEOUT_SECS,
                    "停机排空超时: 在途下单未收到结果"
                );
                for intent in submitter.inflight.values() {
                    outcome.order_errors += 1;
                    registry.record_unknown(
                        &intent.cid,
                        &intent.pair,
                        intent.side,
                        intent.size,
                        "停机排空超时未收到结果 (结果未知, 请核对交易所)",
                        now_ms,
                    );
                }
                submitter.inflight.clear();
            }
            if !submitter.queued.is_empty() {
                tracing::warn!(
                    target: "engine", name = %strategy_name, count = submitter.queued.len(),
                    "停机时排队订单未提交 (未发往交易所, 不计结果未知)"
                );
                submitter.queued.clear();
            }
        }

        // 周期对账成果归集 (审计 中危 #9): 收尾如实反映本次运行发生过几次持仓漂移修正。
        outcome.reconciliation_fixes = reconciliation_drift_fixes;
        if reconciliation_drift_fixes > 0 {
            tracing::warn!(
                target: "engine", name = %strategy_name,
                fixes = reconciliation_drift_fixes,
                "本次运行发生 {} 次持仓对账修正 (用户流重连窗口内成交未送达)", reconciliation_drift_fixes
            );
        }

        // 停机前再拉一次资金费 (014 FR-003): 覆盖停机瞬间前的最后一笔结算
        if is_futures {
            if let Some(db) = db {
                let n = poll_funding_income(&exchange, db, &strategy_name, &mut outcome).await;
                if n > 0 {
                    tracing::info!(target: "engine", name = %strategy_name, inserted = n, "停机前补拉资金费流水");
                }
            }
        }
        // ④ 停机清理 (D5 顺序): 停消费 → on_stop → 撤单兜底 → 可选平仓 → 残留复查 → 如实输出; 幂等
        outcome.on_stop_implemented = strategy.has_on_stop();
        strategy.on_stop(&mut ctx);
        // 030 断点续接: 停机时持久化最终状态(不清仓, 状态留给下次启动)。
        if let Some(db) = db {
            for (k, v) in strategy.state_snapshot() {
                if let Err(e) = db.strategy_state_set(&strategy_name, &k, &v).await {
                    outcome.persist_errors += 1;
                    tracing::error!(target: "engine", key = %k, "策略状态落库失败: {e}");
                }
            }
        }
        for fill in ctx.drain_fills() {
            outcome.fills += 1;
            if let Some(db) = db {
                if let Err(e) = db.insert_fill(&strategy_name, &fill).await {
                    outcome.persist_errors += 1;
                    let msg = e.to_string();
                    tracing::error!(target: "engine", name = %strategy_name, "清理成交落库失败: {msg}");
                    outcome.last_error = Some(format!("清理成交落库失败: {msg}"));
                }
                // 026 时点②: 订单状态 + PnL 快照 (与成交同批落库)
                persist_fill_facts(db, &mut outcome, &strategy_name, &fill, ctx.pnl(), mode).await;
            }
            strategy.on_fill(&mut ctx, fill);
        }

        let mut gate = OnceGate::default();
        if gate.enter() {
            let mut cleanup = CleanupOutcome::default();
            // 平仓单号前缀尽量短: 交易所 clientOrderId ≤ 36 字符 (毫秒时间戳 + 策略名前缀会超限)
            let close_cid = format!("{prefix}c{}", chrono::Utc::now().timestamp() % 1_000_000);
            let orders = match exchange.get_open_orders(&pair).await {
                Ok(o) => o,
                Err(e) => {
                    // 查询失败如实记录; 残留判定随之失效 (绝不声称"已清干净")
                    cleanup.cancel_failed.push(("<查询挂单失败>".into(), e.to_string()));
                    Vec::new()
                }
            };
            // 持仓来源按市场分支 (012 回归修复): 现货的"持仓"= base 余额包装单条(spot_position_of,
            // 与成交后刷新同一来源), **不能**用 `get_positions_directional` —— 现货实现对该方法恒返回空
            // (BnSpotExchange::get_position 对现货返回 None), 会导致 `stop --close-all` 静默不平仓。
            let positions = if is_futures {
                match exchange.get_positions_directional(&pair).await {
                    Ok(p) => p,
                    Err(e) => {
                        cleanup.close_notes.push(format!("持仓查询失败: {e}"));
                        Vec::new()
                    }
                }
            } else {
                spot_position_of(&exchange, &market, &pair).await.into_iter().collect()
            };
            let plan = plan_cleanup(
                &orders,
                &prefix,
                &positions,
                &pair,
                close_all_at_stop,
                &market,
                &close_cid,
                hedge,
            );
            cleanup.close_notes = plan.close_notes.clone();
            for o in &plan.foreign {
                tracing::warn!(
                    target: "engine", name = %strategy_name,
                    "非本实例挂单未撤 (只上报): {} size={} side={}",
                    o.client_order_id, o.size, o.side
                );
            }
            for o in &plan.cancels {
                // 单个撤单失败不中断其余 (P4)
                let res = exchange
                    .cancel_order(&pair, &o.client_order_id)
                    .await
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                if ok {
                    // 037 P0-B: 撤单成功同步登记表 (保持会话账目与交易所一致)
                    registry.mark_canceled(&o.client_order_id, Utc::now().timestamp_millis());
                }
                cleanup.record_cancel(&o.client_order_id, res);
            }
            for req in plan.closes {
                let cid = req.client_order_id.clone();
                let (req_pair, req_side, req_size) = (req.pair.clone(), req.side, req.size);
                // 038 P1-F: 兜底平仓同样是真实下单往返, 一并计时(撤单不计 —— 本指标口径是"下单")。
                let t_close = std::time::Instant::now();
                let closed = exchange.place_order(req).await;
                order_latency_us.push(t_close.elapsed().as_micros() as u64);
                match closed {
                    Ok(ack) => {
                        // 037 P0-B: 兜底平仓单同样是本实例的委托, 纳入会话登记
                        registry.record_ack(&ack, Utc::now().timestamp_millis());
                        // 026 时点①: 兜底平仓同样是本实例的委托, 委托价/委托量在提交时落库。
                        // 拒单 ack 的 `exchange_order_id` 是空串(会撞主键) → 与非拒单同判据, 拒单不产生订单行
                        if ack.status != OrderStatus::Rejected {
                            if let Some(db) = db {
                                persist_order_ack(db, &mut outcome, &strategy_name, &ack, mode)
                                    .await;
                            }
                        }
                        cleanup.close_done.push(ack.client_order_id)
                    }
                    Err(e) => {
                        // 037 P0-B: 兜底平仓传输失败同样"结果未知" —— 必须留痕 (此前会静默漏掉)
                        let msg = e.to_string();
                        registry.record_unknown(
                            &cid,
                            &req_pair,
                            req_side,
                            req_size,
                            &msg,
                            Utc::now().timestamp_millis(),
                        );
                        cleanup.close_error.push((cid, msg))
                    }
                }
            }
            // 复查残留 (如实, 不修饰)
            match exchange.get_open_orders(&pair).await {
                Ok(after) => cleanup.residual = residual_owned(&after, &prefix),
                Err(e) => cleanup.cancel_failed.push(("<复查挂单失败>".into(), e.to_string())),
            }
            // 残留复查同样按市场分支 (否则现货永远报"残留 0", 与真相反)
            let residual_positions = if is_futures {
                exchange.get_positions_directional(&pair).await.unwrap_or_default()
            } else {
                spot_position_of(&exchange, &market, &pair).await.into_iter().collect()
            };
            cleanup.residual_position = match Ok::<_, ricow_core::CoreError>(residual_positions) {
                Ok(ps) => Some(
                    ps.iter()
                        .map(|p| match p.side {
                            OrderSide::Buy => p.size,
                            OrderSide::Sell => -p.size,
                        })
                        .sum(),
                ),
                Err(_) => None,
            };
            let close_was_sent = !cleanup.close_done.is_empty();
            // 003: 停机残留 → 出站通知 (用户不在终端前时, 这是唯一能看到的告警)
            if let Some(n) = &notifier {
                let residual_pos = cleanup.residual_position.unwrap_or(Decimal::ZERO);
                if !cleanup.residual.is_empty() || residual_pos != Decimal::ZERO {
                    // 042: 同步投递 —— 残留告警发生在停机尾部, 后台任务会被进程退出掐断
                    n.notify_stopping(NotifyEvent::Residual {
                        orders: cleanup.residual.len(),
                        position: residual_pos,
                    })
                    .await;
                }
            }
            outcome.cleanup = Some(cleanup);

            // ⑤ 兜底平仓的成交只能经用户流送达: 短暂吸干并回写/落库 (否则报表漏记平仓成交)
            if close_was_sent {
                let drained = drain_user_events(
                    &mut user_stream,
                    &mut ctx,
                    strategy.as_mut(),
                    db,
                    &strategy_name,
                    &prefix,
                    &mut outcome,
                    &mut registry,
                    CLEANUP_DRAIN_WINDOW,
                    notifier.as_ref(),
                    mode,
                )
                .await;
                tracing::info!(
                    target: "engine", name = %strategy_name, window_s = CLEANUP_DRAIN_WINDOW.as_secs(),
                    drained, "停机清理后用户流吸干完成"
                );
            }
        }

        if outcome.stop_reason.is_none() {
            outcome.stop_reason = Some(StopReason::StreamEnded);
        }

        // 037 P0-B: 会话订单账目归集 + **结果未知**醒目提示。
        //
        // 位置必须在**停机清理与吸干之后**(它俩也会改登记表: 撤单成功 → mark_canceled;
        // 兜底平仓单 → record_ack; 平仓传输失败 → record_unknown)。放在循环结束时归集会让
        // 收尾账目漏掉整个清理阶段 —— "刚撤的单被算成仍挂单"是小事, 但"平仓单传输失败
        // (仓位可能还在)却不进未知清单"是**资金安全级**的漏报。
        //
        // "结果未知"是本次加固要消灭的静默黑洞: 提交时传输失败, 交易所可能已受理, 用户若不知道
        // 就可能重复下单。所以只要存在未知项, 就逐条 error 打出来 (带单号/方向/数量), 让用户能核对。
        outcome.oms = registry.counts();
        // 038 P1-F: 下单往返延迟归集 (含停机清理的兜底平仓单)。无样本 → None, 不打印假数字。
        outcome.order_latency = crate::latency::summarize(&mut order_latency_us);
        // v4: 决策延迟并入同一统计对象 (两类样本都无 → 保持 None, 不打印假数字)。
        {
            let d = crate::latency::summarize_decision(&mut decision_latency_us);
            match (&mut outcome.order_latency, d) {
                (Some(s), dd) => s.decision = dd,
                (None, Some(dd)) => {
                    outcome.order_latency = Some(crate::latency::LatencyStats {
                        count: 0,
                        p50_us: 0,
                        p95_us: 0,
                        p99_us: 0,
                        max_us: 0,
                        decision: Some(dd),
                    });
                }
                (None, None) => {}
            }
        }
        if let Some(s) = &outcome.order_latency {
            tracing::info!(target: "engine", name = %strategy_name, "{}", s.report_line());
        }
        if !registry.unknowns().is_empty() {
            tracing::error!(
                target: "engine", name = %strategy_name,
                submitted = outcome.oms.submitted, unknown = outcome.oms.unknown,
                "本次运行有 {} 笔下单结果未知 (提交时传输失败), 交易所可能已受理 —— 请立即核对",
                outcome.oms.unknown
            );
            for u in registry.unknowns() {
                tracing::error!(
                    target: "engine", name = %strategy_name,
                    client_order_id = %u.client_order_id_hint, pair = %u.pair,
                    side = %u.side, size = %u.size,
                    "结果未知的下单: 到交易所核对是否已挂单/成交 (原因: {})", u.error
                );
            }
        }
        if outcome.oms.duplicates > 0 {
            tracing::warn!(
                target: "engine", name = %strategy_name,
                duplicates = outcome.oms.duplicates,
                "本次运行出现 {} 次重复单号提交 (策略侧 bug 信号, 交易所通常已按 DUPLICATE_ORDER 拒掉)",
                outcome.oms.duplicates
            );
        }
        tracing::info!(
            target: "engine", name = %strategy_name,
            submitted = outcome.oms.submitted, live = outcome.oms.live,
            filled = outcome.oms.filled, canceled = outcome.oms.canceled,
            rejected = outcome.oms.rejected, unknown = outcome.oms.unknown,
            duplicates = outcome.oms.duplicates,
            "会话订单账目"
        );

        let (canceled, cancel_failed, residual, residual_pos) = outcome
            .cleanup
            .as_ref()
            .map(|c| {
                (
                    c.canceled.len(),
                    c.cancel_failed.len(),
                    c.residual.len(),
                    c.residual_position.unwrap_or(Decimal::ZERO),
                )
            })
            .unwrap_or((0, 0, 0, Decimal::ZERO));
        tracing::info!(
            target: "engine", name = %strategy_name,
            reason = %outcome.stop_reason.map(|r| r.to_string()).unwrap_or_default(),
            ticks = outcome.ticks, fills = outcome.fills, errors = outcome.order_errors,
            canceled = canceled, cancel_failed = cancel_failed,
            residual_orders = residual, residual_position = %residual_pos,
            "live run stopped"
        );
        if let Some(w) = events.as_ref() {
            emit_run_event(
                w,
                events::KIND_STOPPED,
                &strategy_name,
                mode.as_str(),
                Some(format!(
                    "{} · ticks={} fills={} 下单错误={} · 停机撤单 {} 张(失败 {}) · 残留挂单 {} / 残留持仓 {}",
                    outcome.stop_reason.map(|r| r.to_string()).unwrap_or_default(),
                    outcome.ticks,
                    outcome.fills,
                    outcome.order_errors,
                    canceled,
                    cancel_failed,
                    residual,
                    residual_pos
                )),
            );
        }
        // 042: 停机通知 —— 原因如实 (含异常路径), 带本次运行累计成交数;
        // 同步投递 (进程即将退出, 后台任务会被掐断)
        if let Some(n) = &notifier {
            let reason = match (&outcome.last_error, outcome.stop_reason) {
                (Some(err), Some(sr)) => format!("{sr}: {err}"),
                (Some(err), None) => err.clone(),
                (None, Some(sr)) => sr.to_string(),
                (None, None) => "未知".to_string(),
            };
            n.notify_stopping(NotifyEvent::Stopped { reason, fills: outcome.fills }).await;
        }
        Ok(outcome)
    }

    /// 运行回测: 本地 K 线库数据 → 回测报告。
    pub fn backtest(
        &self,
        config: StrategyConfig,
        initial_balance: Balance,
        klines: &[Kline],
        close_at_end: bool,
    ) -> CoreResult<ricow_strategy::BacktestReport> {
        // 杠杆校验 (方案 A): params 池为三层合并最终源 (CLI 写回; engine/AI 路径缺省 1x/上限 10)。
        // 纯 TOML [backtest] 不经 params 池的直调场景由 CLI 侧校验兜底。
        let lev = config.get_f64("leverage").unwrap_or(1.0);
        let maxl = config.get_f64("max_leverage").unwrap_or(10.0);
        ricow_strategy::BacktestParams::validate_leverage(lev, maxl)?;
        let mut strategy = load_strategy(&config)?;
        Ok(run_backtest(config, initial_balance, klines, strategy.as_mut(), close_at_end))
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ricow_core::Kline;
    use rust_decimal_macros::dec;

    /// 测试用策略配置 (070: 引擎单测不依赖策略注册表, 直接构造)。
    fn test_config(name: &str, pair: &str) -> StrategyConfig {
        let mut cfg = StrategyConfig {
            name: name.into(),
            strategy_type: "test".into(),
            enabled: true,
            exchange: "binance".into(),
            params: std::collections::HashMap::new(),
            dry_run_started_at: None,
            live_enabled: false,
            market: "spot".into(),
            position_mode: "one-way".into(),
            backtest: None,
        };
        cfg.params.insert("pair".into(), ricow_strategy::ConfigValue::String(pair.into()));
        cfg
    }

    /// 审计 中危 #16 回归用的最小替身交易所: 只覆盖 `funding_income` 一个行为 ——
    /// 按 `fail` 开关返回 Err 或空表, 其余方法一律 `unimplemented!`(本用例不会触达)。
    ///
    /// (这是**纯逻辑**单测: 校验的是"失败如何计数/上报"这段本地分支, 不涉任何交易流程,
    /// 因此不违反"交易流程禁 mock"的纪律 —— 那条纪律针对真实调用路径。)
    struct FundingStubExchange {
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Exchange for FundingStubExchange {
        fn name(&self) -> &'static str {
            "funding-stub"
        }
        async fn funding_income(
            &self,
            _start_ms: i64,
            _limit: u32,
        ) -> CoreResult<Vec<ricow_core::FundingIncome>> {
            if self.fail {
                Err(CoreError::Network("stub: 资金费端点不可用".into()))
            } else {
                Ok(Vec::new())
            }
        }
        async fn get_markets(&self) -> CoreResult<Vec<ricow_core::Market>> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn get_klines(&self, _p: &str, _i: &str, _l: u32) -> CoreResult<Vec<Kline>> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn get_orderbook(&self, _p: &str, _d: u32) -> CoreResult<ricow_core::OrderBook> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn place_order(&self, _req: ricow_core::OrderRequest) -> CoreResult<OrderAck> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn cancel_order(&self, _p: &str, _id: &str) -> CoreResult<()> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn get_open_orders(&self, _p: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn get_balance(&self, _asset: &str) -> CoreResult<Balance> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn get_position(&self, _p: &str) -> CoreResult<Option<Position>> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn subscribe_orderbook(
            &self,
            _p: &str,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>> {
            unimplemented!("本替身只服务资金费分支")
        }
        async fn subscribe_user_events(
            &self,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
            unimplemented!("本替身只服务资金费分支")
        }
    }

    /// 审计 中危 #16: 资金费拉取失败必须在 `RunOutcome` 里留痕(error 计数 + `last_error`),
    /// 而不是像原来那样只 warn + return 0 —— 否则资金费流水静默缺失, PnL 归因看着照常成功。
    #[tokio::test]
    async fn test_funding_fetch_failure_is_counted_and_recorded() {
        let db = Database::open_in_memory().await.expect("开内存库");
        let mut outcome = RunOutcome::default();

        let failing: Arc<dyn Exchange> = Arc::new(FundingStubExchange { fail: true });
        let n = poll_funding_income(&failing, &db, "t-funding", &mut outcome).await;
        assert_eq!(n, 0, "失败时不插入任何记录");
        assert_eq!(outcome.persist_errors, 1, "拉取失败必须计入 persist_errors");
        let err = outcome.last_error.as_deref().unwrap_or_default();
        assert!(err.contains("资金费拉取失败"), "last_error 要如实点名失败环节: {err}");

        // 成功(空表)时不得留下任何失败痕迹。
        let mut ok_outcome = RunOutcome::default();
        let healthy: Arc<dyn Exchange> = Arc::new(FundingStubExchange { fail: false });
        let n = poll_funding_income(&healthy, &db, "t-funding", &mut ok_outcome).await;
        assert_eq!(n, 0);
        assert_eq!(ok_outcome.persist_errors, 0, "成功路径不得虚报错误");
        assert!(ok_outcome.last_error.is_none(), "成功路径不得留下 last_error");
    }

    /// 审计 中危 #9 回归用的最小替身交易所: 只覆盖现货对账需要的 `get_balance` ——
    /// 按 `base_free` 报告真实余额(模拟"交易所那边其实已经成交了 1 个币"),
    /// 其余方法一律 `unimplemented!`(本用例不会触达)。
    ///
    /// (纯逻辑单测: 校验的是"对账能否把漂移视图拉回真实值"这段本地分支, 不涉交易流程。)
    struct ReconcileStubExchange {
        base_free: Decimal,
    }

    #[async_trait::async_trait]
    impl Exchange for ReconcileStubExchange {
        fn name(&self) -> &'static str {
            "reconcile-stub"
        }
        async fn get_balance(&self, asset: &str) -> CoreResult<Balance> {
            // 只有 base 资产(ETH)有余额; quote(USDT)报 0。
            if asset == "ETH" {
                Ok(Balance {
                    asset: asset.to_string(),
                    free: self.base_free,
                    locked: Decimal::ZERO,
                })
            } else {
                Ok(Balance { asset: asset.to_string(), free: Decimal::ZERO, locked: Decimal::ZERO })
            }
        }
        async fn get_markets(&self) -> CoreResult<Vec<ricow_core::Market>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn get_klines(&self, _p: &str, _i: &str, _l: u32) -> CoreResult<Vec<Kline>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn get_orderbook(&self, _p: &str, _d: u32) -> CoreResult<ricow_core::OrderBook> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn place_order(&self, _req: ricow_core::OrderRequest) -> CoreResult<OrderAck> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn cancel_order(&self, _p: &str, _id: &str) -> CoreResult<()> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn get_open_orders(&self, _p: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn get_position(&self, _p: &str) -> CoreResult<Option<Position>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn funding_income(
            &self,
            _s: i64,
            _l: u32,
        ) -> CoreResult<Vec<ricow_core::FundingIncome>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn subscribe_orderbook(
            &self,
            _p: &str,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>> {
            unimplemented!("本替身只服务现货对账分支")
        }
        async fn subscribe_user_events(
            &self,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
            unimplemented!("本替身只服务现货对账分支")
        }
    }

    /// 审计 中危 #9: 用户流重连窗口内丢失成交 → 本地持仓视图漂移; 周期对账必须把它
    /// 拉回交易所真实值 (否则策略按错误持仓重复开仓)。
    #[tokio::test]
    async fn test_reconcile_pulls_drifted_view_back_to_exchange_truth() {
        let rt = tokio::runtime::Handle::current();
        let exchange: Arc<dyn Exchange> = Arc::new(ReconcileStubExchange { base_free: dec!(2.0) });
        let config = test_config("t-reconcile", "ETH");
        let ctx = LiveContext::new(exchange.clone(), config, rt);

        let market = ricow_core::Market {
            symbol: "ETHUSDT".into(),
            base_asset: "ETH".into(),
            quote_asset: "USDT".into(),
            is_perpetual: false,
            min_size: dec!(0.001),
            tick_size: dec!(0.01),
            step_size: None,
            min_notional: None,
            max_leverage: None,
            margin_mode: None,
            is_delisted: false,
        };

        // 起始: 本地视图陈列为 1.0 (对账前的旧值; 真实交易所已有 2.0)。
        ctx.set_positions(
            "ETH",
            &[Position {
                pair: "ETH".into(),
                side: OrderSide::Buy,
                size: dec!(1.0),
                entry_price: Decimal::ZERO,
                mark_price: Decimal::ZERO,
                liquidation_price: None,
                unrealized_pnl: Decimal::ZERO,
                leverage: None,
            }],
        );
        assert_eq!(ctx.position("ETH").map(|p| p.size), Some(dec!(1.0)));

        // 对账 (与 live 循环里的 `LiveEvent::Reconcile` 调的是同一个函数)。
        let refreshed = refresh_positions(
            &exchange,
            &market,
            "ETH",
            &ctx,
            false, // 现货
            "t-reconcile",
            0.0,
            None,
        )
        .await;
        let sizes: Vec<Decimal> =
            refreshed.expect("现货对账应返回持仓").iter().map(|p| p.size).collect();
        assert_eq!(sizes, vec![dec!(2.0)], "对账应报告交易所真实持仓");

        // 关键: 本地视图被拉回真实值 (漂移修正)。
        assert_eq!(
            ctx.position("ETH").map(|p| p.size),
            Some(dec!(2.0)),
            "对账后本地持仓视图必须等于交易所真实值 (漂移已纠正)"
        );
    }

    // ---- 026 T015: 四时点落库 ----

    fn sample_ack() -> OrderAck {
        OrderAck {
            exchange_order_id: "EX-1".into(),
            client_order_id: "cid-1".into(),
            pair: "ETHUSDT".into(),
            side: OrderSide::Buy,
            price: dec!(3000),
            size: dec!(2),
            filled_size: Decimal::ZERO,
            status: OrderStatus::Open,
        }
    }

    fn sample_fill() -> OrderFill {
        OrderFill {
            trade_id: Some("T-1".into()),
            exchange_order_id: "EX-1".into(),
            client_order_id: "cid-1".into(),
            pair: "ETHUSDT".into(),
            side: OrderSide::Buy,
            fill_price: dec!(3001),
            fill_size: dec!(2),
            fee: dec!(1.2),
            timestamp: Utc::now(),
            position_side: None,
        }
    }

    fn sample_update() -> OrderUpdate {
        OrderUpdate {
            exchange_order_id: "EX-1".into(),
            client_order_id: "cid-1".into(),
            pair: "ETHUSDT".into(),
            status: OrderStatus::Cancelled,
            filled_size: dec!(0.5),
            remaining_size: dec!(1.5),
            avg_price: Some(dec!(3000)),
            timestamp: Utc::now(),
        }
    }

    fn sample_position(side: OrderSide, size: Decimal, entry: Decimal) -> Position {
        Position {
            pair: "ETHUSDT".into(),
            side,
            size,
            entry_price: entry,
            mark_price: entry,
            liquidation_price: None,
            unrealized_pnl: Decimal::ZERO,
            leverage: None,
        }
    }

    /// 落库口径 = 稳定短串 (`dry_run`/`demo`/`live`), 与界面文案解耦 (D5)。
    #[test]
    fn test_run_mode_db_tag_is_stable_short_string() {
        assert_eq!(RunMode::DryRun.as_str(), "dry_run");
        assert_eq!(RunMode::Demo.as_str(), "demo");
        assert_eq!(RunMode::Live.as_str(), "live");
        // 面向用户的标签必须如实 (绝不把 demo 说成实盘)
        assert_eq!(RunMode::Demo.label(), "测试网模拟盘(demo)");
        assert_eq!(RunMode::Live.label(), "实盘");
    }

    /// 时点①: 委托价/委托量只有此刻拿得到 → 原样落库 (P1)。
    #[test]
    fn test_order_row_of_ack_keeps_delegation_price_and_size() {
        let rec = order_row_of_ack("s1", &sample_ack(), RunMode::Demo, 1000);
        assert_eq!(rec.price, dec!(3000), "price = 委托价");
        assert_eq!(rec.size, dec!(2), "size = 委托量");
        assert_eq!(rec.side, "buy");
        assert_eq!(rec.status, "open");
        assert_eq!(rec.mode, "demo");
    }

    /// 时点③: `OrderUpdate` 不带方向/委托价 → `side` 留空(未知), `size` = 该单总量 (P2)。
    #[test]
    fn test_order_row_of_update_is_honest_about_missing_fields() {
        let rec = order_row_of_update("s1", &sample_update(), RunMode::Live, 1000);
        assert_eq!(rec.side, "", "方向未知 → 留空, 不编造");
        assert_eq!(rec.size, dec!(2), "size = filled + remaining");
        assert_eq!(rec.filled_size, dec!(0.5));
        assert_eq!(rec.status, "cancelled");
        assert_eq!(rec.mode, "live");
    }

    /// 时点④: 净仓 = 多 − 空; 空切片 = 已平 → 落 `size = 0` (不是不落库)。
    #[test]
    fn test_position_row_of_nets_long_minus_short() {
        let long = sample_position(OrderSide::Buy, dec!(3), dec!(3000));
        let short = sample_position(OrderSide::Sell, dec!(1), dec!(3100));
        let rec = position_row_of("s1", "ETHUSDT", &[long, short], RunMode::Demo, 1000);
        assert_eq!(rec.size, dec!(2), "净仓 = 多头 3 − 空头 1");
        assert_eq!(rec.entry_price, dec!(3000), "取首个非零成本价");
        assert_eq!(rec.mode, "demo");

        let flat = position_row_of("s1", "ETHUSDT", &[], RunMode::Demo, 1000);
        assert_eq!(flat.size, Decimal::ZERO, "空切片 = 确实无仓");
    }

    /// SC-003 / FR-008: 四时点依次落库后, 四表行数与数值符合预期; PnL 快照与 `PnlTracker` 同源。
    #[tokio::test]
    async fn test_four_timepoints_persist_expected_rows() {
        let db = Database::open_in_memory().await.expect("open in-memory db");
        let mut outcome = RunOutcome::default();
        let name = "t-026";

        // 时点① 下单提交
        persist_order_ack(&db, &mut outcome, name, &sample_ack(), RunMode::Demo).await;
        let orders = db.recent_orders(Some(name), 10).await.unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].price, dec!(3000));
        assert_eq!(orders[0].size, dec!(2));
        assert_eq!(orders[0].status, "open");

        // 时点② 成交回报 (与既有 insert_fill 同批)
        let fill = sample_fill();
        db.insert_fill(name, &fill).await.unwrap();
        let mut pnl = PnlTracker::default();
        pnl.record_fill(&fill);
        pnl.record_pnl(dec!(12.5), fill.timestamp);
        persist_fill_facts(&db, &mut outcome, name, &fill, &pnl, RunMode::Demo).await;

        assert_eq!(db.fill_count().await.unwrap(), 1, "fills 表一行");
        let orders = db.recent_orders(Some(name), 10).await.unwrap();
        assert_eq!(orders.len(), 1, "一单一行 (upsert, 不是流水)");
        assert_eq!(orders[0].status, "filled");
        assert_eq!(orders[0].filled_size, dec!(2));

        let snaps = db.recent_pnl_snapshots(Some(name), 10).await.unwrap();
        assert_eq!(snaps.len(), 1, "每笔成交后一条快照");
        assert_eq!(snaps[0].realized_pnl, pnl.realized_pnl(), "与 PnlTracker 同源 (不重算)");
        assert_eq!(snaps[0].fees, pnl.total_fees());
        assert_eq!(snaps[0].net_pnl, pnl.net_pnl());
        assert_eq!(snaps[0].trade_count, pnl.trade_count() as i64);

        let with_mode = db.recent_fills_with_mode(Some(name), 10).await.unwrap();
        assert_eq!(with_mode.len(), 1);
        assert_eq!(with_mode[0].mode.as_deref(), Some("demo"), "mode 由 orders 关联带出");

        // 时点③ 订单状态变化 (撤单): 覆盖状态, 但**不得**抹掉已知方向, 也不得改写委托价
        persist_order_update(&db, &mut outcome, name, &sample_update(), RunMode::Demo).await;
        let orders = db.recent_orders(Some(name), 10).await.unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].status, "cancelled");
        assert_eq!(orders[0].filled_size, dec!(0.5));
        assert_eq!(orders[0].side, "buy", "未知方向不得覆盖已知方向");
        assert_eq!(orders[0].price, dec!(3000), "委托价一经提交不再改写 (P1)");

        // 时点④ 持仓变化
        let long = sample_position(OrderSide::Buy, dec!(2), dec!(3000));
        persist_position(&db, &mut outcome, name, "ETHUSDT", &[long], RunMode::Demo).await;
        let positions = db.current_positions(Some(name)).await.unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].size, dec!(2));
        assert_eq!(positions[0].entry_price, dec!(3000));

        // 平仓 → size 归零 (仍是"已平", 不是"不落库")
        persist_position(&db, &mut outcome, name, "ETHUSDT", &[], RunMode::Demo).await;
        let positions = db.current_positions(Some(name)).await.unwrap();
        assert_eq!(positions.len(), 1, "已平也留一行 (面板才能显示「已无持仓」)");
        assert_eq!(positions[0].size, Decimal::ZERO);

        assert_eq!(outcome.persist_errors, 0, "正常路径无落库失败");
    }

    /// FR-004 / SC-003: 写库失败**只**计数 + 记 `last_error`, 不上抛、不改变交易台账。
    #[tokio::test]
    async fn test_persist_failures_do_not_break_trading_flow() {
        let db = Database::open_in_memory().await.expect("open in-memory db");
        db.close_pool_for_test().await; // 注入写库错误: 连接池已关闭 → 任何读写都失败

        // 主流程台账: 写库失败不得改动它
        let mut outcome = RunOutcome { fills: 3, ..RunOutcome::default() };
        let pnl = PnlTracker::default();

        persist_order_ack(&db, &mut outcome, "t-026", &sample_ack(), RunMode::Demo).await;
        persist_fill_facts(&db, &mut outcome, "t-026", &sample_fill(), &pnl, RunMode::Demo).await;
        persist_order_update(&db, &mut outcome, "t-026", &sample_update(), RunMode::Demo).await;
        persist_position(&db, &mut outcome, "t-026", "ETHUSDT", &[], RunMode::Demo).await;

        // 时点① 1 次 + 时点② 订单与快照各 1 次 + 时点③ 1 次 + 时点④ 1 次
        assert_eq!(outcome.persist_errors, 5, "每次失败都如实计数");
        assert!(
            outcome.last_error.as_deref().unwrap_or("").contains("落库失败"),
            "如实记录最近一次失败原因: {:?}",
            outcome.last_error
        );
        assert_eq!(outcome.fills, 3, "写库失败不改变交易台账");
        assert_eq!(outcome.order_errors, 0, "落库失败不计入下单失败");
    }

    // ---- 035 T004: 实盘静默期兜底心跳 (共用决策出口 live_decision_tick) ----

    /// 最小测试交易所 (单元测试专用, 不触网): 记录提交的订单并返回 Open ack; 其余不可用。
    struct RecordingExchange(std::sync::Mutex<Vec<OrderRequest>>);

    #[async_trait::async_trait]
    impl Exchange for RecordingExchange {
        fn name(&self) -> &'static str {
            "recording"
        }
        async fn get_markets(&self) -> CoreResult<Vec<Market>> {
            Err(CoreError::InvalidArgument("recording".into()))
        }
        async fn get_klines(&self, _: &str, _: &str, _: u32) -> CoreResult<Vec<Kline>> {
            Err(CoreError::InvalidArgument("recording".into()))
        }
        async fn get_orderbook(&self, _: &str, _: u32) -> CoreResult<ricow_core::OrderBook> {
            Err(CoreError::InvalidArgument("recording".into()))
        }
        async fn place_order(&self, req: OrderRequest) -> CoreResult<OrderAck> {
            self.0.lock().unwrap().push(req);
            Ok(OrderAck {
                exchange_order_id: "EX-HB".into(),
                client_order_id: "hb-cid".into(),
                pair: "ETHUSDT".into(),
                side: OrderSide::Buy,
                price: dec!(2999),
                size: dec!(0.01),
                filled_size: Decimal::ZERO,
                status: OrderStatus::Open,
            })
        }
        async fn cancel_order(&self, _: &str, _: &str) -> CoreResult<()> {
            Err(CoreError::InvalidArgument("recording".into()))
        }
        async fn get_open_orders(&self, _: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
            Ok(Vec::new())
        }
        async fn get_balance(&self, _: &str) -> CoreResult<Balance> {
            Err(CoreError::InvalidArgument("recording".into()))
        }
        async fn get_position(&self, _: &str) -> CoreResult<Option<Position>> {
            Ok(None)
        }
        async fn subscribe_orderbook(
            &self,
            _: &str,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>> {
            // 恒静默: 模拟"流活着但无行情更新" (035 待验证的场景)
            Ok(Box::pin(futures::stream::pending()))
        }
        async fn subscribe_user_events(
            &self,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    /// 035 FR-002: 心跳与 Quote 共用决策出口 —— on_tick 产单被真实提交 (计数 + 交易所收到)。
    /// multi_thread: LiveContext.place_order 走 block_in_place 桥接 async。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_live_decision_tick_calls_on_tick_and_submits() {
        // 070: 测试用 Rust 策略 (首 tick 产一笔限价买单, 之后静默)。
        struct OneShotLimitBuy {
            done: bool,
        }
        impl ricow_strategy::Strategy for OneShotLimitBuy {
            fn on_init(&mut self, _ctx: &mut dyn ricow_strategy::Context) {}
            fn on_tick(
                &mut self,
                _ctx: &mut dyn ricow_strategy::Context,
            ) -> Vec<ricow_core::OrderRequest> {
                if self.done {
                    return Vec::new();
                }
                self.done = true;
                vec![ricow_core::OrderRequest::new_limit(
                    "ETHUSDT",
                    ricow_core::OrderSide::Buy,
                    dec!(2999),
                    dec!(0.01),
                )]
            }
        }
        let config = test_config("t-hb", "ETHUSDT");
        let ex = Arc::new(RecordingExchange(std::sync::Mutex::default()));
        let market = Market {
            symbol: "ETHUSDT".into(),
            base_asset: "ETH".into(),
            quote_asset: "USDT".into(),
            is_perpetual: false,
            min_size: dec!(0.001),
            tick_size: dec!(0.01),
            step_size: None,
            min_notional: None,
            max_leverage: None,
            margin_mode: None,
            is_delisted: false,
        };
        let mut ctx =
            LiveContext::new(ex.clone(), config.clone(), tokio::runtime::Handle::current());
        ctx.set_markets(std::slice::from_ref(&market));
        // 035 FR-003 前置: 已有行情 (心跳只在收到过 quote 后才决策)
        ctx.update_orderbook(
            "ETHUSDT",
            ricow_core::OrderBook::new_sorted(
                vec![ricow_core::PriceLevel { price: dec!(2999.5), size: dec!(10) }],
                vec![ricow_core::PriceLevel { price: dec!(3000.5), size: dec!(10) }],
            ),
        );
        let mut strategy = OneShotLimitBuy { done: false };
        let mut outcome = RunOutcome::default();
        let (otx, mut orx) = tokio::sync::mpsc::unbounded_channel::<OrderResultMsg>();
        let mut submitter = LiveSubmitter::new(otx, DEFAULT_MAX_INFLIGHT_ORDERS);

        live_decision_tick(
            &mut ctx,
            &mut strategy,
            &mut outcome,
            "t-hb",
            None,
            1440,
            &mut OrderRegistry::new(),
            &mut submitter,
        )
        .await;

        // v4 新语义: 产单经后台任务异步提交, 主循环不阻塞 —— 结果从 OrderResult 通道回灌。
        let msg = tokio::time::timeout(Duration::from_secs(5), orx.recv())
            .await
            .expect("在途下单结果应在超时前回灌")
            .expect("通道存活 (tx 由 submitter 持有)");
        assert_eq!(msg.source, OrderResultSource::Submitted);
        assert!(msg.result.is_ok(), "ack 应为 Ok: {:?}", msg.result.as_ref().err());

        assert_eq!(outcome.orders_submitted, 1, "on_tick 产单经共用出口提交");
        assert_eq!(outcome.rejections, 0);
        assert_eq!(
            ex.0.lock().unwrap().len(),
            1,
            "交易所必须真实收到订单 (RecordingExchange 记录)"
        );
        assert_eq!(outcome.ticks, 0, "共用出口不制造行情事实 (FR-003)");
    }

    /// v4: 回灌处置的三条关键语义 —— ① ack 即时成交乐观更新净仓 (不触网);
    /// ② 传输失败按「结果未知」入账; ③ 本地拒单不计往返样本。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_handle_order_result_semantics() {
        struct FilledAckExchange;
        #[async_trait::async_trait]
        impl Exchange for FilledAckExchange {
            fn name(&self) -> &'static str {
                "filled"
            }
            async fn get_markets(&self) -> CoreResult<Vec<Market>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_klines(&self, _: &str, _: &str, _: u32) -> CoreResult<Vec<Kline>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_orderbook(&self, _: &str, _: u32) -> CoreResult<ricow_core::OrderBook> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn place_order(&self, req: OrderRequest) -> CoreResult<OrderAck> {
                Ok(OrderAck {
                    exchange_order_id: "EX-1".into(),
                    client_order_id: req.client_order_id,
                    pair: req.pair,
                    side: req.side,
                    price: dec!(100),
                    size: req.size,
                    filled_size: req.size,
                    status: OrderStatus::Filled,
                })
            }
            async fn cancel_order(&self, _: &str, _: &str) -> CoreResult<()> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_open_orders(&self, _: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
                Ok(Vec::new())
            }
            async fn get_balance(&self, _: &str) -> CoreResult<Balance> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_position(&self, _: &str) -> CoreResult<Option<Position>> {
                Ok(None)
            }
            async fn subscribe_orderbook(
                &self,
                _: &str,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>>
            {
                Ok(Box::pin(futures::stream::pending()))
            }
            async fn subscribe_user_events(
                &self,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let config = test_config("t-or", "ETHUSDT");
        let ex = Arc::new(FilledAckExchange);
        let mut ctx =
            LiveContext::new(ex.clone(), config.clone(), tokio::runtime::Handle::current());
        let market = Market {
            symbol: "ETHUSDT".into(),
            base_asset: "ETH".into(),
            quote_asset: "USDT".into(),
            is_perpetual: true,
            min_size: dec!(0.001),
            tick_size: dec!(0.01),
            step_size: None,
            min_notional: None,
            max_leverage: None,
            margin_mode: None,
            is_delisted: false,
        };
        ctx.set_markets(std::slice::from_ref(&market));

        struct NoopStrategy;
        impl ricow_strategy::Strategy for NoopStrategy {}
        let mut strategy = NoopStrategy;

        let (otx, _orx) = tokio::sync::mpsc::unbounded_channel::<OrderResultMsg>();
        let mut submitter = LiveSubmitter::new(otx, DEFAULT_MAX_INFLIGHT_ORDERS);
        let mut registry = OrderRegistry::new();
        let mut latency: Vec<u64> = Vec::new();
        let mut outcome = RunOutcome::default();

        // ① ack 即时全成 → 乐观更新净仓 (one-way 合约: 不触网, 持仓立即可见)。
        let ack = OrderAck {
            exchange_order_id: "EX-1".into(),
            client_order_id: "g-1".into(),
            pair: "ETHUSDT".into(),
            side: OrderSide::Buy,
            price: dec!(100),
            size: dec!(1),
            filled_size: dec!(1),
            status: OrderStatus::Filled,
        };
        handle_order_result(
            OrderResultMsg {
                intent: OrderIntent {
                    cid: "g-1".into(),
                    pair: "ETHUSDT".into(),
                    side: OrderSide::Buy,
                    size: dec!(1),
                },
                result: Ok(ack),
                latency_us: 42,
                source: OrderResultSource::Submitted,
            },
            &mut ctx,
            &mut strategy,
            &mut outcome,
            None,
            "t-or",
            RunMode::Demo,
            &(ex.clone() as Arc<dyn Exchange>),
            &market,
            "ETHUSDT",
            true,
            false,
            0.15,
            None,
            &mut registry,
            &mut latency,
            &mut submitter,
        )
        .await;
        let pos = ctx.position("ETHUSDT").expect("乐观更新后净仓可见");
        assert_eq!((pos.side, pos.size, pos.entry_price), (OrderSide::Buy, dec!(1), dec!(100)));
        assert_eq!(latency.len(), 1, "真实往返计入样本");

        // ② 传输失败 → 「结果未知」入账 + order_errors 计数。
        handle_order_result(
            OrderResultMsg {
                intent: OrderIntent {
                    cid: "g-2".into(),
                    pair: "ETHUSDT".into(),
                    side: OrderSide::Sell,
                    size: dec!(0.5),
                },
                result: Err(CoreError::Exchange("timeout".into())),
                latency_us: 7,
                source: OrderResultSource::Submitted,
            },
            &mut ctx,
            &mut strategy,
            &mut outcome,
            None,
            "t-or",
            RunMode::Demo,
            &(ex.clone() as Arc<dyn Exchange>),
            &market,
            "ETHUSDT",
            true,
            false,
            0.15,
            None,
            &mut registry,
            &mut latency,
            &mut submitter,
        )
        .await;
        assert_eq!(outcome.order_errors, 1);
        assert_eq!(registry.counts().unknown, 1, "传输失败必须列结果未知");
        assert_eq!(registry.unknowns()[0].client_order_id_hint, "g-2");

        // ③ 本地拒单 (未走网络) → 不计往返样本, 拒单回传策略。
        let rejected = OrderAck {
            exchange_order_id: String::new(),
            client_order_id: "g-3".into(),
            pair: "ETHUSDT".into(),
            side: OrderSide::Buy,
            price: dec!(100),
            size: dec!(1),
            filled_size: Decimal::ZERO,
            status: OrderStatus::Rejected,
        };
        handle_order_result(
            OrderResultMsg {
                intent: OrderIntent {
                    cid: "g-3".into(),
                    pair: "ETHUSDT".into(),
                    side: OrderSide::Buy,
                    size: dec!(1),
                },
                result: Ok(rejected),
                latency_us: 0,
                source: OrderResultSource::LocalReject,
            },
            &mut ctx,
            &mut strategy,
            &mut outcome,
            None,
            "t-or",
            RunMode::Demo,
            &(ex.clone() as Arc<dyn Exchange>),
            &market,
            "ETHUSDT",
            true,
            false,
            0.15,
            None,
            &mut registry,
            &mut latency,
            &mut submitter,
        )
        .await;
        assert_eq!(outcome.rejections, 1);
        // 样本仍是 ①② 两笔 (本地拒单无网络, 不追加)。
        assert_eq!(latency.len(), 2, "本地拒单不计往返样本");
    }

    /// v4 并发护栏: 在途满 → 排队; 结果回灌后 drain (提交管道保持满载, 不丢单)。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_submitter_inflight_cap_and_drain() {
        struct SlowAckExchange;
        #[async_trait::async_trait]
        impl Exchange for SlowAckExchange {
            fn name(&self) -> &'static str {
                "slow"
            }
            async fn get_markets(&self) -> CoreResult<Vec<Market>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_klines(&self, _: &str, _: &str, _: u32) -> CoreResult<Vec<Kline>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_orderbook(&self, _: &str, _: u32) -> CoreResult<ricow_core::OrderBook> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn place_order(&self, req: OrderRequest) -> CoreResult<OrderAck> {
                Ok(OrderAck {
                    exchange_order_id: "EX".into(),
                    client_order_id: req.client_order_id,
                    pair: req.pair,
                    side: req.side,
                    price: dec!(1),
                    size: req.size,
                    filled_size: Decimal::ZERO,
                    status: OrderStatus::Open,
                })
            }
            async fn cancel_order(&self, _: &str, _: &str) -> CoreResult<()> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_open_orders(&self, _: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
                Ok(Vec::new())
            }
            async fn get_balance(&self, _: &str) -> CoreResult<Balance> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_position(&self, _: &str) -> CoreResult<Option<Position>> {
                Ok(None)
            }
            async fn subscribe_orderbook(
                &self,
                _: &str,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>>
            {
                Ok(Box::pin(futures::stream::pending()))
            }
            async fn subscribe_user_events(
                &self,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let (otx, mut orx) = tokio::sync::mpsc::unbounded_channel::<OrderResultMsg>();
        let mut submitter = LiveSubmitter::new(otx, 2);
        let ex = Arc::new(SlowAckExchange);
        for i in 0..5 {
            let req = OrderRequest::new_limit(
                "ETHUSDT",
                OrderSide::Buy,
                dec!(100),
                Decimal::from(i + 1),
            );
            submitter.enqueue(ex.clone() as Arc<dyn Exchange>, req);
        }
        assert_eq!(submitter.inflight.len(), 2, "在途上限生效");
        assert_eq!(submitter.queued.len(), 3, "超限进队列");

        // 收 5 笔回灌, 每笔后模拟 drain (on_result_arrived 自动排队提交)。
        let mut got = 0;
        while got < 5 {
            let msg = tokio::time::timeout(Duration::from_secs(5), orx.recv())
                .await
                .expect("第 {got} 笔结果应回灌")
                .expect("通道存活");
            submitter.on_result_arrived(&msg.intent.cid);
            got += 1;
        }
        assert!(submitter.inflight.is_empty() && submitter.queued.is_empty(), "全部提交并回灌");
    }

    /// 审核 F3: 排队同样有上限 —— 超限订单本地拒单回灌 (确定未发出), 不无界积压。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_submitter_queue_cap_rejects_overflow() {
        struct AckExchange;
        #[async_trait::async_trait]
        impl Exchange for AckExchange {
            fn name(&self) -> &'static str {
                "ack"
            }
            async fn get_markets(&self) -> CoreResult<Vec<Market>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_klines(&self, _: &str, _: &str, _: u32) -> CoreResult<Vec<Kline>> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_orderbook(&self, _: &str, _: u32) -> CoreResult<ricow_core::OrderBook> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn place_order(&self, req: OrderRequest) -> CoreResult<OrderAck> {
                Ok(OrderAck {
                    exchange_order_id: "EX".into(),
                    client_order_id: req.client_order_id,
                    pair: req.pair,
                    side: req.side,
                    price: dec!(1),
                    size: req.size,
                    filled_size: Decimal::ZERO,
                    status: OrderStatus::Open,
                })
            }
            async fn cancel_order(&self, _: &str, _: &str) -> CoreResult<()> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_open_orders(&self, _: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
                Ok(Vec::new())
            }
            async fn get_balance(&self, _: &str) -> CoreResult<Balance> {
                Err(CoreError::InvalidArgument("n/a".into()))
            }
            async fn get_position(&self, _: &str) -> CoreResult<Option<Position>> {
                Ok(None)
            }
            async fn subscribe_orderbook(
                &self,
                _: &str,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>>
            {
                Ok(Box::pin(futures::stream::pending()))
            }
            async fn subscribe_user_events(
                &self,
            ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let (otx, mut orx) = tokio::sync::mpsc::unbounded_channel::<OrderResultMsg>();
        // 在途 1 + 排队上限: 再多一笔必须被拒 (不占 inflight/queued)。
        let mut submitter = LiveSubmitter::new(otx, 1);
        let ex = Arc::new(AckExchange);
        let total = 1 + MAX_QUEUED_ORDERS + 2;
        for i in 0..total {
            let mut req =
                OrderRequest::new_limit("ETHUSDT", OrderSide::Buy, dec!(100), Decimal::ONE);
            req.client_order_id = format!("q-{i}");
            submitter.enqueue(ex.clone() as Arc<dyn Exchange>, req);
        }
        assert_eq!(submitter.inflight.len(), 1);
        assert_eq!(submitter.queued.len(), MAX_QUEUED_ORDERS, "排队不超上限");

        // 回灌侧: 只有 1 笔真实提交 (在途) + 2 笔溢出拒单; 排队 64 笔未 drain 不回灌。
        let mut rejects = 0;
        let mut submitted = 0;
        for _ in 0..3 {
            let msg = tokio::time::timeout(Duration::from_secs(5), orx.recv())
                .await
                .expect("结果应回灌")
                .expect("通道存活");
            match msg.source {
                OrderResultSource::QueueOverflow => {
                    rejects += 1;
                    let ack = msg.result.expect("溢出拒单为 Ok(Rejected)");
                    assert_eq!(ack.status, OrderStatus::Rejected);
                }
                _ => submitted += 1,
            }
        }
        assert_eq!(rejects, 2, "溢出两笔本地拒单");
        assert_eq!(submitted, 1, "仅在途一笔真实提交");
    }

    // ---- v4: dry-run 统一回灌通道离线冒烟 (不触网: 本地替身行情 + 探测策略) ----

    static PROBE_UPDATES: std::sync::Mutex<Vec<(u64, String)>> = std::sync::Mutex::new(Vec::new());

    /// 探测策略: tick1 撤单+限价买, tick3 再撤单; `on_order_update` 记录
    /// (送达时已完成的 tick 数, 状态) —— 验证 v4 回灌通道送达**完整且时序合理**
    /// (tick1 的 ack 不早于 tick1 完成、tick3 收尾 ack 不丢)。
    #[derive(Default)]
    struct TimingProbe {
        tick: u64,
    }
    impl ricow_strategy::Strategy for TimingProbe {
        fn on_tick(&mut self, _ctx: &mut dyn ricow_strategy::Context) -> Vec<OrderRequest> {
            self.tick += 1;
            if self.tick == 1 {
                let mut cancel =
                    OrderRequest::new_limit("ETHUSDT", OrderSide::Buy, dec!(1), dec!(1));
                cancel.action = OrderAction::CancelPending;
                return vec![
                    cancel,
                    OrderRequest::new_limit("ETHUSDT", OrderSide::Buy, dec!(100), dec!(1)),
                ];
            }
            if self.tick == 3 {
                let mut cancel =
                    OrderRequest::new_limit("ETHUSDT", OrderSide::Buy, dec!(1), dec!(1));
                cancel.action = OrderAction::CancelPending;
                return vec![cancel];
            }
            Vec::new()
        }
        fn on_order_update(&mut self, _ctx: &mut dyn ricow_strategy::Context, upd: OrderUpdate) {
            PROBE_UPDATES.lock().unwrap().push((self.tick, format!("{:?}", upd.status)));
        }
    }

    struct ProbeResolver;
    impl ricow_strategy::StrategyResolver for ProbeResolver {
        fn create(&self, t: &str, _c: &StrategyConfig) -> CoreResult<Box<dyn Strategy>> {
            if t == "probe_timing" {
                PROBE_UPDATES.lock().unwrap().clear();
                Ok(Box::new(TimingProbe::default()))
            } else {
                Err(CoreError::InvalidArgument(format!("未知策略: {t}")))
            }
        }
    }

    /// 替身行情: 预置帧序列回放, 放完即流结束 (主循环自然退出, 无需停机信号)。
    struct PacedFeedExchange {
        frames: Vec<ricow_core::OrderBookUpdate>,
    }

    #[async_trait::async_trait]
    impl Exchange for PacedFeedExchange {
        fn name(&self) -> &'static str {
            "paced"
        }
        async fn get_markets(&self) -> CoreResult<Vec<Market>> {
            Err(CoreError::InvalidArgument("n/a".into()))
        }
        async fn get_klines(&self, _: &str, _: &str, _: u32) -> CoreResult<Vec<Kline>> {
            Err(CoreError::InvalidArgument("n/a".into()))
        }
        async fn get_orderbook(&self, _: &str, _: u32) -> CoreResult<ricow_core::OrderBook> {
            Err(CoreError::InvalidArgument("n/a".into()))
        }
        async fn place_order(&self, _: OrderRequest) -> CoreResult<OrderAck> {
            Err(CoreError::InvalidArgument("dry run 虚拟撮合不应触网".into()))
        }
        async fn cancel_order(&self, _: &str, _: &str) -> CoreResult<()> {
            Err(CoreError::InvalidArgument("dry run 虚拟撮合不应触网".into()))
        }
        async fn get_open_orders(&self, _: &str) -> CoreResult<Vec<ricow_core::OrderInfo>> {
            Ok(Vec::new())
        }
        async fn get_balance(&self, _: &str) -> CoreResult<Balance> {
            Err(CoreError::InvalidArgument("n/a".into()))
        }
        async fn get_position(&self, _: &str) -> CoreResult<Option<Position>> {
            Ok(None)
        }
        async fn subscribe_orderbook(
            &self,
            _: &str,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = ricow_core::OrderBookUpdate> + Send>>> {
            Ok(Box::pin(futures::stream::iter(self.frames.clone())))
        }
        async fn subscribe_user_events(
            &self,
        ) -> CoreResult<Pin<Box<dyn Stream<Item = UserEvent> + Send>>> {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    fn frame(ask: Decimal, bid: Decimal) -> ricow_core::OrderBookUpdate {
        ricow_core::OrderBookUpdate {
            pair: "ETHUSDT".into(),
            bids: vec![ricow_core::PriceLevel { price: bid, size: dec!(10) }],
            asks: vec![ricow_core::PriceLevel { price: ask, size: dec!(10) }],
            timestamp: Utc::now(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_dry_run_unified_ack_channel_smoke() {
        ricow_strategy::set_resolver(&ProbeResolver);
        let mut config = test_config("t-dry", "ETHUSDT");
        config.strategy_type = "probe_timing".into();
        let exchange = Arc::new(PacedFeedExchange {
            frames: vec![frame(dec!(101), dec!(99)), frame(dec!(99.5), dec!(99)), frame(dec!(99.5), dec!(99))],
        });
        let initial = Balance { asset: "USDT".into(), free: dec!(10000), locked: Decimal::ZERO };

        let outcome =
            Engine.run_dry_run(config, exchange, initial, None, None, None).await.expect("dry run");

        assert_eq!(outcome.ticks, 3, "三帧行情 → 三拍决策");
        assert_eq!(outcome.fills, 1, "tick1 挂买@100, 第二帧 ask 99.5 穿越 → 恰一笔虚拟成交");
        assert_eq!(outcome.orders_submitted, 3, "撤单指令×2 + 限价买×1");
        let updates = PROBE_UPDATES.lock().unwrap().clone();
        assert_eq!(updates.len(), 2, "两条撤单 ack 都必须经回灌通道送达策略 (收尾不丢)");
        assert!(updates.iter().all(|(_, s)| s == "Cancelled"), "{updates:?}");
        assert_eq!(updates[0].0, 1, "tick1 的 ack 在 tick1 完成后、tick2 决策前送达 (延迟一拍语义)");
        assert_eq!(updates[1].0, 3, "最后一拍的 ack 在停机清理前回灌, 不静默丢失");
    }
}
