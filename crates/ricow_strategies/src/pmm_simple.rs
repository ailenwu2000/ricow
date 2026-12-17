//! 合约纯做市 (Rust 原生): 迁移自 hummingbot V2 `pmm_simple` controller。
//!
//! 以中间价为中心, 买侧按 spreads 逐档向下、卖侧逐档向上挂限价单; 每档同一时刻至多
//! 一张入场单。入场成交后该档进入 holding: 挂止盈限价单 (maker), 并在每次决策时监控
//! 止损 / 限时 / 移动止损 (触发即市价平仓)。入场挂单超过刷新周期未成交 → 全撤重挂
//! (按最新 mid); 执行器退出后该档冷却 cooldown_time 再进场。
//!
//! 持仓模式固定 hedge: 买侧执行器全部作用于 long 腿, 卖侧全部作用于 short 腿,
//! 两腿独立记账互不串扰 (one-way 净仓下反向执行器的平仓单会先冲抵另一侧开仓, 逐档账本失真)。
//!
//! 计时参数 (刷新/冷却/限时) 以 UTC 墙钟为锚: 实盘按盘口帧驱动 (每秒至多决策一次),
//! 回测按 1s K 线推进, 两端同一口径。

use std::collections::HashMap;

use ricow_core::{
    CoreResult, OrderAction, OrderFill, OrderRequest, OrderSide, OrderStatus, OrderType,
    OrderUpdate,
};
use ricow_strategy::{Context, Strategy, StrategyConfig};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::manifest::{ManifestParam, ParamType, StrategyManifest};
use ricow_strategy::ConfigValue;

/// 档位状态。
const ST_QUOTING: u8 = 0;
const ST_HOLDING: u8 = 1;
const ST_COOLDOWN: u8 = 2;
/// 屏障已触发、平仓单已出、等待成交回执 (盈亏与账本在回执中入账)。
const ST_CLOSING: u8 = 3;

/// 订单归属标签前缀 (client_order_id 含 "pmm-" 即本策略订单;
/// 实盘引擎会加 `<策略名>-` 前缀, 解析按子串匹配)。
/// 字符集限定字母数字+'-': 币安 clientOrderId 仅允许字母数字与 '-'/'_' (align.rs)。
const TAG: &str = "pmm";

/// 解析本策略订单标签: "pmm-{role}-{leg}-{level}" → (角色 0=入场/1=止盈/2=平仓, 买腿?, 档位)。
/// 用 rfind: 实盘引擎前缀即策略名 "pmm_simple_futures-", 首个 "pmm" 会落在前缀内。
fn parse_tag(cid: &str) -> Option<(u8, bool, usize)> {
    let idx = cid.rfind("pmm-")?;
    let mut it = cid[idx + 4..].split('-');
    let role = match it.next()? {
        "e" => 0u8,
        "t" => 1,
        "c" => 2,
        _ => return None,
    };
    let leg = it.next()?;
    let lvl: usize = it.next()?.parse().ok()?;
    Some((role, leg == "b", lvl))
}

/// 单档执行器状态。
#[derive(Clone, Copy, Default)]
struct Level {
    state: u8,
    /// 入场成交价 (holding 时有效)。
    entry_px: f64,
    /// 未退出持仓量 (支持部分止盈后余量)。
    entry_qty: f64,
    /// 入场成交时间 (秒, UTC)。
    entry_ts: i64,
    /// holding 期间价格峰值 (多头=最高, 空头=最低), 移动止损锚。
    peak_px: f64,
    /// 冷却截止 (秒, UTC)。
    cooldown_until: i64,
    /// 平仓原因 (CLOSING 在途时有效): 0=无 1=市价止盈 2=止损 3=限时 4=移动止损。
    /// 屏障计数在平仓成交回执按此入账, 防拒单重试重复计数。
    close_reason: u8,
}

/// 策略参数快照 (on_init 读取一次, 与清单默认一致)。
#[derive(Clone)]
struct Params {
    total_amount_quote: f64,
    buy_spreads: Vec<f64>,
    sell_spreads: Vec<f64>,
    buy_amounts: Vec<f64>,
    sell_amounts: Vec<f64>,
    spread_abs: bool,
    refresh_secs: i64,
    cooldown_secs: i64,
    take_profit: f64,
    tp_market: bool,
    stop_loss: f64,
    time_limit: i64,
    trail_enabled: bool,
    trail_activation: f64,
    trail_delta: f64,
}

/// 档位间距 (挂单价与 mid 的绝对价差, USDT)。
fn level_offset(p: &Params, is_buy: bool, i: usize, mid: f64) -> f64 {
    let s = if is_buy { p.buy_spreads.get(i).copied() } else { p.sell_spreads.get(i).copied() };
    match s {
        Some(v) if v > 0.0 => {
            if p.spread_abs {
                v
            } else {
                v * mid
            }
        }
        _ => 0.0,
    }
}

/// 档位金额权重列表 → 每档 USDT 名义 (归一化到 total_amount_quote)。
fn level_amounts(weights: &[f64], total: f64) -> Vec<f64> {
    let sum: f64 = weights.iter().filter(|w| **w > 0.0).sum();
    if sum <= 0.0 || total <= 0.0 {
        return vec![];
    }
    weights.iter().map(|w| if *w > 0.0 { total * w / sum } else { 0.0 }).collect()
}

/// 逗号分隔数值列表解析 (非正数/非法项丢弃)。
fn parse_list(s: &str) -> Vec<f64> {
    s.split(',')
        .filter_map(|t| t.trim().parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .collect()
}

/// 策略实现。
#[derive(Default)]
pub struct PmmSimpleFutures {
    quote_asset: String,
    params: Option<Params>,
    built: bool,
    halted: bool,
    cost_checked: bool,
    last_bar_ts: Option<i64>,
    next_refresh_ts: Option<i64>,
    need_rebuild: bool,
    buy_levels: Vec<Level>,
    sell_levels: Vec<Level>,
    // 账本 (自记两腿数量, 与引擎方向仓核对)
    long_qty: f64,
    short_qty: f64,
    ledger_synced: bool,
    // 统计
    entry_buy_count: i64,
    entry_sell_count: i64,
    tp_count: i64,
    sl_count: i64,
    timeout_count: i64,
    trail_count: i64,
    refresh_count: i64,
    quote_captured: f64,
    close_pnl: f64,
    m_fee: f64,
    skip_notional: i64,
    max_active: i64,
    liq_count: i64,
    liq_pnl: f64,
    last_price: f64,
    cash0: f64,
    // 停摆可观测性 (距上次成交, 单位 = 主时钟 bar)
    stall_bars: i64,
    interval_secs: i64,
    stall_bar_key: Option<i64>,
    last_fill_ts: Option<i64>,
    stall_warned_at: Option<i64>,
    reject_streak: i64,
    backoff_until: i64,
    last_reject_ts: i64,
    // 状态持久化与日志
    state: HashMap<String, String>,
    restored: HashMap<String, String>,
    logs: Vec<String>,
}

// ---- ctx 读取助手 ----

pub(crate) fn num(ctx: &dyn Context, key: &str, dflt: f64) -> f64 {
    let v = match ctx.config().params.get(key) {
        Some(ConfigValue::Float(f)) => Some(*f),
        Some(ConfigValue::Integer(i)) => Some(*i as f64),
        Some(ConfigValue::String(s)) => s.parse::<f64>().ok(),
        _ => None,
    };
    match v {
        Some(v) if v != 0.0 => v,
        _ => dflt,
    }
}

/// 允许 0 为合法值的数值读取 (0 = 禁用类参数必须走此通道)。
fn num_zeroable(ctx: &dyn Context, key: &str, dflt: f64) -> f64 {
    match ctx.config().params.get(key) {
        Some(ConfigValue::Float(f)) => *f,
        Some(ConfigValue::Integer(i)) => *i as f64,
        Some(ConfigValue::String(s)) => s.parse::<f64>().unwrap_or(dflt),
        _ => dflt,
    }
}

pub(crate) fn cfg_str<'a>(ctx: &'a dyn Context, key: &str) -> &'a str {
    ctx.config().get_str(key).unwrap_or("")
}

pub(crate) fn interval_secs(tf: &str) -> i64 {
    ricow_strategy::tf_ms_of(tf).map_or(1, |ms| (ms / 1000).max(1))
}

pub(crate) fn f64_of(d: Option<Decimal>) -> f64 {
    d.and_then(|v| v.to_f64()).unwrap_or(0.0)
}

fn dec(v: f64) -> Option<Decimal> {
    Decimal::from_f64_retain(v)
}

/// 撤该 pair 全部在途挂单 (重挂周期/停机/爆仓共用)。
fn cancel_pending(pair: &str) -> OrderRequest {
    OrderRequest {
        client_order_id: String::new(),
        pair: pair.to_string(),
        side: OrderSide::Buy,
        order_type: OrderType::Limit,
        price: None,
        size: Decimal::ZERO,
        reduce_only: false,
        position_side: None,
        action: OrderAction::CancelPending,
        time_in_force: None,
        replace: None,
    }
}

/// 入场限价单 (hedge 方向仓: 买开 long / 卖开 short)。
fn entry_limit(pair: &str, is_buy: bool, level: usize, px: f64, qty: f64) -> Option<OrderRequest> {
    let mut r = OrderRequest::new_limit(
        pair,
        if is_buy { OrderSide::Buy } else { OrderSide::Sell },
        dec(px)?,
        dec(qty)?,
    );
    r.client_order_id = format!("{TAG}-e-{}-{level}", if is_buy { "b" } else { "s" });
    r.position_side = Some(if is_buy { "long".into() } else { "short".into() });
    Some(r)
}

/// 止盈限价单 (reduce_only 平所属腿)。
fn tp_limit(
    pair: &str,
    is_buy: bool,
    level: usize,
    px: f64,
    qty: f64,
) -> Option<OrderRequest> {
    let mut r = OrderRequest::new_limit(
        pair,
        if is_buy { OrderSide::Sell } else { OrderSide::Buy },
        dec(px)?,
        dec(qty)?,
    );
    r.client_order_id = format!("{TAG}-t-{}-{level}", if is_buy { "b" } else { "s" });
    r.position_side = Some(if is_buy { "long".into() } else { "short".into() });
    r.reduce_only = true;
    Some(r)
}

/// 屏障平仓市价单 (reduce_only 平所属腿; 标签带档位号保证同批次 cid 唯一)。
fn close_market(pair: &str, is_buy: bool, level: usize, qty: f64) -> Option<OrderRequest> {
    let mut r = OrderRequest::new_market(
        pair,
        if is_buy { OrderSide::Sell } else { OrderSide::Buy },
        dec(qty)?,
    );
    r.client_order_id = format!("{TAG}-c-{}-{level}", if is_buy { "b" } else { "s" });
    r.position_side = Some(if is_buy { "long".into() } else { "short".into() });
    r.reduce_only = true;
    Some(r)
}

impl PmmSimpleFutures {
    fn log(&mut self, ctx: &dyn Context, msg: String) {
        ctx.log(&msg);
        self.logs.push(msg);
    }

    fn pos_size(&self, ctx: &dyn Context, pair: &str, side: OrderSide) -> f64 {
        ctx.position_directional(pair, side).map(|p| p.size.to_f64().unwrap_or(0.0)).unwrap_or(0.0)
    }

    fn state_get(&self, key: &str) -> Option<&String> {
        self.state.get(key)
    }

    fn state_set(&mut self, key: &str, value: String) {
        self.state.insert(key.to_string(), value);
    }

    /// 执行器计数 (holding 档数, 买卖两侧)。
    fn active_executors(&self) -> i64 {
        self.buy_levels
            .iter()
            .chain(self.sell_levels.iter())
            .filter(|l| l.state == ST_HOLDING)
            .count() as i64
    }

    fn save_state(&mut self) {
        self.state_set("built", if self.built { "1" } else { "0" }.to_string());
        let rows = |levels: &[Level]| {
            levels
                .iter()
                .map(|l| {
                    format!(
                        "{}|{:.10}|{:.10}|{}|{:.10}|{}|{}",
                        l.state, l.entry_px, l.entry_qty, l.entry_ts, l.peak_px, l.cooldown_until,
                        l.close_reason
                    )
                })
                .collect::<Vec<_>>()
                .join(";")
        };
        self.state_set("buy_levels", rows(&self.buy_levels));
        self.state_set("sell_levels", rows(&self.sell_levels));
        self.state_set("long_qty", format!("{:.10}", self.long_qty));
        self.state_set("short_qty", format!("{:.10}", self.short_qty));
        self.state_set("cash0", format!("{:.10}", self.cash0));
        if let Some(t) = self.next_refresh_ts {
            self.state_set("next_refresh_ts", format!("{t}"));
        }
        self.state_set("entry_buy_count", format!("{}", self.entry_buy_count));
        self.state_set("entry_sell_count", format!("{}", self.entry_sell_count));
        self.state_set("tp_count", format!("{}", self.tp_count));
        self.state_set("sl_count", format!("{}", self.sl_count));
        self.state_set("timeout_count", format!("{}", self.timeout_count));
        self.state_set("trail_count", format!("{}", self.trail_count));
        self.state_set("refresh_count", format!("{}", self.refresh_count));
        self.state_set("quote_captured", format!("{:.10}", self.quote_captured));
        self.state_set("close_pnl", format!("{:.10}", self.close_pnl));
        self.state_set("m_fee", format!("{:.10}", self.m_fee));
        self.state_set("liq_count", format!("{}", self.liq_count));
        self.state_set("liq_pnl", format!("{:.10}", self.liq_pnl));
        self.state_set("halted", if self.halted { "1" } else { "0" }.to_string());
        if let Some(t) = self.last_fill_ts {
            self.state_set("last_fill_ts", format!("{t}"));
        }
    }

    fn restore_levels(s: Option<&String>) -> Vec<Level> {
        s.map(|raw| {
            raw.split(';')
                .filter_map(|row| {
                    let mut it = row.split('|');
                    let (Some(st), Some(ep), Some(eq), Some(ts), Some(pk), Some(cu), cr) = (
                        it.next().and_then(|v| v.parse::<u8>().ok()),
                        it.next().and_then(|v| v.parse::<f64>().ok()),
                        it.next().and_then(|v| v.parse::<f64>().ok()),
                        it.next().and_then(|v| v.parse::<i64>().ok()),
                        it.next().and_then(|v| v.parse::<f64>().ok()),
                        it.next().and_then(|v| v.parse::<i64>().ok()),
                        it.next().and_then(|v| v.parse::<u8>().ok()).unwrap_or(0),
                    ) else {
                        return None;
                    };
                    // 续接时 CLOSING 档的平仓单已随重启失效 (引擎启动撤销遗留挂单),
                    // 回执永不到来 → 回退 HOLDING 由屏障再判定重平。
                    let st = if st == ST_CLOSING { ST_HOLDING } else { st };
                    Some(Level {
                        state: st,
                        entry_px: ep,
                        entry_qty: eq,
                        entry_ts: ts,
                        peak_px: pk,
                        cooldown_until: cu,
                        close_reason: cr,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// 全撤重挂: 撤 pair 全部挂单 → 重铺报价梯 + holding 档的止盈单。
    /// (策略层无单号级撤单通道, 重挂周期即整体换梯 —— 与原文"周期撤单重挂"语义一致。)
    /// 入场单始终按当前 mid 重锚 (防旧价穿越现价变成追单)。
    /// periodic=true 额外推进刷新计时; false (屏障/拒单触发) 计时不动 ——
    /// 报价新鲜度与刷新周期解耦: 事件可即时重铺, 但周期刷新仍按自己的锚点到期。
    fn rebuild(&mut self, ctx: &mut dyn Context, now: i64, mid: f64, periodic: bool) -> Vec<OrderRequest> {
        let Some(p) = self.params.clone() else { return vec![] };
        let pair = cfg_str(ctx, "pair").to_string();
        let min_notional = num(ctx, "min_notional", 5.0);
        let buy_amt = level_amounts(&p.buy_amounts, p.total_amount_quote);
        let sell_amt = level_amounts(&p.sell_amounts, p.total_amount_quote);

        let mut orders = vec![cancel_pending(&pair)];
        let mut placed = 0usize;
        let mut buys = std::mem::take(&mut self.buy_levels);
        let mut sells = std::mem::take(&mut self.sell_levels);
        for (is_buy, levels, amts) in
            [(true, &mut buys, &buy_amt), (false, &mut sells, &sell_amt)]
        {
            for (i, lv) in levels.iter_mut().enumerate() {
                let Some(amount) = amts.get(i).copied().filter(|a| *a > 0.0) else { continue };
                match lv.state {
                    ST_HOLDING => {
                        // 止盈挂单 (LIMIT 单型时; MARKET 单型由 on_tick 屏障判定平仓)。
                        if p.take_profit > 0.0 && !p.tp_market && lv.entry_qty > 0.0 {
                            let tp_px = if is_buy {
                                lv.entry_px * (1.0 + p.take_profit)
                            } else {
                                lv.entry_px * (1.0 - p.take_profit)
                            };
                            if let Some(o) = tp_limit(&pair, is_buy, i, tp_px, lv.entry_qty) {
                                orders.push(o);
                                placed += 1;
                            }
                        }
                        continue; // holding 档不再挂入场单
                    }
                    ST_COOLDOWN => {
                        if now >= lv.cooldown_until {
                            lv.state = ST_QUOTING;
                        } else {
                            continue;
                        }
                    }
                    ST_CLOSING => continue, // 平仓单在途, 等回执
                    _ => {}
                }
                // lv.state == ST_QUOTING: 挂入场单 (按当前 mid 重锚)。
                let off = level_offset(&p, is_buy, i, mid);
                if off <= 0.0 {
                    continue;
                }
                let px = if is_buy { mid - off } else { mid + off };
                if px <= 0.0 {
                    continue;
                }
                let qty = amount / px;
                if qty * px < min_notional {
                    self.skip_notional += 1;
                    continue;
                }
                if let Some(o) = entry_limit(&pair, is_buy, i, px, qty) {
                    orders.push(o);
                    placed += 1;
                }
            }
        }

        self.buy_levels = buys;
        self.sell_levels = sells;
        self.refresh_count += 1;
        if periodic {
            self.next_refresh_ts = Some(now + p.refresh_secs);
        }
        self.need_rebuild = false;
        self.save_state();
        let msg = format!(
            "[pmm_simple_futures] 重挂 #{}: mid={:.4} 挂单 {} 张 (holding {} 档)",
            self.refresh_count,
            mid,
            placed,
            self.active_executors()
        );
        self.log(ctx, msg);
        orders
    }

    /// 退出屏障判定 (每次决策): 止损 / 限时 / 移动止损 / 市价止盈单型。
    /// 触发即市价平仓 + 进入冷却 + 置重挂 (清掉残留止盈挂单)。
    fn check_exits(&mut self, ctx: &mut dyn Context, now: i64, price: f64) -> Vec<OrderRequest> {
        let Some(p) = self.params.clone() else { return vec![] };
        let pair = cfg_str(ctx, "pair").to_string();
        let mut orders = Vec::new();
        let mut fired = false;
        let mut buys = std::mem::take(&mut self.buy_levels);
        let mut sells = std::mem::take(&mut self.sell_levels);
        for (is_buy, levels) in [(true, &mut buys), (false, &mut sells)]
        {
            for (i, lv) in levels.iter_mut().enumerate() {
                if lv.state != ST_HOLDING || lv.entry_qty <= 0.0 || lv.entry_px <= 0.0 {
                    continue;
                }
                // 峰值跟踪 (只收紧不回退)。
                lv.peak_px =
                    if is_buy { lv.peak_px.max(price) } else { if lv.peak_px <= 0.0 { price } else { lv.peak_px.min(price) } };
                let dir = if is_buy { 1.0 } else { -1.0 };
                let mut reason: Option<&str> = None;
                if p.stop_loss > 0.0
                    && (price - lv.entry_px) * dir <= -p.stop_loss * lv.entry_px
                {
                    reason = Some("止损");
                } else if p.time_limit > 0 && now - lv.entry_ts >= p.time_limit {
                    reason = Some("限时");
                } else if p.trail_enabled && lv.peak_px > 0.0 {
                    let profit = (lv.peak_px - lv.entry_px) * dir / lv.entry_px;
                    let retrace = (lv.peak_px - price) * dir / lv.entry_px;
                    if profit >= p.trail_activation && retrace >= p.trail_delta {
                        reason = Some("移动止损");
                    }
                }
                if reason.is_none() && p.take_profit > 0.0 && p.tp_market {
                    let profit = (price - lv.entry_px) * dir / lv.entry_px;
                    if profit >= p.take_profit {
                        reason = Some("市价止盈");
                    }
                }
                let Some(r) = reason else { continue };
                // 账本/盈亏/计数全部延迟到平仓成交回执: 按实际 fill_price/fill_size 入账,
                // 拒单回退再触发不会重复计数 (消除决策价统计漂移与拒单重复累加)。
                if let Some(o) = close_market(&pair, is_buy, i, lv.entry_qty) {
                    orders.push(o);
                }
                let msg = format!(
                    "[pmm_simple_futures] {r}平仓: {} {:.6} @ ~{:.4} (入场 {:.4})",
                    if is_buy { "long" } else { "short" },
                    lv.entry_qty,
                    price,
                    lv.entry_px
                );
                self.log(ctx, msg);
                lv.state = ST_CLOSING;
                lv.close_reason = match r {
                    "市价止盈" => 1,
                    "止损" => 2,
                    "限时" => 3,
                    _ => 4,
                };
                fired = true;
            }
        }
        self.buy_levels = buys;
        self.sell_levels = sells;
        if fired {
            self.need_rebuild = true;
        }
        orders
    }

    /// 从持久化状态恢复 (返回是否恢复了运行中状态)。
    fn state_restore_applied(&mut self, ctx: &mut dyn Context) -> bool {
        self.state = self.restored.clone();
        if self.state_get("built").map(|s| s == "1") != Some(true) {
            return false;
        }
        // 恢复档位与账本, 但置 built=false: 首个 tick 走 !built 对账分支
        // (以引擎为真值同步账本 + 全撤重铺), 防停机期间交易所侧成交被强平兜底误判。
        self.built = false;
        self.buy_levels = Self::restore_levels(self.state_get("buy_levels"));
        self.sell_levels = Self::restore_levels(self.state_get("sell_levels"));
        // 档数必须与当前参数一致 (参数变更后恢复: 放弃旧档位, 重铺)。
        let (nb, ns) = match self.params.as_ref() {
            Some(p) => (p.buy_spreads.len(), p.sell_spreads.len()),
            None => return false,
        };
        if self.buy_levels.len() != nb || self.sell_levels.len() != ns {
            self.log(
                ctx,
                "[pmm_simple_futures] [WARN] 续接档位与参数不符 -> 丢弃旧档位重铺".to_string(),
            );
            self.buy_levels = vec![Level::default(); nb];
            self.sell_levels = vec![Level::default(); ns];
            return false;
        }
        self.long_qty = self.state_get("long_qty").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.short_qty = self.state_get("short_qty").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.cash0 = self.state_get("cash0").and_then(|s| s.parse().ok()).unwrap_or(self.cash0);
        self.next_refresh_ts = self.state_get("next_refresh_ts").and_then(|s| s.parse().ok());
        self.entry_buy_count =
            self.state_get("entry_buy_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.entry_sell_count =
            self.state_get("entry_sell_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.tp_count = self.state_get("tp_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.sl_count = self.state_get("sl_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.timeout_count =
            self.state_get("timeout_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.trail_count = self.state_get("trail_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.refresh_count =
            self.state_get("refresh_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.quote_captured =
            self.state_get("quote_captured").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.close_pnl = self.state_get("close_pnl").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.m_fee = self.state_get("m_fee").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.liq_count = self.state_get("liq_count").and_then(|s| s.parse().ok()).unwrap_or(0);
        self.liq_pnl = self.state_get("liq_pnl").and_then(|s| s.parse().ok()).unwrap_or(0.0);
        self.halted = self.state_get("halted").map(|s| s == "1").unwrap_or(false);
        self.last_fill_ts = self.state_get("last_fill_ts").and_then(|s| s.parse().ok());
        self.log(
            ctx,
            format!(
                "[pmm_simple_futures] 续接: long={:.6} short={:.6} holding={}/{} 档",
                self.long_qty,
                self.short_qty,
                self.buy_levels.iter().filter(|l| l.state == ST_HOLDING).count(),
                self.sell_levels.iter().filter(|l| l.state == ST_HOLDING).count()
            ),
        );
        true
    }
}

impl Strategy for PmmSimpleFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        self.quote_asset = if pair.ends_with("USDT") || pair.ends_with("USDC") {
            pair[pair.len() - 4..].to_string()
        } else {
            "USDT".to_string()
        };
        let interval = {
            let v = cfg_str(ctx, "interval");
            if v.is_empty() {
                "1s".to_string()
            } else {
                v.to_string()
            }
        };
        ctx.need_klines("primary", &interval, 60);
        self.interval_secs = interval_secs(&interval);

        // 杠杆校验 (清单唯一权威: 1~10 默认 1)。
        let leverage = num(ctx, "leverage", 1.0);
        if !(1.0..=10.0).contains(&leverage) {
            self.halted = true;
            let msg = format!(
                "[pmm_simple_futures] [FATAL] 杠杆越界 -> 停机: leverage={leverage:.2} 必须在 1~10 之间"
            );
            self.log(ctx, msg);
            return;
        }

        // 参数装配 (列表参数: 档数 = spreads 列表长度; 权重不足补 1)。
        let warn_dropped = |ctx: &dyn Context, key: &str, raw: &str, kept: usize| {
            let n = raw.split(',').filter(|t| !t.trim().is_empty()).count();
            if n != kept {
                ctx.log(&format!(
                    "[pmm_simple_futures] [WARN] {key} 丢弃 {} 个非法/非正项: '{raw}' (保留 {kept} 项, 档数随之变化)",
                    n - kept
                ));
            }
        };
        let raw_buy = cfg_str(ctx, "buy_spreads").to_string();
        let raw_sell = cfg_str(ctx, "sell_spreads").to_string();
        let raw_bw = cfg_str(ctx, "buy_amounts_pct").to_string();
        let raw_sw = cfg_str(ctx, "sell_amounts_pct").to_string();
        let mut buy_sp = parse_list(&raw_buy);
        let mut sell_sp = parse_list(&raw_sell);
        warn_dropped(ctx, "buy_spreads", &raw_buy, buy_sp.len());
        warn_dropped(ctx, "sell_spreads", &raw_sell, sell_sp.len());
        if buy_sp.is_empty() {
            buy_sp = vec![0.001];
        }
        if sell_sp.is_empty() {
            sell_sp = vec![0.001];
        }
        let mut buy_w = parse_list(&raw_bw);
        let mut sell_w = parse_list(&raw_sw);
        warn_dropped(ctx, "buy_amounts_pct", &raw_bw, buy_w.len());
        warn_dropped(ctx, "sell_amounts_pct", &raw_sw, sell_w.len());
        buy_w.resize(buy_sp.len(), 1.0);
        sell_w.resize(sell_sp.len(), 1.0);
        self.params = Some(Params {
            total_amount_quote: num(ctx, "total_amount_quote", 1000.0),
            buy_spreads: buy_sp,
            sell_spreads: sell_sp,
            buy_amounts: buy_w,
            sell_amounts: sell_w,
            spread_abs: cfg_str(ctx, "spread_mode") == "abs",
            refresh_secs: num(ctx, "executor_refresh_time", 60.0).max(1.0) as i64,
            cooldown_secs: num_zeroable(ctx, "cooldown_time", 15.0).max(0.0) as i64,
            take_profit: num_zeroable(ctx, "take_profit", 0.002),
            tp_market: cfg_str(ctx, "take_profit_order_type").eq_ignore_ascii_case("market"),
            stop_loss: num_zeroable(ctx, "stop_loss", 0.005).max(0.0),
            time_limit: num_zeroable(ctx, "time_limit", 2700.0).max(0.0) as i64,
            trail_enabled: ctx.config().get_bool("trailing_stop_enabled").unwrap_or(false),
            trail_activation: num(ctx, "trailing_activation", 0.001),
            trail_delta: num(ctx, "trailing_delta", 0.0005),
        });
        self.buy_levels = vec![Level::default(); self.params.as_ref().unwrap().buy_spreads.len()];
        self.sell_levels =
            vec![Level::default(); self.params.as_ref().unwrap().sell_spreads.len()];
        self.cash0 = f64_of(ctx.balance(&self.quote_asset));

        // 断点续接: 恢复档位/账本/计数, 恢复后强制重挂。
        if self.state_restore_applied(ctx) {
            self.need_rebuild = true;
        }
        let msg = format!(
            "[pmm_simple_futures] init pair={pair} 主时钟={interval} 总名义(单侧)={:.2} 买档={} 卖档={} \
             间距模式={} 刷新={}s 冷却={}s 止盈={}({}) 止损={} 限时={}s 移动止损={} \
             min_notional={:.2} fee_side={:.4} 杠杆={:.1}",
            self.params.as_ref().unwrap().total_amount_quote,
            self.buy_levels.len(),
            self.sell_levels.len(),
            if self.params.as_ref().unwrap().spread_abs { "abs(USDT)" } else { "pct" },
            self.params.as_ref().unwrap().refresh_secs,
            self.params.as_ref().unwrap().cooldown_secs,
            self.params.as_ref().unwrap().take_profit,
            if self.params.as_ref().unwrap().tp_market { "MARKET" } else { "LIMIT" },
            self.params.as_ref().unwrap().stop_loss,
            self.params.as_ref().unwrap().time_limit,
            self.params.as_ref().unwrap().trail_enabled,
            num(ctx, "min_notional", 5.0),
            num_zeroable(ctx, "fee_side", 0.0002),
            leverage,
        );
        self.log(ctx, msg);
    }

    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.halted {
            return vec![];
        }
        let pair = cfg_str(ctx, "pair").to_string();
        // 决策节流: 每秒至多一次 (实盘盘口帧驱动可达 10Hz, 回测逐 1s bar)。
        let ts = match ctx.now_utc().map(|t| t.timestamp()) {
            Some(v) => v,
            None => return vec![],
        };
        if Some(ts) == self.last_bar_ts {
            return vec![];
        }
        self.last_bar_ts = Some(ts);
        let price = match ctx.price(&pair).and_then(|d| d.to_f64()) {
            Some(p) if p > 0.0 => p,
            _ => return vec![],
        };
        self.last_price = price;

        // 强平兜底: 引擎仓位明显小于自记账本 → 存在未回传的仓位移除
        // (实盘交易所强平成交不带本策略前缀, 被 is_owned 过滤后 LIQ- 分支收不到) → 识别即停机。
        // 仅在首建对账 (引擎为真值) 完成后启用: 续接/重启首 tick 的账本差异属停机期间
        // 正常成交, 由 !built 分支同步, 不得误判为强平。
        if self.built {
            let eng_l = self.pos_size(ctx, &pair, OrderSide::Buy);
            let eng_s = self.pos_size(ctx, &pair, OrderSide::Sell);
            let gap_l = self.long_qty - eng_l;
            let gap_s = self.short_qty - eng_s;
            if gap_l > 1e-6 || gap_s > 1e-6 {
                for (is_long, gap) in [(true, gap_l), (false, gap_s)] {
                    if gap <= 1e-6 {
                        continue;
                    }
                    let (q, n) = if is_long {
                        (self.long_qty, self.buy_levels.iter().map(|l| l.entry_px * l.entry_qty).sum::<f64>())
                    } else {
                        (self.short_qty, self.sell_levels.iter().map(|l| l.entry_px * l.entry_qty).sum::<f64>())
                    };
                    if q > 0.0 {
                        let avg = n / q;
                        self.liq_pnl += if is_long { (price - avg) * gap } else { (avg - price) * gap };
                    }
                    self.liq_count += 1;
                }
                let levels = std::mem::take(&mut self.buy_levels);
                let mut cleared = levels;
                for l in cleared.iter_mut() {
                    if l.state == ST_HOLDING {
                        l.state = ST_QUOTING;
                        l.entry_qty = 0.0;
                    }
                }
                self.buy_levels = cleared;
                let levels = std::mem::take(&mut self.sell_levels);
                let mut cleared = levels;
                for l in cleared.iter_mut() {
                    if l.state == ST_HOLDING {
                        l.state = ST_QUOTING;
                        l.entry_qty = 0.0;
                    }
                }
                self.sell_levels = cleared;
                self.long_qty = eng_l;
                self.short_qty = eng_s;
                self.halted = true;
                self.save_state();
                self.log(
                    ctx,
                    format!(
                        "[pmm_simple_futures] [FATAL] 💥 检测到未回传的仓位移除 (强平兜底): long 缺 {:.6} short 缺 {:.6} @ {:.4} -> 停机不再产单",
                        gap_l.max(0.0),
                        gap_s.max(0.0),
                        price
                    ),
                );
                return vec![cancel_pending(&pair)];
            }
        }

        // 停摆计数 (主时钟 bar 对齐; 锚点缺失只记锚不计数, 防成交后 off-by-one)。
        let bar_key = ts / self.interval_secs.max(1);
        match self.stall_bar_key {
            Some(prev) if bar_key > prev => self.stall_bars += bar_key - prev,
            Some(_) => {}
            None => {}
        }
        self.stall_bar_key = Some(bar_key);
        if let Some(lf) = self.last_fill_ts {
            let now_ms = ts * 1000;
            if now_ms - lf >= 86_400_000
                && self.stall_warned_at.is_none_or(|w| now_ms - w >= 86_400_000)
            {
                self.stall_warned_at = Some(now_ms);
                self.log(
                    ctx,
                    format!(
                        "[pmm_simple_futures] [WARN] 停摆 ≥1 天: 连续 {} 根 bar 无成交 (mid {:.4})",
                        self.stall_bars, price
                    ),
                );
            }
        }

        // 成本门槛自检 (一次): 最内档间距 ≥ 4×单边费率×价格。
        if !self.cost_checked {
            self.cost_checked = true;
            let Some(p) = self.params.as_ref() else { return vec![] };
            let fee_side = num_zeroable(ctx, "fee_side", 0.0002);
            let off = level_offset(p, true, 0, price).min(level_offset(p, false, 0, price));
            let need = 4.0 * fee_side * price;
            if off < need {
                self.halted = true;
                self.save_state();
                self.log(
                    ctx,
                    format!(
                        "[pmm_simple_futures] [FATAL] 成本门槛不满足 -> 停机: 最内档间距={:.6} < \
                         4×fee_side×价格={:.6} (做市毛利为负)",
                        off, need
                    ),
                );
                return vec![];
            }
        }

        // 首次: 以现价为 mid 铺梯。
        if !self.built {
            self.built = true;
            self.last_fill_ts = Some(ts * 1000);
            // 首次挂单前与引擎对账 (实盘重启场景, 引擎为真值)。
            if !self.ledger_synced {
                self.ledger_synced = true;
                let el = self.pos_size(ctx, &pair, OrderSide::Buy);
                let es = self.pos_size(ctx, &pair, OrderSide::Sell);
                if (el - self.long_qty).abs() > 1e-9 || (es - self.short_qty).abs() > 1e-9 {
                    self.log(
                        ctx,
                        format!(
                            "[pmm_simple_futures] [WARN] 两腿对账: 自记 long={:.6}/short={:.6} vs 引擎 \
                             long={:.6}/short={:.6} -> 以引擎为真值",
                            self.long_qty, self.short_qty, el, es
                        ),
                    );
                    self.long_qty = el;
                    self.short_qty = es;
                }
            }
            return self.rebuild(ctx, ts, price, true);
        }

        // 退出屏障 (市价平仓单先行, 随后重挂批次清掉残留止盈挂单)。
        let mut orders = self.check_exits(ctx, ts, price);
        let due = self.next_refresh_ts.map_or(false, |t| ts >= t);
        if due {
            orders.extend(self.rebuild(ctx, ts, price, true));
            self.reject_streak = 0; // 周期重挂归零退避计数
        } else if self.need_rebuild && ts >= self.backoff_until {
            orders.extend(self.rebuild(ctx, ts, price, false));
        }
        let act = self.active_executors();
        if act > self.max_active {
            self.max_active = act;
        }
        orders
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        let px = fill.fill_price.to_f64().unwrap_or(self.last_price);
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);
        let pair = cfg_str(ctx, "pair").to_string();
        let now = ctx.now_utc().map(|t| t.timestamp()).unwrap_or(0);
        let now_ms = now * 1000;
        self.m_fee += fee;

        // 爆仓: 引擎 LIQ- 强平 fill → 停机不再产单, 之后照常记账。
        // 按 fill 指示的腿单独清零 (组合清算可能仅平浮亏侧或逐腿多条 fill)。
        if fill.client_order_id.starts_with("LIQ-") {
            self.liq_count += 1;
            let is_long = fill.client_order_id.ends_with("-long")
                || fill.position_side.as_deref() == Some("long");
            // 损失口径: 强平价 vs 本腿自记加权均价 (负值 = 亏损)。
            let (qty_ref, notional) = if is_long {
                (self.long_qty, self.buy_levels.iter().map(|l| l.entry_px * l.entry_qty).sum::<f64>())
            } else {
                (self.short_qty, self.sell_levels.iter().map(|l| l.entry_px * l.entry_qty).sum::<f64>())
            };
            if qty_ref > 0.0 {
                let avg = notional / qty_ref;
                self.liq_pnl += if is_long { (px - avg) * qty_ref } else { (avg - px) * qty_ref };
            }
            let levels = if is_long {
                std::mem::take(&mut self.buy_levels)
            } else {
                std::mem::take(&mut self.sell_levels)
            };
            let mut cleared = levels;
            for l in cleared.iter_mut() {
                if l.state == ST_HOLDING {
                    l.state = ST_QUOTING;
                    l.entry_qty = 0.0;
                }
            }
            if is_long {
                self.buy_levels = cleared;
                self.long_qty = 0.0;
            } else {
                self.sell_levels = cleared;
                self.short_qty = 0.0;
            }
            self.halted = true;
            self.save_state();
            self.log(
                ctx,
                format!(
                    "[pmm_simple_futures] [FATAL] 💥 爆仓 -> 停机: 强平 {:.6} @ {:.4} (费 {:.4}), 不再产单",
                    size, px, fee
                ),
            );
            return vec![cancel_pending(&pair)];
        }

        // 期末清仓 (CLOSE-): 按 holding 档记平仓盈亏, 账本清零。
        if fill.client_order_id.starts_with("CLOSE-") {
            let is_long = match fill.position_side.as_deref() {
                Some("long") => true,
                Some("short") => false,
                _ => fill.side == OrderSide::Sell,
            };
            let dir = if is_long { 1.0 } else { -1.0 };
            let mut levels = if is_long {
                std::mem::take(&mut self.buy_levels)
            } else {
                std::mem::take(&mut self.sell_levels)
            };
            let mut remaining = size;
            let mut pnl = 0.0f64;
            for lv in levels.iter_mut() {
                if lv.state != ST_HOLDING || lv.entry_qty <= 0.0 || remaining <= 1e-12 {
                    continue;
                }
                let take = lv.entry_qty.min(remaining);
                pnl += (px - lv.entry_px) * dir * take;
                lv.entry_qty -= take;
                remaining -= take;
                if lv.entry_qty <= 1e-12 {
                    lv.state = ST_QUOTING;
                    lv.entry_qty = 0.0;
                }
            }
            if is_long {
                self.buy_levels = levels;
                self.long_qty = (self.long_qty - size).max(0.0);
            } else {
                self.sell_levels = levels;
                self.short_qty = (self.short_qty - size).max(0.0);
            }
            self.close_pnl += pnl;
            self.save_state();
            self.log(
                ctx,
                format!(
                    "[pmm_simple_futures] 期末清仓 {:.6} @ {:.4} -> 平档记盈亏 {:+.4}",
                    size, px, self.close_pnl
                ),
            );
            return vec![];
        }

        let Some((role, is_buy_leg, level)) = parse_tag(&fill.client_order_id) else {
            return vec![];
        };
        let Some(p) = self.params.clone() else { return vec![] };
        if level >= (if is_buy_leg { self.buy_levels.len() } else { self.sell_levels.len() }) {
            return vec![];
        }
        let mut lv = if is_buy_leg { self.buy_levels[level] } else { self.sell_levels[level] };
        let entry_px_before = lv.entry_px;

        if role == 2 {
            // 屏障平仓成交回执: 按实际成交价/量入账盈亏与账本。
            let dir = if is_buy_leg { 1.0 } else { -1.0 };
            if lv.state != ST_CLOSING {
                return vec![];
            }
            let pnl = (px - entry_px_before) * dir * size;
            self.quote_captured += pnl;
            if is_buy_leg {
                self.long_qty = (self.long_qty - size).max(0.0);
            } else {
                self.short_qty = (self.short_qty - size).max(0.0);
            }
            lv.entry_qty = (lv.entry_qty - size).max(0.0);
            if lv.entry_qty <= 1e-12 {
                lv.state = ST_COOLDOWN;
                // 冷却锚在成交回执时刻 (非决策时刻): 回执晚到不压缩实际冷却窗口。
                lv.cooldown_until = now + p.cooldown_secs;
                lv.entry_qty = 0.0;
                match lv.close_reason {
                    1 => self.tp_count += 1,
                    2 => self.sl_count += 1,
                    3 => self.timeout_count += 1,
                    4 => self.trail_count += 1,
                    _ => {}
                }
                lv.close_reason = 0;
            } else {
                // 部分平仓 (引擎 reduce 钳制): 余量回到 holding, 由屏障再判定。
                lv.state = ST_HOLDING;
            }
            self.stall_bars = 0;
            self.stall_bar_key = None;
            self.last_fill_ts = Some(now_ms);
            self.stall_warned_at = None;
            if is_buy_leg {
                self.buy_levels[level] = lv;
            } else {
                self.sell_levels[level] = lv;
            }
            self.save_state();
            let msg = format!(
                "[FILL] 屏障平仓 {} 档{} {:.6} @ {:.4} (入场 {:.4}) 盈亏 {:+.4}",
                if is_buy_leg { "long" } else { "short" },
                level,
                size,
                px,
                entry_px_before,
                pnl
            );
            self.log(ctx, msg);
            return vec![];
        }

        if role == 0 {
            // 入场成交 → holding, 立即挂止盈 (LIMIT 单型; MARKET 单型交给屏障判定)。
            if is_buy_leg {
                self.long_qty += size;
                self.entry_buy_count += 1;
            } else {
                self.short_qty += size;
                self.entry_sell_count += 1;
            }
            lv.state = ST_HOLDING;
            let new_qty = lv.entry_qty + size;
            lv.entry_px = if lv.entry_px > 0.0 && new_qty > size {
                (lv.entry_px * lv.entry_qty + px * size) / new_qty
            } else {
                px
            };
            lv.entry_qty = new_qty;
            lv.entry_ts = now;
            lv.peak_px = px;
            self.stall_bars = 0;
            self.stall_bar_key = None;
            self.last_fill_ts = Some(now_ms);
            self.stall_warned_at = None;
            if is_buy_leg {
                self.buy_levels[level] = lv;
            } else {
                self.sell_levels[level] = lv;
            }
            self.save_state();
            let msg = format!(
                "[FILL] 入场 {} 档{} {:.6} @ {:.4} 费 {:.4}",
                if is_buy_leg { "long" } else { "short" },
                level,
                size,
                px,
                fee
            );
            self.log(ctx, msg);
            if self.halted {
                return vec![];
            }
            if p.take_profit > 0.0 && !p.tp_market {
                let tp_px = if is_buy_leg {
                    lv.entry_px * (1.0 + p.take_profit)
                } else {
                    lv.entry_px * (1.0 - p.take_profit)
                };
                if let Some(o) = tp_limit(&pair, is_buy_leg, level, tp_px, lv.entry_qty) {
                    return vec![o];
                }
            }
            return vec![];
        }

        // 止盈成交 → 该档收割完成, 进入冷却。
        if lv.state != ST_HOLDING {
            // 竞态: 平仓单在途 (CLOSING) 期间旧止盈挂单成交 → 盈亏与账本照常按实际
            // 成交入账 (引擎仓位已减, 不入账会被强平兜底误判为未回传强平),
            // 仅状态迁移避让: 余量继续等平仓回执 (引擎 reduce 钳制), 扣完转冷却。
            self.log(
                ctx,
                format!(
                    "[pmm_simple_futures] [WARN] 止盈回执遇非持有态 (档{} state={}): 成交 {:.6}@{:.4} 入账但状态避让",
                    level, lv.state, size, px
                ),
            );
        }
        let dir = if is_buy_leg { 1.0 } else { -1.0 };
        self.quote_captured += (px - entry_px_before) * dir * size;
        self.tp_count += 1;
        if is_buy_leg {
            self.long_qty = (self.long_qty - size).max(0.0);
        } else {
            self.short_qty = (self.short_qty - size).max(0.0);
        }
        lv.entry_qty = (lv.entry_qty - size).max(0.0);
        if lv.state == ST_HOLDING || lv.entry_qty <= 1e-12 {
            lv.state = ST_COOLDOWN;
            lv.cooldown_until = now + p.cooldown_secs;
            lv.entry_qty = 0.0;
        }
        self.stall_bars = 0;
        self.stall_bar_key = None;
        self.last_fill_ts = Some(now_ms);
        self.stall_warned_at = None;
        if is_buy_leg {
            self.buy_levels[level] = lv;
        } else {
            self.sell_levels[level] = lv;
        }
        self.save_state();
        let msg = format!(
            "[FILL] 止盈 {} 档{} {:.6} @ {:.4} (入场 {:.4}) 收割 {:+.4}",
            if is_buy_leg { "long" } else { "short" },
            level,
            size,
            px,
            entry_px_before,
            (px - entry_px_before) * dir * size
        );
        self.log(ctx, msg);
        vec![]
    }

    /// 拒单回传: 平仓单被拒 → 档位回到 holding 由屏障再判定; 挂单被拒 → 置重挂防停摆。
    /// 连续拒单形成指数退避, 防"每秒全撤重挂"风暴 (实盘限流风险)。
    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if upd.status != OrderStatus::Rejected || self.halted {
            return;
        }
        let now = ctx.now_utc().map(|t| t.timestamp()).unwrap_or(0);
        if let Some((role, is_buy_leg, level)) = parse_tag(&upd.client_order_id) {
            if role == 2 {
                let levels =
                    if is_buy_leg { &mut self.buy_levels } else { &mut self.sell_levels };
                if let Some(lv) = levels.get_mut(level) {
                    if lv.state == ST_CLOSING {
                        lv.state = ST_HOLDING; // 余量再判定再平
                    }
                }
            }
        }
        let refresh_secs = self.params.as_ref().map_or(60, |p| p.refresh_secs);
        if now - self.last_reject_ts > refresh_secs {
            self.reject_streak = 0; // 时间窗内累计才算连续, 稀疏拒单不误触发退避
        }
        self.last_reject_ts = now;
        self.reject_streak += 1;
        if self.reject_streak >= 5 {
            let backoff = (1i64 << (self.reject_streak.min(13) - 5)).min(300).max(5);
            self.backoff_until = now + backoff;
            if self.reject_streak == 5 {
                self.log(
                    ctx,
                    format!(
                        "[pmm_simple_futures] [WARN] 连续拒单 {} 次 -> 事件重挂退避 (周期刷新不受影响)",
                        self.reject_streak
                    ),
                );
            }
        }
        self.need_rebuild = true;
        let msg = format!(
            "[pmm_simple_futures] 挂单被拒: cid={} → 下轮重挂",
            upd.client_order_id
        );
        self.log(ctx, msg);
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        let eng_long = self.pos_size(ctx, &pair, OrderSide::Buy);
        let eng_short = self.pos_size(ctx, &pair, OrderSide::Sell);
        let diff_long = self.long_qty - eng_long;
        let diff_short = self.short_qty - eng_short;
        if diff_long.abs() > 1e-6 || diff_short.abs() > 1e-6 {
            self.log(
                ctx,
                format!(
                    "[pmm_simple_futures] [WARN] 两腿账本分叉: long 差 {:.8} short 差 {:.8}",
                    diff_long, diff_short
                ),
            );
        }
        let cash_final = f64_of(ctx.balance(&self.quote_asset));
        let realized_engine = ctx.pnl().realized_pnl().to_f64().unwrap_or(0.0);
        let fees_engine = ctx.pnl().total_fees().to_f64().unwrap_or(0.0);
        let funding_est = cash_final - self.cash0 - realized_engine + fees_engine;
        let equity = cash_final + ctx.wallets_total().to_f64().unwrap_or(0.0)
            + [OrderSide::Buy, OrderSide::Sell]
                .iter()
                .map(|s| {
                    ctx.position_directional(&pair, *s)
                        .map(|p| p.unrealized_pnl.to_f64().unwrap_or(0.0))
                        .unwrap_or(0.0)
                })
                .sum::<f64>();

        self.log(
            ctx,
            format!(
                "[pmm_simple_futures] 停机(**不清仓**): 入场 {}(买 {} 卖 {}) 止盈 {} 止损 {} 限时 {} \
                 移动止损 {} 重挂 {} 次 / 期末 long={:.6} short={:.6} / 收割 {:+.4} 费 {:.4} \
                 资金费(残差) {:.4} 权益 {:.2}",
                self.entry_buy_count + self.entry_sell_count,
                self.entry_buy_count,
                self.entry_sell_count,
                self.tp_count,
                self.sl_count,
                self.timeout_count,
                self.trail_count,
                self.refresh_count,
                eng_long,
                eng_short,
                self.quote_captured,
                self.m_fee,
                funding_est,
                equity
            ),
        );

        // stat_* 导出 (报告"策略统计"区块)。
        self.state_set("stat_entry_count", format!("{}", self.entry_buy_count + self.entry_sell_count));
        self.state_set("stat_entry_buy_count", format!("{}", self.entry_buy_count));
        self.state_set("stat_entry_sell_count", format!("{}", self.entry_sell_count));
        self.state_set("stat_tp_count", format!("{}", self.tp_count));
        self.state_set("stat_sl_count", format!("{}", self.sl_count));
        self.state_set("stat_timeout_count", format!("{}", self.timeout_count));
        self.state_set("stat_trail_count", format!("{}", self.trail_count));
        self.state_set("stat_refresh_count", format!("{}", self.refresh_count));
        self.state_set("stat_quote_captured", format!("{:.4}", self.quote_captured));
        self.state_set("stat_close_pnl", format!("{:.4}", self.close_pnl));
        self.state_set("stat_fee_total", format!("{:.4}", self.m_fee));
        self.state_set("stat_skip_notional", format!("{}", self.skip_notional));
        self.state_set("stat_max_active", format!("{}", self.max_active));
        self.state_set("stat_liq_count", format!("{}", self.liq_count));
        self.state_set("stat_liq_pnl", format!("{:.4}", self.liq_pnl));
        self.state_set("stat_stall_bars", format!("{}", self.stall_bars));
        self.state_set("stat_mid_final", format!("{:.6}", self.last_price));
        self.state_set("stat_inventory_long", format!("{:.6}", eng_long));
        self.state_set("stat_inventory_short", format!("{:.6}", eng_short));
        self.state_set("stat_ledger_diff_long", format!("{:.8}", diff_long));
        self.state_set("stat_ledger_diff_short", format!("{:.8}", diff_short));
        self.state_set("stat_realized_engine", format!("{:.4}", realized_engine));
        self.state_set("stat_funding_est", format!("{:.4}", funding_est));
        self.state_set("stat_cash_final", format!("{:.2}", cash_final));
        self.state_set("stat_equity_final", format!("{:.2}", equity));
        self.state_set("stat_halted", if self.halted { "1" } else { "0" }.to_string());
        if let Some(p) = self.params.clone() {
            self.state_set("stat_eff_total_amount_quote", format!("{:.2}", p.total_amount_quote));
            self.state_set("stat_eff_levels", format!("{}/{}", p.buy_spreads.len(), p.sell_spreads.len()));
            self.state_set(
                "stat_eff_spreads",
                format!(
                    "b[{}] s[{}]{}",
                    p.buy_spreads.iter().map(|v| format!("{v}")).collect::<Vec<_>>().join(","),
                    p.sell_spreads.iter().map(|v| format!("{v}")).collect::<Vec<_>>().join(","),
                    if p.spread_abs { " (USDT)" } else { " (pct)" }
                ),
            );
            self.state_set("stat_eff_refresh", format!("{}s", p.refresh_secs));
            self.state_set("stat_eff_cooldown", format!("{}s", p.cooldown_secs));
            self.state_set(
                "stat_eff_exit",
                format!("tp={}(market={}) sl={} time={}s trail={}", p.take_profit, p.tp_market, p.stop_loss, p.time_limit, p.trail_enabled),
            );
        }
        self.save_state();
    }

    fn state_snapshot(&self) -> Vec<(String, String)> {
        self.state.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn state_restore(&mut self, items: Vec<(String, String)>) {
        self.restored = items.into_iter().collect();
    }

    fn has_on_stop(&self) -> bool {
        true
    }

    fn take_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.logs)
    }

    fn halted(&self) -> bool {
        self.halted
    }

    fn stall_bars(&self) -> Option<u64> {
        Some(self.stall_bars.max(0) as u64)
    }
}

/// 工厂: 注册表按 id 实例化。
pub fn create(config: &StrategyConfig) -> CoreResult<Box<dyn Strategy>> {
    let _ = config;
    Ok(Box::<PmmSimpleFutures>::default())
}

#[allow(clippy::too_many_arguments)]
fn p(
    key: &str,
    name: &str,
    name_en: &str,
    ty: ParamType,
    desc: &str,
    desc_en: &str,
    default: Option<ConfigValue>,
    required: bool,
    group: &str,
) -> ManifestParam {
    ManifestParam {
        key: key.into(),
        name: name.into(),
        name_en: Some(name_en.into()),
        ty,
        desc: desc.into(),
        desc_en: Some(desc_en.into()),
        default,
        required,
        options: None,
        group: Some(group.into()),
    }
}

/// 清单 (合约纯做市, 迁移自 hummingbot pmm_simple)。
pub fn manifest() -> StrategyManifest {
    StrategyManifest {
        id: "pmm_simple_futures".into(),
        name: "合约纯做市".into(),
        name_en: Some("Pure Market Making (Futures)".into()),
        market: "futures".into(),
        summary: "USDT-M 合约 hedge 双向纯做市: 中间价两侧按档位价差挂限价单, 每档成交形成独立执行器, 止盈/止损/限时三重屏障退出; 挂单超龄按最新中间价整体重挂, 退出后冷却再进场。无指标、无方向预测, 赚买卖价差".into(),
        summary_en: Some("USDT-M hedge pure market making: limit orders on both sides of the mid price at configured spreads; each fill becomes an independent executor exited via take-profit / stop-loss / time-limit barriers; stale entry orders are re-hung around the latest mid, and finished levels re-enter after a cooldown. No indicators, no forecasting - it earns the bid-ask spread".into()),
        description: Some(r##"合约版纯做市 (hedge 双向持仓), 迁移自 hummingbot V2 pmm_simple。
中间价 = 实盘盘口 (最优买卖价均值) / 回测最新成交价。买侧第 i 档挂 mid−间距[i], 卖侧第 i 档挂
mid+间距[i]: 间距模式 pct 时按占价比例、abs 时按绝对 USDT; 每档名义 = 单侧总名义 × 权重占比。

每档同一时刻至多一张入场单。入场成交 → 该档执行器持仓, 立即挂止盈限价单 (maker);
止损/限时/移动止损在每次决策按现价判定, 触发即市价平仓 (taker) 并进入冷却。
止盈单型可设 MARKET (改为决策时判定市价平仓)。入场挂单超过刷新周期未成交 → 全撤按最新
中间价重挂整梯 (已持仓档的止盈单同步重铺); 执行器退出后该档冷却若干秒再进场。

资金占用由单侧总名义封顶; 无库存偏斜、无方向闸门 —— 单边不回头的行情会持续止损+冷却,
收入趋零, 这是纯做市的固有属性。间距过窄 (最内档 < 4×单边费率×价格) 时毛利为负, 启动自检
FATAL 拒跑。默认 1 倍杠杆全仓 (cross)。

爆仓 (引擎 LIQ- 强平) 即停机不再交易; 两腿自记账本与引擎逐笔核对; 断点续接持久化全部执行器
状态。统计导出 stat_tp_count(止盈次数)/stat_sl_count(止损次数)/stat_quote_captured(执行器
收割合计)/stat_refresh_count(重挂次数)/stat_ledger_diff_long/short(账本核对, 应为 0)。

⚠ 回测撮合为 1s K 线成交聚合口径: 队列优先级不建模 (成交率偏乐观), 秒内 TP/SL 次序不可分辨。"##.into()),
        description_en: Some(r##"Futures pure market making (hedge position mode), migrated from hummingbot V2 pmm_simple.
The mid price is the order-book midpoint live and the latest trade price in backtests. Buy level i hangs at mid - spread[i], sell level i at mid + spread[i] (spreads as fractions of price, or absolute USDT offsets in abs mode); each level notional = per-side total x weight share.

One entry order per level at a time. An entry fill turns the level into a holding executor and immediately hangs a maker take-profit limit; stop-loss / time-limit / trailing-stop are checked at each decision tick and close at market, then the level cools down before re-entry. Entry orders older than the refresh interval are cancelled and the whole ladder re-hung around the latest mid (take-profit orders re-hung with it). Capital deployed per side is capped by the total notional; there is no inventory skew or directional gate - a one-way trend keeps stop-lossing into cooldowns and earnings fall toward zero, which is inherent to pure market making. If the innermost spacing is below 4x the one-side fee the gross margin is negative and startup fails fast. Default 1x cross margin.

A liquidation halts the strategy for good; the two-leg ledger is reconciled against the engine fill by fill; state persists every executor for crash-resume. Backtest fills use 1s trade-aggregated candles: queue priority is not modeled (fill rates optimistic) and intra-second TP/SL ordering is indistinguishable."##.into()),
        suitable: Some("有持续波动、点差覆盖成本的震荡市; 想要无预测纯价差收割的合约做市者".into()),
        unsuitable: Some("单边不回头的趋势行情 (止损连击)、极低波动 (最内档间距低于成本门槛自动拒跑)".into()),
        position_mode: Some("hedge".into()),
        default_leverage: Some(1.0),
        params: {
            let mut params = vec![
            p("pair", "合约对", "Contract Pair", ParamType::Str, "USDT-M 合约交易对(如 NVDABUSDT)", "USDT-M perpetual pair (e.g. NVDABUSDT)", None, true, "基础配置"),
            p("interval", "主时钟", "Primary Clock", ParamType::Str, "决策周期(默认 1s; 实盘按盘口帧驱动每秒至多一次, 回测用 1s K 线)", "Decision cadence (default 1s; live is book-frame driven at most once per second, backtest on 1s candles)", Some(ConfigValue::String("1s".into())), false, "基础配置"),
            p("spread_mode", "间距模式", "Spread Mode", ParamType::Enum, "档位间距口径: pct=占中间价比例, abs=绝对价差(USDT)", "Level spacing unit: pct = fraction of mid price, abs = absolute USDT offset", Some(ConfigValue::String("pct".into())), false, "报价梯"),
            p("total_amount_quote", "单侧总名义", "Per-Side Total Notional", ParamType::Float, "单侧全部档位合计的 USDT 名义(按权重切分到各档; 两侧各自封顶)", "Total USDT notional deployed per side (split across levels by weight; each side capped separately)", Some(ConfigValue::Float(1000.0)), false, "报价梯"),
            p("buy_spreads", "买侧档位间距", "Buy Level Spreads", ParamType::Str, "买侧各档距中间价的间距列表, 逗号分隔(pct 如 0.001,0.002; abs 如 0.02,0.04)。档数=列表长度", "Comma-separated buy-side offsets from mid (pct e.g. 0.001,0.002; abs e.g. 0.02,0.04). Number of levels = list length", Some(ConfigValue::String("0.001".into())), false, "报价梯"),
            p("sell_spreads", "卖侧档位间距", "Sell Level Spreads", ParamType::Str, "卖侧各档距中间价的间距列表, 逗号分隔(口径同买侧)", "Comma-separated sell-side offsets from mid (same unit as buy side)", Some(ConfigValue::String("0.001".into())), false, "报价梯"),
            p("buy_amounts_pct", "买侧档位权重", "Buy Level Weights", ParamType::Str, "买侧各档名义权重, 逗号分隔, 自动归一化(如 1,1 或 50,50)", "Comma-separated buy-side notional weights, auto-normalized (e.g. 1,1 or 50,50)", Some(ConfigValue::String("1".into())), false, "报价梯"),
            p("sell_amounts_pct", "卖侧档位权重", "Sell Level Weights", ParamType::Str, "卖侧各档名义权重, 逗号分隔, 自动归一化", "Comma-separated sell-side notional weights, auto-normalized", Some(ConfigValue::String("1".into())), false, "报价梯"),
            p("executor_refresh_time", "挂单刷新周期", "Order Refresh Interval", ParamType::Int, "入场挂单超过该秒数未成交 → 全撤按最新中间价重挂(UTC 墙钟计时)", "Entry orders older than this many seconds are cancelled and the ladder re-hung around the latest mid (UTC wall clock)", Some(ConfigValue::Integer(60)), false, "刷新与冷却"),
            p("cooldown_time", "退出冷却", "Exit Cooldown", ParamType::Int, "执行器退出后该档再挂入场单前的等待秒数(0=不冷却)", "Seconds a finished level waits before re-quoting (0 = no cooldown)", Some(ConfigValue::Integer(15)), false, "刷新与冷却"),
            p("take_profit", "止盈幅度", "Take Profit", ParamType::Float, "相对入场成交价的止盈幅度(0=禁用止盈, 仅靠其他屏障退出)", "Take-profit distance from entry fill price (0 = disabled, exits rely on other barriers)", Some(ConfigValue::Float(0.002)), false, "退出屏障"),
            p("take_profit_order_type", "止盈单型", "Take Profit Order Type", ParamType::Enum, "LIMIT=挂 maker 止盈限价单(默认); MARKET=决策时判定市价平仓(taker)", "LIMIT = resting maker take-profit order (default); MARKET = checked at each tick and closed at market (taker)", Some(ConfigValue::String("LIMIT".into())), false, "退出屏障"),
            p("stop_loss", "止损幅度", "Stop Loss", ParamType::Float, "相对入场成交价的止损幅度(0=禁用)", "Stop-loss distance from entry fill price (0 = disabled)", Some(ConfigValue::Float(0.005)), false, "退出屏障"),
            p("time_limit", "持仓限时", "Time Limit", ParamType::Int, "持仓超过该秒数强制市价平仓(0=禁用)", "Force-close at market after this many seconds in position (0 = disabled)", Some(ConfigValue::Integer(2700)), false, "退出屏障"),
            p("trailing_stop_enabled", "移动止损", "Trailing Stop", ParamType::Bool, "浮盈达激活阈值后跟踪峰值, 回撤超限市价平仓", "Once profit passes the activation threshold, track the peak and close at market on the configured retrace", Some(ConfigValue::Boolean(false)), false, "退出屏障"),
            p("trailing_activation", "移动止损激活", "Trailing Activation", ParamType::Float, "峰值浮盈达到该幅度才启动移动止损", "Peak profit fraction that arms the trailing stop", Some(ConfigValue::Float(0.001)), false, "退出屏障"),
            p("trailing_delta", "移动止损回撤", "Trailing Delta", ParamType::Float, "自峰值回撤该幅度即平仓", "Retracement from the peak that triggers the market close", Some(ConfigValue::Float(0.0005)), false, "退出屏障"),
            ];
            // enum 参数补 options (驱动表单下拉)。
            for e in &mut params {
                match e.key.as_str() {
                    "spread_mode" => e.options = Some(vec!["pct".into(), "abs".into()]),
                    "take_profit_order_type" => e.options = Some(vec!["LIMIT".into(), "MARKET".into()]),
                    _ => {}
                }
            }
            params
        },
        backtest: Some(ricow_strategy::BacktestToml {
            margin_mode: Some("cross".into()),
            leverage: Some(1.0),
            max_leverage: Some(10.0),
            fee_maker_bps: Some(2.0),
            fee_taker_bps: Some(5.0),
            fee_side: Some(0.0002),
            min_notional: Some(5.0),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ricow_core::Balance;
    use ricow_strategy::BacktestContext;

    fn d(v: f64) -> Decimal {
        Decimal::from_f64_retain(v).unwrap()
    }

    /// 1s 合成 bar。
    fn bar(i: i64, open: f64, low: f64, high: f64, close: f64) -> ricow_core::Kline {
        let open_ms = 1_700_000_000_000 + i * 1_000;
        ricow_core::Kline {
            open_time: chrono::DateTime::from_timestamp_millis(open_ms).unwrap(),
            open: d(open),
            high: d(high),
            low: d(low),
            close: d(close),
            volume: d(100.0),
            close_time: chrono::DateTime::from_timestamp_millis(open_ms + 999).unwrap(),
        }
    }

    fn test_config(params: &[(&str, ConfigValue)]) -> StrategyConfig {
        let mut map = HashMap::new();
        map.insert("pair".to_string(), ConfigValue::String("TESTUSDT".into()));
        map.insert("interval".to_string(), ConfigValue::String("1s".into()));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "pmm_simple_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "hedge".into(),
            backtest: Some(ricow_strategy::BacktestToml {
                margin_mode: Some("cross".into()),
                leverage: Some(1.0),
                max_leverage: Some(10.0),
                fee_side: Some(0.0002),
                min_notional: Some(5.0),
                ..Default::default()
            }),
        }
    }

    fn stat<'a>(report: &'a ricow_strategy::BacktestReport, key: &str) -> &'a str {
        report
            .strategy_stats
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or("<missing>")
    }

    #[test]
    fn test_parse_list_and_amounts() {
        assert_eq!(parse_list("0.02, 0.04 ,x,0.06"), vec![0.02, 0.04, 0.06]);
        assert!(parse_list("").is_empty());
        // 权重归一化: 1000 按 [1,3] 切 → 250/750。
        let a = level_amounts(&[1.0, 3.0], 1000.0);
        assert!((a[0] - 250.0).abs() < 1e-9 && (a[1] - 750.0).abs() < 1e-9);
        assert!(level_amounts(&[0.0], 1000.0).is_empty());
        // 间距: pct 按 mid 比例, abs 直接 USDT。
        let mut p = Params {
            total_amount_quote: 1000.0,
            buy_spreads: vec![0.02],
            sell_spreads: vec![0.001],
            buy_amounts: vec![1.0],
            sell_amounts: vec![1.0],
            spread_abs: false,
            refresh_secs: 60,
            cooldown_secs: 15,
            take_profit: 0.002,
            tp_market: false,
            stop_loss: 0.005,
            time_limit: 2700,
            trail_enabled: false,
            trail_activation: 0.001,
            trail_delta: 0.0005,
        };
        assert!((level_offset(&p, false, 0, 123.0) - 0.123).abs() < 1e-9);
        p.spread_abs = true;
        assert!((level_offset(&p, true, 0, 123.0) - 0.02).abs() < 1e-9);
        assert_eq!(level_offset(&p, true, 5, 123.0), 0.0, "越界档位无间距");
    }

    #[test]
    fn test_parse_tag() {
        assert_eq!(parse_tag("pmm-e-b-3"), Some((0, true, 3)));
        assert_eq!(parse_tag("pmm-t-s-0"), Some((1, false, 0)));
        assert_eq!(parse_tag("pmm-c-b-2"), Some((2, true, 2)));
        // 实盘引擎前缀不破坏解析 (策略名以 pmm_ 开头, 不含 "pmm-")。
        assert_eq!(parse_tag("pmm_simple_futures-pmm-e-b-12"), Some((0, true, 12)));
        assert_eq!(parse_tag("LIQ-bn:TEST-long"), None);
        assert_eq!(parse_tag("random-uuid"), None);
    }

    /// LIQ 按腿清零: 强平 long 腿不得触碰 short 腿账本与档位。
    #[test]
    fn test_liq_clears_only_liquidated_leg() {
        let cfg = test_config(&[]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance);
        let mut s = PmmSimpleFutures::default();
        s.on_init(&mut ctx);
        s.buy_levels = vec![Level { state: ST_HOLDING, entry_px: 100.0, entry_qty: 1.0, entry_ts: 10, peak_px: 100.0, cooldown_until: 0, ..Default::default() }];
        s.sell_levels = vec![Level { state: ST_HOLDING, entry_px: 100.0, entry_qty: 2.0, entry_ts: 10, peak_px: 100.0, cooldown_until: 0, ..Default::default() }];
        s.long_qty = 1.0;
        s.short_qty = 2.0;
        s.on_fill(
            &mut ctx,
            OrderFill {
                trade_id: None,
                exchange_order_id: "liq1".into(),
                client_order_id: "LIQ-TESTUSDT-long".into(),
                pair: "TESTUSDT".into(),
                side: OrderSide::Sell,
                fill_price: d(80.0),
                fill_size: d(1.0),
                fee: d(0.01),
                timestamp: chrono::Utc::now(),
                position_side: Some("long".into()),
            },
        );
        assert!(s.halted);
        assert_eq!(s.long_qty, 0.0, "被平腿清零");
        assert!((s.short_qty - 2.0).abs() < 1e-12, "保留腿账本不受影响: {}", s.short_qty);
        assert_eq!(s.sell_levels[0].state, ST_HOLDING, "保留腿档位保持 holding");
        assert_eq!(s.buy_levels[0].state, ST_QUOTING);
        // liq_pnl = (80-100)×1 = -20。
        assert!((s.liq_pnl + 20.0).abs() < 1e-9, "liq_pnl={}", s.liq_pnl);
    }

    /// TP 竞态: 平仓单在途 (CLOSING) 期间止盈成交回执必须照常入账 (扣账本+记盈亏),
    /// 否则账本>引擎会被强平兜底误判; 扣完转冷却, 部分成交则保持 CLOSING 等平仓回执。
    #[test]
    fn test_tp_fill_during_closing_booked() {
        let mk = |cid: &str, px: f64, sz: f64| OrderFill {
            trade_id: None,
            exchange_order_id: cid.into(),
            client_order_id: cid.into(),
            pair: "TESTUSDT".into(),
            side: OrderSide::Sell,
            fill_price: d(px),
            fill_size: d(sz),
            fee: d(0.0),
            timestamp: chrono::Utc::now(),
            position_side: Some("long".into()),
        };
        let cfg = test_config(&[]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance);
        let mut s = PmmSimpleFutures::default();
        s.on_init(&mut ctx);
        // 部分: TP 成交 0.4, 余 0.6 等平仓回执。
        s.buy_levels = vec![Level {
            state: ST_CLOSING,
            entry_px: 100.0,
            entry_qty: 1.0,
            entry_ts: 10,
            peak_px: 100.0,
            cooldown_until: 0,
            close_reason: 2,
        }];
        s.sell_levels = vec![Level::default()];
        s.long_qty = 1.0;
        s.on_fill(&mut ctx, mk("pmm-t-b-0", 100.2, 0.4));
        assert_eq!(s.buy_levels[0].state, ST_CLOSING, "余量继续等平仓回执");
        assert!((s.long_qty - 0.6).abs() < 1e-12, "账本须随 TP 成交扣减: {}", s.long_qty);
        assert!((s.quote_captured - 0.08).abs() < 1e-9);
        assert_eq!(s.tp_count, 1);
        // 扣完: 转 COOLDOWN (在途平仓单随后被拒不会回退状态)。
        s.on_fill(&mut ctx, mk("pmm-t-b-0", 100.3, 0.6));
        assert_eq!(s.buy_levels[0].state, ST_COOLDOWN);
        assert!(s.long_qty.abs() < 1e-12);
        assert!((s.quote_captured - 0.26).abs() < 1e-9, "qc={}", s.quote_captured);
    }

    /// 续接语义: restore 后 built=false (首 tick 走引擎真值对账), CLOSING 档回退 HOLDING。
    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_restore_defers_to_reconcile() {
        let mut s = PmmSimpleFutures::default();
        s.built = true;
        s.buy_levels = vec![Level {
            state: ST_CLOSING,
            entry_px: 100.0,
            entry_qty: 1.0,
            entry_ts: 10,
            peak_px: 100.0,
            cooldown_until: 0,
            close_reason: 2,
        }];
        s.sell_levels = vec![Level::default()];
        s.long_qty = 1.0;
        s.save_state();
        let snap = s.state_snapshot();

        let mut s2 = PmmSimpleFutures::default();
        s2.state_restore(snap);
        let cfg2 = test_config(&[
            ("buy_spreads", ConfigValue::String("0.001".into())),
            ("sell_spreads", ConfigValue::String("0.001".into())),
        ]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut ctx2 = BacktestContext::new(cfg2, balance);
        s2.on_init(&mut ctx2);
        assert!(!s2.built, "续接后首 tick 须走 !built 对账分支");
        assert_eq!(s2.buy_levels[0].state, ST_HOLDING, "CLOSING 遗留单已失效 → 回退再判定");
        assert!((s2.long_qty - 1.0).abs() < 1e-9);
    }

    /// 震荡行情: 10 档 abs 0.02 间距双向收割, 账本与引擎逐分一致, 不停机。
    #[test]
    fn test_grid_walk_harvests() {
        let mut klines = Vec::new();
        // 2 小时 1s bar: 围绕 100 以 ~0.1 幅度正弦震荡。
        for i in 0..7200i64 {
            let c = 100.0 + 0.1 * ((i as f64) / 60.0).sin();
            klines.push(bar(i, c, c - 0.03, c + 0.03, c));
        }
        let spreads = (1..=10i64)
            .map(|n| format!("{:.2}", n as f64 * 0.02))
            .collect::<Vec<_>>()
            .join(",");
        let cfg = test_config(&[
            ("fee_side", ConfigValue::Float(0.00005)),
            ("spread_mode", ConfigValue::String("abs".into())),
            ("total_amount_quote", ConfigValue::Float(2000.0)),
            ("buy_spreads", ConfigValue::String(spreads.clone())),
            ("sell_spreads", ConfigValue::String(spreads)),
            ("executor_refresh_time", ConfigValue::Integer(30)),
            ("cooldown_time", ConfigValue::Integer(5)),
            ("take_profit", ConfigValue::Float(0.0005)),
            ("stop_loss", ConfigValue::Float(0.005)),
            ("time_limit", ConfigValue::Integer(600)),
        ]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut strategy = PmmSimpleFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_halted"), "0");
        let entries: i64 = stat(&report, "stat_entry_count").parse().unwrap();
        assert!(entries >= 10, "震荡段应有多笔入场, got {entries}");
        let exits: i64 = stat(&report, "stat_tp_count")
            .parse::<i64>()
            .unwrap()
            + stat(&report, "stat_sl_count").parse::<i64>().unwrap()
            + stat(&report, "stat_timeout_count").parse::<i64>().unwrap();
        assert!(exits >= 5, "应有执行器退出, got {exits}");
        let refresh: i64 = stat(&report, "stat_refresh_count").parse().unwrap();
        assert!(refresh >= 100, "刷新周期应持续重挂 (7200s/30s≈240), got {refresh}");

        // 账本核对: 两腿自记 vs 引擎, 误差为 0。
        let dl: f64 = stat(&report, "stat_ledger_diff_long").parse().unwrap();
        let ds: f64 = stat(&report, "stat_ledger_diff_short").parse().unwrap();
        assert!(dl.abs() < 1e-6 && ds.abs() < 1e-6, "账本误差 long={dl} short={ds}");

        // 引擎成交计数与自记一致 (入场+退出 = 非 LIQ/CLOSE fill 数)。
        let eng_fills = report
            .fills
            .iter()
            .filter(|f| {
                !f.client_order_id.starts_with("LIQ-") && !f.client_order_id.starts_with("CLOSE-")
            })
            .count() as i64;
        let entry_fills = report
            .fills
            .iter()
            .filter(|f| parse_tag(&f.client_order_id).map(|(r, _, _)| r == 0).unwrap_or(false))
            .count() as i64;
        assert_eq!(entries, entry_fills, "入场计数应与引擎 tag 成交一致");
        assert!(eng_fills >= entries, "退出成交应存在");
    }

    /// 单边急跌: 买侧执行器止损连击 + 冷却, 卖侧持续收割。
    #[test]
    fn test_downtrend_stop_loss() {
        let mut klines = Vec::new();
        for i in 0..3600i64 {
            let c = 100.0 - i as f64 * 0.01; // 1 小时跌 36%。
            klines.push(bar(i, c, c - 0.02, c + 0.02, c));
        }
        let cfg = test_config(&[
            ("fee_side", ConfigValue::Float(0.00005)),
            ("spread_mode", ConfigValue::String("abs".into())),
            ("total_amount_quote", ConfigValue::Float(1000.0)),
            ("buy_spreads", ConfigValue::String("0.05".into())),
            ("sell_spreads", ConfigValue::String("0.05".into())),
            ("executor_refresh_time", ConfigValue::Integer(30)),
            ("take_profit", ConfigValue::Float(0.0005)),
            ("stop_loss", ConfigValue::Float(0.002)),
            ("time_limit", ConfigValue::Integer(0)),
        ]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut strategy = PmmSimpleFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);
        let sl: i64 = stat(&report, "stat_sl_count").parse().unwrap();
        let entry_sell: i64 = stat(&report, "stat_entry_sell_count").parse().unwrap();
        assert!(sl >= 1, "单边下跌应触发止损, got {sl}");
        assert_eq!(entry_sell, 0, "下跌中卖侧上方挂单不应成交");
        let dl: f64 = stat(&report, "stat_ledger_diff_long").parse().unwrap();
        let ds: f64 = stat(&report, "stat_ledger_diff_short").parse().unwrap();
        assert!(dl.abs() < 1e-6 && ds.abs() < 1e-6, "账本误差 long={dl} short={ds}");
    }

    /// 成本门槛自检: 间距 < 4×费率×价格 → FATAL 停机零成交。
    #[test]
    fn test_cost_gate_fatal() {
        let klines: Vec<ricow_core::Kline> =
            (0..300i64).map(|i| bar(i, 100.0, 99.9, 100.1, 100.0)).collect();
        let cfg = test_config(&[
            ("buy_spreads", ConfigValue::String("0.0001".into())),
            ("sell_spreads", ConfigValue::String("0.0001".into())),
        ]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut strategy = PmmSimpleFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);
        assert_eq!(stat(&report, "stat_halted"), "1", "成本门槛不满足应停机");
        assert_eq!(stat(&report, "stat_entry_count"), "0");
    }

    /// 状态 round-trip: snapshot → restore → on_init 恢复档位与账本并置重挂。
    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_state_roundtrip() {
        let mut s = PmmSimpleFutures::default();
        s.built = true;
        s.buy_levels = vec![
            Level { state: ST_HOLDING, entry_px: 99.9, entry_qty: 1.5, entry_ts: 100, peak_px: 100.1, cooldown_until: 0, ..Default::default() },
            Level::default(),
        ];
        s.sell_levels = vec![Level {
            state: ST_COOLDOWN,
            entry_px: 0.0,
            entry_qty: 0.0,
            entry_ts: 0,
            peak_px: 0.0,
            cooldown_until: 999,
            ..Default::default()
        }];
        s.long_qty = 1.5;
        s.short_qty = 0.0;
        s.tp_count = 3;
        s.quote_captured = 1.25;
        s.save_state();
        let snap = s.state_snapshot();

        let mut s2 = PmmSimpleFutures::default();
        s2.state_restore(snap.clone());
        // 档位数量须与恢复参数一致 (默认单档 → 与两档不符会丢弃; 这里按默认参数单档重建场景验证丢弃路径)。
        let cfg = test_config(&[]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance.clone());
        s2.on_init(&mut ctx);
        assert!(
            s2.buy_levels.len() == 1 && s2.tp_count == 0,
            "档位不符丢弃重铺, 计数不恢复: {} {}",
            s2.buy_levels.len(),
            s2.tp_count
        );

        // 参数一致场景: 完整恢复。
        let mut s3 = PmmSimpleFutures::default();
        s3.state_restore(snap);
        let cfg2 = test_config(&[
            ("buy_spreads", ConfigValue::String("0.001,0.002".into())),
            ("sell_spreads", ConfigValue::String("0.001".into())),
        ]);
        let mut ctx2 = BacktestContext::new(cfg2, balance);
        s3.on_init(&mut ctx2);
        assert_eq!(s3.buy_levels.len(), 2);
        assert_eq!(s3.buy_levels[0].state, ST_HOLDING);
        assert!((s3.buy_levels[0].entry_px - 99.9).abs() < 1e-9);
        assert_eq!(s3.sell_levels[0].state, ST_COOLDOWN);
        assert_eq!(s3.sell_levels[0].cooldown_until, 999);
        assert!((s3.long_qty - 1.5).abs() < 1e-9);
        assert!(s3.need_rebuild, "续接后必须重挂");
    }

    /// manifest 一致性: 键序/分组/默认值/双语/enum options/[backtest] 声明。
    #[test]
    fn test_manifest_params() {
        let m = manifest();
        assert_eq!(m.id, "pmm_simple_futures");
        assert_eq!(m.market, "futures");
        assert_eq!(m.position_mode.as_deref(), Some("hedge"));
        assert_eq!(m.default_leverage, Some(1.0));
        let keys: Vec<&str> = m.params.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "pair",
                "interval",
                "spread_mode",
                "total_amount_quote",
                "buy_spreads",
                "sell_spreads",
                "buy_amounts_pct",
                "sell_amounts_pct",
                "executor_refresh_time",
                "cooldown_time",
                "take_profit",
                "take_profit_order_type",
                "stop_loss",
                "time_limit",
                "trailing_stop_enabled",
                "trailing_activation",
                "trailing_delta"
            ]
        );
        assert!(m.params.iter().filter(|x| x.required).all(|x| x.key == "pair"));
        let find = |k: &str| m.params.iter().find(|x| x.key == k).unwrap().clone();
        // enum options 齐备。
        assert_eq!(find("spread_mode").options, Some(vec!["pct".into(), "abs".into()]));
        assert_eq!(
            find("take_profit_order_type").options,
            Some(vec!["LIMIT".into(), "MARKET".into()])
        );
        // 双语齐备。
        assert!(m.name_en.is_some() && m.summary_en.is_some());
        assert!(m.description.is_some() && m.description_en.is_some());
        assert!(m.params.iter().all(|x| x.name_en.is_some() && x.desc_en.is_some()));
        // 回测声明。
        let bt = m.backtest.expect("[backtest] 段");
        assert_eq!(bt.margin_mode.as_deref(), Some("cross"));
        assert_eq!(bt.leverage, Some(1.0));
        assert_eq!(bt.max_leverage, Some(10.0));
        assert_eq!(bt.fee_side, Some(0.0002));
        assert_eq!(bt.min_notional, Some(5.0));
        // 默认值与代码兜底一致 (抽查关键项)。
        let f = |k: &str| find(k).default.as_ref().and_then(|v| v.as_f64());
        assert_eq!(f("total_amount_quote"), Some(1000.0));
        assert_eq!(f("take_profit"), Some(0.002));
        assert_eq!(f("stop_loss"), Some(0.005));
        assert_eq!(f("time_limit"), Some(2700.0));
        assert_eq!(f("trailing_activation"), Some(0.001));
        assert_eq!(f("trailing_delta"), Some(0.0005));
        assert_eq!(find("executor_refresh_time").default.as_ref().and_then(|v| v.as_i64()), Some(60));
        assert_eq!(find("cooldown_time").default.as_ref().and_then(|v| v.as_i64()), Some(15));
    }
}
