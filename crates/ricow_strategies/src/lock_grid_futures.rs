//! 状态机驱动的双向锁仓做市策略 (Rust 原生): hedge 双向持仓 + cross 全仓。
//!
//! 主时钟默认 1m, 每根 bar 按最新中间价 mid 在 mid∓间距 挂限价单 (maker 0 费率)。
//! flag ∈ {−1, 0, +1} 状态机驱动"双向做市 ↔ 单边收割/锁仓"切换:
//! - flag==0 (状态 A): 上方挂 Sell/开空 @ mid+间距, 下方挂 Buy/开多 @ mid−间距。
//!   卖成交 → flag=1 (进 ask_stack); 买成交 → flag=−1 (进 bid_stack)。
//! - flag==1 (状态 B, 持空): 上方停挂, 仅下方挂 Buy @ mid−间距。
//!   mid < ask_stack 栈顶 → 平空 (reduce_only, 弹出栈顶, flag→0);
//!   mid ≥ ask_stack 栈顶 → 开多锁仓 (进 bid_stack, flag→0)。
//! - flag==−1 (状态 C, 持多): 下方停挂, 仅上方挂 Sell @ mid+间距。
//!   mid > bid_stack 栈顶 → 平多 (reduce_only, 弹出栈顶, flag→0);
//!   mid ≤ bid_stack 栈顶 → 开空锁仓 (进 ask_stack, flag→0)。
//!
//! 不变量: flag == len(ask_stack) − len(bid_stack), 恒 ∈ {−1, 0, +1}。
//! 张数恒定: 首个决策 bar 取 ref_price=mid, qty0=order_notional/ref_price, 此后每笔订单
//! (含平仓腿) 张数严格 = qty0 (非马丁格尔)。事件模型: 任一成交即全撤按新状态重挂。
//!
//! 全仓 cross (多空互抵扛保证金), 不加栈深上限; 爆仓 (LIQ-) 即停机。断点续接持久化
//! 两栈、flag、qty0 与统计计数。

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

// ---- ctx 读取助手 (Decimal → f64 快照口径) ----

/// 报价资产推导: pair 尾部匹配, 兜底 "USDT"。
fn detect_quote(pair: &str) -> String {
    const QUOTES: [&str; 8] = ["USDT", "USDC", "BUSD", "FDUSD", "TUSD", "DAI", "EUR", "USD"];
    for q in QUOTES {
        if pair.len() > q.len() && pair.ends_with(q) {
            return q.to_string();
        }
    }
    "USDT".to_string()
}

fn num(ctx: &dyn Context, key: &str, dflt: f64) -> f64 {
    match ctx.config().params.get(key) {
        Some(ConfigValue::Float(f)) if *f != 0.0 => *f,
        Some(ConfigValue::Integer(i)) if *i != 0 => *i as f64,
        Some(ConfigValue::String(s)) => s.parse::<f64>().unwrap_or(dflt),
        _ => dflt,
    }
}

/// 允许 0 为合法值的直读 (不经 0→默认回退): 用于 grid_spacing_pct 等。
fn num_zeroable(ctx: &dyn Context, key: &str, dflt: f64) -> f64 {
    match ctx.config().params.get(key) {
        Some(ConfigValue::Float(f)) => *f,
        Some(ConfigValue::Integer(i)) => *i as f64,
        Some(ConfigValue::String(s)) => s.parse::<f64>().unwrap_or(dflt),
        _ => dflt,
    }
}

fn cfg_str<'a>(ctx: &'a dyn Context, key: &str) -> &'a str {
    ctx.config().get_str(key).unwrap_or("")
}

/// 主时钟周期标签 → 秒 (未知/空回退 60)。
fn interval_secs(tf: &str) -> i64 {
    ricow_strategy::tf_ms_of(tf).map_or(60, |ms| (ms / 1000).max(1))
}

fn f64_of(d: Option<Decimal>) -> f64 {
    d.and_then(|v| v.to_f64()).unwrap_or(0.0)
}

/// 撤单指令 (撤该 pair 全部在途挂单)。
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

/// hedge 定向限价单 (client 前缀标记意图, on_fill 按前缀入账):
/// LGS 卖开空 / LGB 买开多 / LBC 买平空 / LBO 买开多锁仓 / LCC 卖平多 / LCO 卖开空锁仓。
fn place_limit_ps(
    pair: &str,
    side: OrderSide,
    ps: &str,
    price: Decimal,
    size: Decimal,
    tag: &str,
    reduce_only: bool,
) -> OrderRequest {
    OrderRequest {
        client_order_id: format!("{tag}-{pair}"),
        pair: pair.to_string(),
        side,
        order_type: OrderType::Limit,
        price: Some(price),
        size,
        reduce_only,
        position_side: Some(ps.to_string()),
        action: OrderAction::Place,
        time_in_force: None,
        replace: None,
    }
}

/// 栈中一笔成交的持仓 (实际成交价 / 张数 / 成交时刻秒)。
#[derive(Debug, Clone, Copy)]
struct Lot {
    price: f64,
    qty: f64,
    ts: i64,
}

/// 序列化栈: "px:qty:ts|px:qty:ts|..."。
fn encode_stack(stack: &[Lot]) -> String {
    stack
        .iter()
        .map(|l| format!("{:.10}:{:.10}:{}", l.price, l.qty, l.ts))
        .collect::<Vec<_>>()
        .join("|")
}

/// 反序列化栈 (空串 → 空栈)。
fn decode_stack(s: &str) -> Vec<Lot> {
    if s.is_empty() {
        return vec![];
    }
    s.split('|')
        .filter_map(|item| {
            let mut it = item.split(':');
            let price = it.next()?.parse::<f64>().ok()?;
            let qty = it.next()?.parse::<f64>().ok()?;
            let ts = it.next()?.parse::<i64>().ok()?;
            Some(Lot { price, qty, ts })
        })
        .collect()
}

/// 策略实现 (状态机双向锁仓做市)。
#[derive(Default)]
pub struct LockGridFutures {
    quote_asset: String,
    halted: bool,
    fatal: f64,
    last_bar_ts: Option<i64>,
    // 状态机核心
    flag: i64,
    ask_stack: Vec<Lot>, // 已成交空单 (开空腿)
    bid_stack: Vec<Lot>, // 已成交多单 (开多腿)
    // 恒定张数
    ref_price: Option<f64>,
    qty0: f64,
    // 成交统计 (分腿)
    fill_count: i64,
    open_short_count: i64,
    open_long_count: i64,
    close_short_count: i64,
    close_long_count: i64,
    // 盈亏与费用
    realized_pnl: f64,
    fee_total: f64,
    // 可观测性
    ask_depth_max: i64,
    bid_depth_max: i64,
    flag_changes: i64,
    flag_violations: i64,
    // 拒单/跳过
    buy_rejects: i64,
    sell_rejects: i64,
    skip_notional: i64,
    // 爆仓
    liq_count: i64,
    liq_pnl: f64,
    // 停摆可观测性 (单位 = 主时钟 bar)
    stall_bars: i64,
    interval_secs: i64,
    stall_bar_ts: Option<i64>,
    stall_since: Option<i64>,
    stall_warned_at: Option<i64>,
    invested0: f64,
    // 状态持久化与重启注回、日志缓冲
    state: HashMap<String, String>,
    restored: HashMap<String, String>,
    logs: Vec<String>,
}

impl LockGridFutures {
    fn log(&mut self, ctx: &dyn Context, msg: String) {
        ctx.log(&msg);
        self.logs.push(msg);
    }

    fn pos_size(&self, ctx: &dyn Context, pair: &str, side: OrderSide) -> f64 {
        ctx.position_directional(pair, side).map(|p| p.size.to_f64().unwrap_or(0.0)).unwrap_or(0.0)
    }

    /// 总权益 (合约口径): 现金合计 + 钱包 + 逐向未实现盈亏。
    fn equity(&self, ctx: &dyn Context, pair: &str) -> f64 {
        let mut cash = 0.0f64;
        for asset in ["USDT", "USDC", "BUSD", "FDUSD", "TUSD", "DAI"] {
            if let Some(bal) = ctx.balance(asset) {
                cash += bal.to_f64().unwrap_or(0.0);
            }
        }
        let mut unrealized = 0.0f64;
        let mut has_dir = false;
        for side in [OrderSide::Buy, OrderSide::Sell] {
            if let Some(p) = ctx.position_directional(pair, side) {
                unrealized += p.unrealized_pnl.to_f64().unwrap_or(0.0);
                has_dir = true;
            }
        }
        if !has_dir {
            if let Some(p) = ctx.position(pair) {
                unrealized = p.unrealized_pnl.to_f64().unwrap_or(0.0);
            }
        }
        cash + ctx.wallets_total().to_f64().unwrap_or(0.0) + unrealized
    }

    fn state_get(&self, key: &str) -> Option<&String> {
        self.state.get(key)
    }

    fn state_set(&mut self, key: &str, value: String) {
        self.state.insert(key.to_string(), value);
    }

    fn state_f64(&self, key: &str, dflt: f64) -> f64 {
        self.state_get(key).and_then(|s| s.parse::<f64>().ok()).unwrap_or(dflt)
    }

    fn state_i64(&self, key: &str, dflt: i64) -> i64 {
        self.state_get(key).and_then(|s| s.parse::<i64>().ok()).unwrap_or(dflt)
    }

    fn save_state(&mut self) {
        self.state_set("flag", format!("{}", self.flag));
        self.state_set("ask_stack", encode_stack(&self.ask_stack));
        self.state_set("bid_stack", encode_stack(&self.bid_stack));
        self.state_set("ref_price", self.ref_price.map_or(String::new(), |v| format!("{:.10}", v)));
        self.state_set("qty0", format!("{:.10}", self.qty0));
        self.state_set("fill_count", format!("{}", self.fill_count));
        self.state_set("open_short_count", format!("{}", self.open_short_count));
        self.state_set("open_long_count", format!("{}", self.open_long_count));
        self.state_set("close_short_count", format!("{}", self.close_short_count));
        self.state_set("close_long_count", format!("{}", self.close_long_count));
        self.state_set("realized_pnl", format!("{:.10}", self.realized_pnl));
        self.state_set("fee_total", format!("{:.10}", self.fee_total));
        self.state_set("ask_depth_max", format!("{}", self.ask_depth_max));
        self.state_set("bid_depth_max", format!("{}", self.bid_depth_max));
        self.state_set("flag_changes", format!("{}", self.flag_changes));
        self.state_set("flag_violations", format!("{}", self.flag_violations));
        self.state_set("buy_rejects", format!("{}", self.buy_rejects));
        self.state_set("sell_rejects", format!("{}", self.sell_rejects));
        self.state_set("skip_notional", format!("{}", self.skip_notional));
        self.state_set("liq_count", format!("{}", self.liq_count));
        self.state_set("liq_pnl", format!("{:.10}", self.liq_pnl));
        self.state_set("invested0", format!("{:.10}", self.invested0));
        self.state_set("halted", if self.halted { "1" } else { "0" }.to_string());
    }

    /// 停摆 bar 计数 (单位 = 主时钟 bar): 同一 bar 内多条路径只计一次, 跨 bar 差值补计。
    fn bump_stall(&mut self, ts: Option<i64>) {
        if let Some(t) = ts {
            let key = t / self.interval_secs.max(1);
            match self.stall_bar_ts {
                Some(prev) if key > prev => self.stall_bars += key - prev,
                Some(_) => {}
                None => self.stall_bars += 1,
            }
            self.stall_bar_ts = Some(key);
        }
    }

    /// 首个决策 bar 换算固定张数 qty0 (续接已设则不重算)。
    fn ensure_qty0(&mut self, ctx: &mut dyn Context, mid: f64) {
        if self.qty0 > 0.0 {
            return;
        }
        if mid <= 0.0 {
            return;
        }
        let notional = num(ctx, "order_notional", 100.0);
        if notional <= 0.0 {
            return;
        }
        self.ref_price = Some(mid);
        // 张数 = 名义 / 参考价, 按 8 位精度向下取整。
        let raw = notional / mid;
        self.qty0 = (raw * 1e8).floor() / 1e8;
        let msg = format!(
            "[lock_grid_futures] 固定张数换算: ref_price={:.6} order_notional={:.2} -> qty0={:.8} 张 (每笔恒定)",
            mid, notional, self.qty0
        );
        self.log(ctx, msg);
        self.save_state();
    }

    /// 按当前 flag 状态构建挂单 (全撤 + 新单)。qty0 未就绪则仅回撤单指令。
    fn build_orders(&mut self, ctx: &mut dyn Context, pair: &str) -> Vec<OrderRequest> {
        let mid = match ctx.price(pair).and_then(|d| d.to_f64()) {
            Some(p) if p > 0.0 => p,
            _ => {
                let ts = ctx.now_utc().map(|t| t.timestamp());
                self.bump_stall(ts);
                return vec![cancel_pending(pair)];
            }
        };
        self.ensure_qty0(ctx, mid);
        if self.qty0 <= 0.0 {
            return vec![cancel_pending(pair)];
        }
        let spacing_pct = num_zeroable(ctx, "grid_spacing_pct", 0.01).clamp(0.0005, 1.0);
        let spread = spacing_pct * mid;
        let min_notional = num(ctx, "min_notional", 5.0);
        let q0 = self.qty0;

        // 防御性: 栈空但 flag 非 0 → 按不变量回正。
        if self.flag == 1 && self.ask_stack.is_empty() {
            self.flag = 0;
        }
        if self.flag == -1 && self.bid_stack.is_empty() {
            self.flag = 0;
        }

        let mut orders: Vec<OrderRequest> = vec![cancel_pending(pair)];
        let mut placed = 0;
        let d = |v: f64| Decimal::from_f64_retain(v);

        match self.flag {
            1 => {
                // 状态 B: 仅下方挂 Buy @ mid−spread。
                let top = self.ask_stack.last().map(|l| l.price).unwrap_or(mid);
                let px = mid - spread;
                let close = mid < top;
                let (tag, ro, ps) = if close { ("LBC", true, "short") } else { ("LBO", false, "long") };
                if px > 0.0 && q0 * px >= min_notional {
                    if let (Some(px_d), Some(sz)) = (d(px), d(q0)) {
                        orders.push(place_limit_ps(pair, OrderSide::Buy, ps, px_d, sz, tag, ro));
                        placed += 1;
                    }
                } else {
                    self.skip_notional += 1;
                }
            }
            -1 => {
                // 状态 C: 仅上方挂 Sell @ mid+spread。
                let top = self.bid_stack.last().map(|l| l.price).unwrap_or(mid);
                let px = mid + spread;
                let close = mid > top;
                let (tag, ro, ps) = if close { ("LCC", true, "long") } else { ("LCO", false, "short") };
                if q0 * px >= min_notional {
                    if let (Some(px_d), Some(sz)) = (d(px), d(q0)) {
                        orders.push(place_limit_ps(pair, OrderSide::Sell, ps, px_d, sz, tag, ro));
                        placed += 1;
                    }
                } else {
                    self.skip_notional += 1;
                }
            }
            _ => {
                // 状态 A: 上方卖开空 @ mid+spread, 下方买开多 @ mid−spread。
                let sell_px = mid + spread;
                let buy_px = mid - spread;
                if buy_px > 0.0 && q0 * buy_px >= min_notional {
                    if let (Some(px_d), Some(sz)) = (d(buy_px), d(q0)) {
                        orders.push(place_limit_ps(pair, OrderSide::Buy, "long", px_d, sz, "LGB", false));
                        placed += 1;
                    }
                } else {
                    self.skip_notional += 1;
                }
                if q0 * sell_px >= min_notional {
                    if let (Some(px_d), Some(sz)) = (d(sell_px), d(q0)) {
                        orders.push(place_limit_ps(pair, OrderSide::Sell, "short", px_d, sz, "LGS", false));
                        placed += 1;
                    }
                } else {
                    self.skip_notional += 1;
                }
            }
        }

        if placed == 0 {
            let ts = ctx.now_utc().map(|t| t.timestamp());
            self.bump_stall(ts);
            if self.stall_since.is_none() {
                self.stall_since = ts;
            }
            if let (Some(since), Some(t)) = (self.stall_since, ts) {
                if t - since >= 86_400 && self.stall_warned_at.is_none_or(|w| t - w >= 86_400) {
                    self.stall_warned_at = Some(t);
                    let msg = format!(
                        "[lock_grid_futures] [WARN] 停摆 ≥1 天: mid={:.4} 间距={:.4} 下无法挂单 \
                         (flag={} 小名义跳过 {} 次)",
                        mid, spread, self.flag, self.skip_notional
                    );
                    self.log(ctx, msg);
                }
            }
        } else if self.stall_since.is_some() {
            self.stall_since = None;
            self.stall_warned_at = None;
        }
        orders
    }

    /// 入账一笔网格成交, 返回 flag 变化后的新值 (由调用方触发重挂)。
    fn book_fill(&mut self, ctx: &mut dyn Context, fill: &OrderFill) {
        let px = fill.fill_price.to_f64().unwrap_or(0.0);
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);
        let ts = fill.timestamp.timestamp();
        let tag = fill
            .client_order_id
            .split('-')
            .next()
            .unwrap_or("")
            .to_string();
        let old_flag = self.flag;

        match tag.as_str() {
            "LGS" => {
                self.ask_stack.push(Lot { price: px, qty: size, ts });
                self.flag += 1;
                self.open_short_count += 1;
            }
            "LGB" => {
                self.bid_stack.push(Lot { price: px, qty: size, ts });
                self.flag -= 1;
                self.open_long_count += 1;
            }
            "LBC" => {
                if let Some(top) = self.ask_stack.pop() {
                    self.realized_pnl += (top.price - px) * size - fee;
                }
                self.flag -= 1;
                self.close_short_count += 1;
            }
            "LBO" => {
                self.bid_stack.push(Lot { price: px, qty: size, ts });
                self.flag -= 1;
                self.open_long_count += 1;
            }
            "LCC" => {
                if let Some(top) = self.bid_stack.pop() {
                    self.realized_pnl += (px - top.price) * size - fee;
                }
                self.flag += 1;
                self.close_long_count += 1;
            }
            "LCO" => {
                self.ask_stack.push(Lot { price: px, qty: size, ts });
                self.flag += 1;
                self.open_short_count += 1;
            }
            _ => {
                // 未知前缀: 按方向回退入账 (buy→开多, sell→开空)。
                if fill.side == OrderSide::Buy {
                    self.bid_stack.push(Lot { price: px, qty: size, ts });
                    self.flag -= 1;
                    self.open_long_count += 1;
                } else {
                    self.ask_stack.push(Lot { price: px, qty: size, ts });
                    self.flag += 1;
                    self.open_short_count += 1;
                }
            }
        }

        self.fee_total += fee;
        self.fill_count += 1;
        if self.flag != old_flag {
            self.flag_changes += 1;
        }
        self.ask_depth_max = self.ask_depth_max.max(self.ask_stack.len() as i64);
        self.bid_depth_max = self.bid_depth_max.max(self.bid_stack.len() as i64);

        // 不变量校验: flag == len(ask) − len(bid)。
        let expect = self.ask_stack.len() as i64 - self.bid_stack.len() as i64;
        if self.flag != expect {
            self.flag_violations += 1;
            let msg = format!(
                "[lock_grid_futures] [WARN] flag 不变量违例: flag={} 期望={} (ask {} bid {})",
                self.flag,
                expect,
                self.ask_stack.len(),
                self.bid_stack.len()
            );
            self.log(ctx, msg);
        }

        self.save_state();
        let msg = format!(
            "[FILL] #{} {} {} {:.8} @ {:.6} 费 {:.4} | flag {}→{} ask_depth {} bid_depth {}",
            self.fill_count,
            tag,
            fill.side,
            size,
            px,
            fee,
            old_flag,
            self.flag,
            self.ask_stack.len(),
            self.bid_stack.len()
        );
        self.log(ctx, msg);
    }

    /// 爆仓侧均值成本 (策略自记栈加权, LIQ 派发时引擎仓位可能已清)。
    fn liq_avg_cost(&self, side: OrderSide) -> f64 {
        let stack = if side == OrderSide::Sell { &self.ask_stack } else { &self.bid_stack };
        let mut notional = 0.0;
        let mut qty = 0.0;
        for l in stack {
            notional += l.price * l.qty;
            qty += l.qty;
        }
        if qty > 0.0 {
            notional / qty
        } else {
            0.0
        }
    }

    /// 续接重同步: 以引擎分侧仓位为真值裁剪/补齐两栈, 重建 flag。
    fn resync_to_engine(&mut self, ctx: &dyn Context, pair: &str) {
        let e_long = self.pos_size(ctx, pair, OrderSide::Buy);
        let e_short = self.pos_size(ctx, pair, OrderSide::Sell);
        let refp = self.ref_price.unwrap_or(0.0);
        let now = ctx.now_utc().map(|t| t.timestamp()).unwrap_or(0);
        let q0 = self.qty0;
        if q0 <= 0.0 {
            return;
        }
        let fit = |stack: &mut Vec<Lot>, target: f64| {
            let mut sum: f64 = stack.iter().map(|l| l.qty).sum();
            while sum > target + 1e-9 && !stack.is_empty() {
                let l = stack.pop().unwrap();
                sum -= l.qty;
            }
            while sum < target - 1e-9 {
                let qty = (target - sum).min(q0);
                stack.push(Lot { price: refp, qty, ts: now });
                sum += qty;
            }
        };
        fit(&mut self.ask_stack, e_short);
        fit(&mut self.bid_stack, e_long);
        self.flag = (self.ask_stack.len() as i64 - self.bid_stack.len() as i64).clamp(-1, 1);
        let msg = format!(
            "[lock_grid_futures] 续接重同步: 引擎多 {:.6} 空 {:.6} -> ask {} bid {} flag={}",
            e_long,
            e_short,
            self.ask_stack.len(),
            self.bid_stack.len(),
            self.flag
        );
        self.logs.push(msg.clone());
        ctx.log(&msg);
        self.save_state();
    }
}

impl Strategy for LockGridFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        self.quote_asset = detect_quote(&pair);
        let interval = {
            let v = cfg_str(ctx, "interval");
            if v.is_empty() {
                "1m".to_string()
            } else {
                v.to_string()
            }
        };
        ctx.need_klines("primary", &interval, 2);

        *self = LockGridFutures {
            quote_asset: self.quote_asset.clone(),
            restored: std::mem::take(&mut self.restored),
            ..Default::default()
        };
        self.state = self.restored.clone();
        self.interval_secs = interval_secs(&interval);
        self.invested0 = f64_of(ctx.balance(&self.quote_asset));

        // 断点续接: 恢复两栈、flag、qty0 与计数。
        let has_state = self.state_get("flag").is_some()
            || self.state_get("ask_stack").map(|s| !s.is_empty()).unwrap_or(false);
        if has_state {
            self.flag = self.state_i64("flag", 0);
            self.ask_stack = decode_stack(&self.state_get("ask_stack").cloned().unwrap_or_default());
            self.bid_stack = decode_stack(&self.state_get("bid_stack").cloned().unwrap_or_default());
            self.ref_price = self
                .state_get("ref_price")
                .cloned()
                .unwrap_or_default()
                .parse::<f64>()
                .ok()
                .filter(|v| *v > 0.0);
            self.qty0 = self.state_f64("qty0", 0.0);
            self.fill_count = self.state_i64("fill_count", 0);
            self.open_short_count = self.state_i64("open_short_count", 0);
            self.open_long_count = self.state_i64("open_long_count", 0);
            self.close_short_count = self.state_i64("close_short_count", 0);
            self.close_long_count = self.state_i64("close_long_count", 0);
            self.realized_pnl = self.state_f64("realized_pnl", 0.0);
            self.fee_total = self.state_f64("fee_total", 0.0);
            self.ask_depth_max = self.state_i64("ask_depth_max", 0);
            self.bid_depth_max = self.state_i64("bid_depth_max", 0);
            self.flag_changes = self.state_i64("flag_changes", 0);
            self.flag_violations = self.state_i64("flag_violations", 0);
            self.buy_rejects = self.state_i64("buy_rejects", 0);
            self.sell_rejects = self.state_i64("sell_rejects", 0);
            self.skip_notional = self.state_i64("skip_notional", 0);
            self.liq_count = self.state_i64("liq_count", 0);
            self.liq_pnl = self.state_f64("liq_pnl", 0.0);
            self.invested0 = self.state_f64("invested0", self.invested0);
            self.halted = self.state_get("halted").map(|s| s == "1").unwrap_or(false);
            if self.halted {
                self.fatal = 1.0;
                let msg = "[lock_grid_futures] 续接: 上次已停机(halted=true) -> 本次不再交易";
                self.log(ctx, msg.to_string());
            } else {
                let msg = format!(
                    "[lock_grid_futures] 续接: flag={} ask={} bid={} qty0={:.8}",
                    self.flag,
                    self.ask_stack.len(),
                    self.bid_stack.len(),
                    self.qty0
                );
                self.log(ctx, msg);
            }
            // 引擎仓位为真值重同步: 续接点若与持久化栈分叉 (重启间隙成交/部分成交), 以引擎
            // 分侧仓位为准裁剪/补齐栈, 使 "栈 ≡ 引擎仓位" 恒等式从续接点成立。
            if !self.halted {
                self.resync_to_engine(ctx, &pair);
            }
        }

        let msg = format!(
            "[lock_grid_futures] init pair={} quote={} 主时钟={} \
             order_notional={:.2} grid_spacing_pct={:.4} qty0={:.8}(0=待换算) \
             杠杆={:.1} 保证金模式=cross 持仓模式=hedge 初始现金={:.2}",
            pair.clone(),
            self.quote_asset.clone(),
            interval.clone(),
            num(ctx, "order_notional", 100.0),
            num_zeroable(ctx, "grid_spacing_pct", 0.01),
            self.qty0,
            num(ctx, "leverage", 5.0),
            self.invested0,
        );
        self.log(ctx, msg);
    }

    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.halted {
            return vec![];
        }
        let pair = cfg_str(ctx, "pair").to_string();
        // 决策节流: 只在主时钟新 bar 时重挂一次。
        let ts = match ctx.now_utc().map(|t| t.timestamp()) {
            Some(v) => v,
            None => return vec![],
        };
        if Some(ts) == self.last_bar_ts {
            return vec![];
        }
        self.last_bar_ts = Some(ts);
        self.build_orders(ctx, &pair)
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        let pair = cfg_str(ctx, "pair").to_string();
        let px = fill.fill_price.to_f64().unwrap_or(0.0);
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);

        // 爆仓判定: 停机不再产单。
        if fill.client_order_id.starts_with("LIQ-") {
            self.liq_count += 1;
            // LIQ- fill 的 side/position_side 即被平仓腿 (引擎按持仓方向记账, 非下单反向)。
            let closed_side = match fill.position_side.as_deref() {
                Some("short") => OrderSide::Sell,
                Some("long") => OrderSide::Buy,
                _ => fill.side,
            };
            let avg = self.liq_avg_cost(closed_side);
            let sign = if closed_side == OrderSide::Sell {
                avg - px
            } else {
                px - avg
            };
            self.liq_pnl += sign * size - fee;
            self.fill_count += 1;
            self.halted = true;
            self.fatal = 1.0;
            self.save_state();
            let msg = format!(
                "[lock_grid_futures] [FATAL] 💥 爆仓 -> 停机: 强平成交 {:.8} @ {:.6} (被平腿={:?} 费 {:.4}) \
                 -> 全撤在途挂单, 不再交易",
                size, px, closed_side, fee
            );
            self.log(ctx, msg);
            return vec![cancel_pending(&pair)];
        }

        // 期末强平 (--close-at-end): 按被平腿记账, 不再产单。
        if fill.client_order_id.starts_with("CLOSE-") {
            // CLOSE- fill 的 position_side 即被平仓腿 (side 为下单反向)。
            let closed_side = match fill.position_side.as_deref() {
                Some("short") => OrderSide::Sell,
                Some("long") => OrderSide::Buy,
                _ => if fill.side == OrderSide::Buy { OrderSide::Sell } else { OrderSide::Buy },
            };
            if closed_side == OrderSide::Sell {
                if let Some(top) = self.ask_stack.pop() {
                    self.realized_pnl += (top.price - px) * size - fee;
                }
                self.flag -= 1;
                self.close_short_count += 1;
            } else {
                if let Some(top) = self.bid_stack.pop() {
                    self.realized_pnl += (px - top.price) * size - fee;
                }
                self.flag += 1;
                self.close_long_count += 1;
            }
            self.fee_total += fee;
            self.fill_count += 1;
            self.save_state();
            let msg = format!(
                "[CLOSE] 期末强平 {:.8} @ {:.6} 被平腿={:?} 费 {:.4}",
                size, px, closed_side, fee
            );
            self.log(ctx, msg);
            return vec![];
        }

        // 网格成交: 按前缀入账 + 事件模型全撤重挂。
        self.book_fill(ctx, &fill);
        self.build_orders(ctx, &pair)
    }

    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if upd.status != OrderStatus::Rejected {
            return;
        }
        let tag = upd.client_order_id.split('-').next().unwrap_or("");
        if tag == "LGB" || tag == "LBO" {
            self.buy_rejects += 1;
        } else if tag == "LGS" || tag == "LCO" {
            self.sell_rejects += 1;
        }
        let msg = format!(
            "[lock_grid_futures] 挂单被拒: tag={} pair={} size={:.8} → 下 bar 重估",
            tag,
            upd.pair,
            upd.remaining_size.to_f64().unwrap_or(0.0)
        );
        self.log(ctx, msg);
        self.save_state();
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        let pos_l = self.pos_size(ctx, &pair, OrderSide::Buy);
        let pos_s = self.pos_size(ctx, &pair, OrderSide::Sell);
        let eq = self.equity(ctx, &pair);

        // 对账 1: 引擎分侧仓位 vs 策略栈剩余 (全撤重挂 + 整单撮合下应逐分闭合)。
        let ask_qty: f64 = self.ask_stack.iter().map(|l| l.qty).sum();
        let bid_qty: f64 = self.bid_stack.iter().map(|l| l.qty).sum();
        let recon_diff = (ask_qty - pos_s).abs() + (bid_qty - pos_l).abs();
        if !self.halted && recon_diff > 0.01 {
            let msg = format!(
                "[lock_grid_futures] [WARN] 仓位对账分叉: 引擎多 {:.8} 空 {:.8} vs 栈多 {:.8} 空 {:.8} \
                 (合计差 {:.8}) —— 存在未成交在途单或部分成交",
                pos_l, pos_s, bid_qty, ask_qty, recon_diff
            );
            self.log(ctx, msg);
        }

        let total_fee = self.fee_total;
        let mut msg = format!(
            "[lock_grid_futures] 停机(**不清仓**): flag={} 成交 {} | \
             开空 {} 开多 {} 平空 {} 平多 {} | 已实现盈亏 {:+.2} 费 {:.4} | \
             栈深峰 ask {} bid {} flag 变化 {} 违例 {} | 拒单(买 {} 卖 {}) 小名义跳过 {} | \
             期末多仓 {:.8} 空仓 {:.8} 权益 {:.2} / 爆仓 {} 次(损失 {:.2}) / 对账差 {:.8}",
            self.flag,
            self.fill_count,
            self.open_short_count,
            self.open_long_count,
            self.close_short_count,
            self.close_long_count,
            self.realized_pnl,
            total_fee,
            self.ask_depth_max,
            self.bid_depth_max,
            self.flag_changes,
            self.flag_violations,
            self.buy_rejects,
            self.sell_rejects,
            self.skip_notional,
            pos_l,
            pos_s,
            eq,
            self.liq_count,
            self.liq_pnl,
            recon_diff,
        );
        if self.invested0 > 0.0 {
            msg.push_str(&format!(
                " | 收益分解: 初始现金 {:.2} | 合计 {:+.2} (权益 − 初始现金)",
                self.invested0,
                eq - self.invested0
            ));
        }
        self.log(ctx, msg);

        // stat_* 导出
        self.state_set("stat_fill_count", format!("{}", self.fill_count));
        self.state_set("stat_open_short_count", format!("{}", self.open_short_count));
        self.state_set("stat_open_long_count", format!("{}", self.open_long_count));
        self.state_set("stat_close_short_count", format!("{}", self.close_short_count));
        self.state_set("stat_close_long_count", format!("{}", self.close_long_count));
        self.state_set("stat_realized_pnl", format!("{:.4}", self.realized_pnl));
        self.state_set("stat_fee_total", format!("{:.4}", total_fee));
        self.state_set("stat_ask_depth_max", format!("{}", self.ask_depth_max));
        self.state_set("stat_bid_depth_max", format!("{}", self.bid_depth_max));
        self.state_set("stat_flag", format!("{}", self.flag));
        self.state_set("stat_flag_changes", format!("{}", self.flag_changes));
        self.state_set("stat_flag_violations", format!("{}", self.flag_violations));
        self.state_set("stat_buy_rejects", format!("{}", self.buy_rejects));
        self.state_set("stat_sell_rejects", format!("{}", self.sell_rejects));
        self.state_set("stat_skip_notional", format!("{}", self.skip_notional));
        self.state_set("stat_stall_bars", format!("{}", self.stall_bars));
        self.state_set("stat_cash_final", format!("{:.2}", f64_of(ctx.balance(&self.quote_asset))));
        self.state_set("stat_equity_final", format!("{:.2}", eq));
        self.state_set("stat_invested0", format!("{:.2}", self.invested0));
        self.state_set("stat_pos_long_final", format!("{:.8}", pos_l));
        self.state_set("stat_pos_short_final", format!("{:.8}", pos_s));
        self.state_set("stat_recon_diff", format!("{:.8}", recon_diff));
        self.state_set("stat_liq_count", format!("{}", self.liq_count));
        self.state_set("stat_liq_pnl", format!("{:.4}", self.liq_pnl));
        self.state_set("stat_halted", if self.halted { "1" } else { "0" }.to_string());
        self.state_set("stat_eff_qty0", format!("{:.8}", self.qty0));
        self.state_set("stat_eff_ref_price", self.ref_price.map_or(String::new(), |v| format!("{:.6}", v)));
        self.state_set("stat_eff_order_notional", format!("{:.2}", num(ctx, "order_notional", 100.0)));
        self.state_set("stat_eff_grid_spacing_pct", format!("{:.4}", num_zeroable(ctx, "grid_spacing_pct", 0.01)));
        self.state_set("stat_eff_leverage", format!("{:.1}", num(ctx, "leverage", 5.0)));
        self.state_set("stat_eff_min_notional", format!("{:.2}", num(ctx, "min_notional", 5.0)));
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
    Ok(Box::<LockGridFutures>::default())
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

/// 清单 (状态机驱动的双向锁仓做市策略)。
pub fn manifest() -> StrategyManifest {
    StrategyManifest {
        id: "lock_grid_futures".into(),
        name: "状态机双向锁仓做市策略".into(),
        name_en: Some("State-Machine Two-Way Lock Market Maker".into()),
        market: "futures".into(),
        summary: "USDT-M 合约 hedge 双向持仓 + cross 全仓的状态机做市网格: 主时钟默认 1m, 每根 bar 按中间价 mid 在 mid∓间距 (默认 1%) 挂限价单 (maker 0 费率)。flag ∈ {−1,0,+1} 驱动三态: flag=0 双向开仓 (上卖开空、下买开多); flag=1 持空仅下方挂买 —— mid 低于栈顶成本则平空收割、否则开多锁仓; flag=−1 持多镜像。任一成交即全撤按新状态重挂 (事件模型)。恒定张数: 启动时 order_notional (默认 100U) ÷ 参考价换算 qty0, 此后每笔 (含平仓腿) 张数严格相同 (非马丁)。不加栈深上限, 靠全仓多空互抵扛保证金; 爆仓即停机。定位: 均值回归市收割 spread、趋势市锁仓等待回归。".into(),
        summary_en: Some("State-machine market-making grid on USDT-M futures (hedge positions + cross margin): on a 1m main clock it quotes limit orders at mid ± spacing (1% default) each bar with zero maker fee. A flag in {-1,0,+1} drives three states: flag=0 quotes both sides (sell-to-open-short above, buy-to-open-long below); flag=1 (holding a short) quotes only a buy below - closing the short on a pullback or opening a long to lock when price keeps rising; flag=-1 mirrors it for the long. Any fill cancels all and re-quotes per the new state (event model). Fixed contracts: qty0 = order_notional (100U default) / reference price at start, identical on every order including closes (no martingale). No stack-depth cap; cross long/short offset carries margin. Halts on liquidation.".into()),
        description: Some(r##"状态机驱动的双向锁仓做市策略 (hedge 双向持仓 + cross 全仓, 限价单事件模型)。

主时钟默认 1m, 每根 bar 取最新中间价 mid, 在 mid∓间距 (grid_spacing_pct, 默认 1%) 挂限价单,
maker 0 费率 (策略核心利润来源)。flag ∈ {−1, 0, +1} 是状态机核心, 恒等于 len(ask_stack) −
len(bid_stack):

- flag==0 (状态 A, 双向做市): 上方 Sell/开空 @ mid+间距, 下方 Buy/开多 @ mid−间距。卖成交 flag→1
  (进 ask_stack), 买成交 flag→−1 (进 bid_stack)。
- flag==1 (状态 B, 持空锁仓): 上方停挂, 仅下方 Buy @ mid−间距。若 mid < ask_stack 栈顶价 (回调有利)
  → 平空 (reduce_only, 弹出栈顶, flag→0); 若 mid ≥ 栈顶价 (续涨需锁) → 开多锁仓 (进 bid_stack, flag→0)。
- flag==−1 (状态 C, 持多锁仓): 下方停挂, 仅上方 Sell @ mid+间距。若 mid > bid_stack 栈顶价 (反弹有利)
  → 平多 (reduce_only, 弹出栈顶, flag→0); 若 mid ≤ 栈顶价 (续跌需锁) → 开空锁仓 (进 ask_stack, flag→0)。

任一成交即全撤、按新状态重挂 (事件模型); 每分钟 tick 同样全撤重挂。恒定张数: 首个决策 bar 取
ref_price=mid、qty0=order_notional÷ref_price, 此后每笔订单 (含平仓腿) 张数严格 = qty0 (非马丁)。

全仓 cross (多空未实现盈亏互抵、合并清算), 不加栈深上限 —— 趋势市两栈同步积累锁仓对, 净敞口≈0
由全仓扛保证金; 真发生爆仓 (引擎 LIQ- 强平) 即停机不再交易, 损失单列 stat_liq_pnl。期末核对
引擎分侧仓位与策略栈剩余 (误差应≈0), 并导出 flag 不变量违例计数 (应恒为 0)。

⚠ 风险提示: 均值回归震荡市反复收割 spread 获利; 单边不回头的行情两栈持续堆积锁仓, 已实现盈亏
被冻结为未实现浮亏, 需等回归才释放。maker 0 费率是本策略利润前提, 真实费率非零时收益被侵蚀。"##.into()),
        description_en: Some(r##"State-machine two-way lock-position market maker for USDT-M futures (hedge positions + cross margin, limit-order event model).

On a 1m main clock it takes the latest mid each bar and quotes limit orders at mid ± spacing (grid_spacing_pct, 1% default) with zero maker fee (the core profit source). flag in {-1,0,+1} is the state machine and always equals len(ask_stack) - len(bid_stack):

- flag=0 (two-way): sell-to-open-short at mid+spacing and buy-to-open-long at mid-spacing. A sell fill sets flag=1 (push ask_stack); a buy fill sets flag=-1 (push bid_stack).
- flag=1 (holding short): stop quoting above, place only a buy at mid-spacing. If mid < ask_stack top (pullback, profitable) close the short (reduce_only, pop top, flag->0); if mid >= top (rally, need to lock) open a long to lock (push bid_stack, flag->0).
- flag=-1 (holding long): mirror of flag=1 for the long side.

Any fill cancels all pending orders and re-quotes per the new state (event model); each 1m tick does the same. Fixed contracts: on the first decision bar ref_price = mid and qty0 = order_notional / ref_price; every order (including closes) then uses exactly qty0 (no martingale).

Cross margin (long/short unrealized PnL offset, combined liquidation), no stack-depth cap - in a trend both stacks accumulate lock pairs so net exposure stays near zero and cross carries the margin. A real forced liquidation halts the strategy for good (stat_liq_pnl). At stop it reconciles engine per-side positions against the stacks (diff ~0) and exports the flag-invariant violation count (must stay 0).

Warning: mean-reverting chop harvests the spread repeatedly; a one-way trend keeps piling up locked pairs so realized profit is frozen as unrealized loss until reversion. Zero maker fee is the profit premise; a real non-zero fee erodes returns."##.into()),
        suitable: Some("均值回归震荡市、可接受 maker 0 费率假设的合约做市网格用户".into()),
        unsuitable: Some("单边不回头的极端行情 (锁仓堆积、浮亏冻结); 真实非零 maker 费率 (利润前提失效)".into()),
        position_mode: Some("hedge".into()),
        default_leverage: Some(5.0),
        params: vec![
            p("pair", "合约对", "Contract Pair", ParamType::Str, "USDT-M 合约交易对(如 TSLABUSDT)", "USDT-M perpetual pair (e.g. TSLABUSDT)", None, true, "基础配置"),
            p("interval", "主时钟", "Primary Clock", ParamType::Str, "主时钟周期(默认 1m, 每根 bar 重挂一次)", "Main clock interval (default 1m, re-quote each bar)", Some(ConfigValue::String("1m".into())), false, "基础配置"),
            p("order_notional", "单笔名义金额", "Order Notional", ParamType::Float, "启动时换算固定张数的名义 USDT(默认 100); qty0=order_notional÷参考价, 此后每笔张数严格相同(非马丁)", "Notional in USDT used to derive the fixed contract count at start (default 100); qty0 = notional / reference price, then every order carries exactly qty0 (no martingale)", Some(ConfigValue::Float(100.0)), false, "订单"),
            p("grid_spacing_pct", "网格间距", "Grid Spacing", ParamType::Float, "挂单间距占 mid 比例(默认 0.01=1%, 上下各一个间距)", "Order spacing as a share of mid (default 0.01 = 1%, one spacing above and below)", Some(ConfigValue::Float(0.01)), false, "订单"),
        ],
        backtest: Some(ricow_strategy::BacktestToml {
            margin_mode: Some("cross".into()),
            leverage: Some(5.0),
            max_leverage: Some(10.0),
            fee_maker_bps: Some(0.0),
            fee_taker_bps: Some(0.0),
            fee_side: Some(0.0),
            min_notional: Some(5.0),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ricow_core::{Balance, Kline};

    fn test_config(params: &[(&str, ConfigValue)]) -> StrategyConfig {
        let mut map = HashMap::new();
        map.insert("pair".to_string(), ConfigValue::String("TESTUSDT".into()));
        map.insert("interval".to_string(), ConfigValue::String("1m".into()));
        map.insert("order_notional".to_string(), ConfigValue::Float(100.0));
        map.insert("grid_spacing_pct".to_string(), ConfigValue::Float(0.01));
        map.insert("leverage".to_string(), ConfigValue::Float(5.0));
        map.insert("min_notional".to_string(), ConfigValue::Float(5.0));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "lock_grid_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "hedge".into(),
            backtest: Some(ricow_strategy::BacktestToml {
                margin_mode: Some("cross".into()),
                leverage: Some(5.0),
                max_leverage: Some(10.0),
                fee_maker_bps: Some(0.0),
                fee_taker_bps: Some(0.0),
                fee_side: Some(0.0),
                min_notional: Some(5.0),
                ..Default::default()
            }),
        }
    }

    fn balance() -> Balance {
        Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO }
    }

    type Report = ricow_strategy::BacktestReport;

    fn stat<'a>(report: &'a Report, key: &str) -> &'a str {
        report
            .strategy_stats
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or("<missing>")
        }

    fn stat_i64(report: &Report, key: &str) -> i64 {
        stat(report, key).parse::<i64>().unwrap_or(i64::MIN)
    }

    fn stat_f64(report: &Report, key: &str) -> f64 {
        stat(report, key).parse::<f64>().unwrap_or(f64::NAN)
    }

    /// 通用不变量: flag 违例=0, 对账差≈0, 未停机。
    fn assert_invariants(report: &Report) {
        assert_eq!(stat_i64(report, "stat_flag_violations"), 0, "flag 不变量违例应恒为 0");
        assert!(stat_f64(report, "stat_recon_diff").abs() < 0.01, "仓位对账分叉: {}", stat(report, "stat_recon_diff"));
    }

    fn bar(i: i64, open: f64, low: f64, high: f64, close: f64) -> Kline {
        const MIN_MS: i64 = 60_000;
        let open_ms = 1_700_000_000_000 + i * MIN_MS;
        let d = |v: f64| Decimal::from_f64_retain(v).unwrap();
        Kline {
            open_time: chrono::DateTime::from_timestamp_millis(open_ms).unwrap(),
            open: d(open),
            high: d(high),
            low: d(low),
            close: d(close),
            volume: Decimal::from(1000),
            close_time: chrono::DateTime::from_timestamp_millis(open_ms + MIN_MS - 1).unwrap(),
        }
    }

    /// 围绕 center 的小幅震荡 (每根 bar 高低覆盖 ±0.5%, 逐步触发两侧成交)。
    fn push_osc(k: &mut Vec<Kline>, n: i64, center: f64, half: f64) {
        for i in 0..n {
            let up = i % 2 == 0;
            let (lo, hi) = if up { (center - half, center + half * 1.2) } else { (center - half * 1.2, center + half) };
            let o = if up { lo } else { hi };
            let c = if up { hi } else { lo };
            k.push(bar(k.len() as i64, o, lo, hi, c));
        }
    }

    #[test]
    fn test_manifest_declared() {
        let m = manifest();
        assert_eq!(m.id, "lock_grid_futures");
        assert_eq!(m.market, "futures");
        assert_eq!(m.position_mode.as_deref(), Some("hedge"));
        assert_eq!(m.default_leverage, Some(5.0));
        let bt = m.backtest.expect("内置策略必须声明 [backtest] 段");
        assert_eq!(bt.margin_mode.as_deref(), Some("cross"));
        assert_eq!(bt.leverage, Some(5.0));
        assert_eq!(bt.fee_maker_bps, Some(0.0));
        assert_eq!(bt.fee_taker_bps, Some(0.0));
        assert_eq!(bt.fee_side, Some(0.0));
        assert_eq!(bt.min_notional, Some(5.0));
        for key in ["pair", "interval", "order_notional", "grid_spacing_pct"] {
            assert!(m.params.iter().any(|p| p.key == key), "缺少参数 {key}");
        }
        for p in &m.params {
            if p.key == "pair" || p.key == "interval" {
                continue;
            }
            assert!(!ricow_strategy::is_engine_channel_key(&p.key), "参数键撞引擎通道键: {}", p.key);
        }
    }

    #[test]
    fn test_state_a_oscillation_harvest() {
        // 围绕 100 震荡, 半幅 1.2% (> 间距 1%): 两侧交替成交, 平空收割实现盈利。
        let mut k = Vec::new();
        push_osc(&mut k, 40, 100.0, 1.2);
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_fill_count") >= 2, "震荡应产生成交");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_state_b_close_short() {
        // 先上穿触发卖开空 (flag→1), 再回调触发平空 (LBC) 弹出栈顶、flag 回 0、实现盈利>0。
        let mut k = vec![bar(0, 100.0, 99.5, 101.5, 101.0)]; // mid≈100, 上穿 101 触发 LGS
        k.push(bar(1, 101.0, 99.0, 101.2, 99.5)); // 回调: 状态 B 买 @ mid−1% 触发 LBC 平空
        k.push(bar(2, 99.5, 99.0, 100.0, 99.5));
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_open_short_count") >= 1, "应开空");
        assert!(stat_i64(&report, "stat_close_short_count") >= 1, "回调应平空");
        assert!(stat_f64(&report, "stat_realized_pnl") > 0.0, "低卖高买回补应实现盈利");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_state_b_lock_open_long() {
        // 卖开空后价格续涨越过栈顶 → 状态 B 挂开多锁仓 (LBO), 双栈各积累、净敞口趋 0。
        let mut k = Vec::new();
        k.push(bar(0, 100.0, 99.5, 101.5, 101.0)); // LGS 开空 @ ~101
        // 持续上涨: mid 越过栈顶成本, 状态 B 挂 LBO (买开多), 回调触及即成交
        for i in 1..12i64 {
            let base = 101.0 + i as f64 * 0.8;
            k.push(bar(i, base, base - 1.2, base + 0.4, base - 1.0));
        }
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_open_short_count") >= 1, "应开空");
        assert!(stat_i64(&report, "stat_open_long_count") >= 1, "上涨应触发开多锁仓");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_state_c_mirror() {
        // 镜像: 先下穿触发买开多 (flag→−1), 再反弹触发平多 (LCC)。
        let mut k = vec![bar(0, 100.0, 98.5, 100.5, 99.0)]; // mid≈100, 下穿 99 触发 LGB
        k.push(bar(1, 99.0, 98.8, 101.0, 100.5)); // 反弹: 状态 C 卖 @ mid+1% 触发 LCC 平多
        k.push(bar(2, 100.5, 100.0, 101.0, 100.5));
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_open_long_count") >= 1, "应开多");
        assert!(stat_i64(&report, "stat_close_long_count") >= 1, "反弹应平多");
        assert!(stat_f64(&report, "stat_realized_pnl") > 0.0, "低买高卖应实现盈利");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_flag_invariant() {
        let mut k = Vec::new();
        push_osc(&mut k, 60, 100.0, 1.5);
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert_eq!(stat_i64(&report, "stat_flag_violations"), 0, "全程 flag 不变量不得违例");
        assert_invariants(&report);
    }

    #[test]
    fn test_fixed_qty_every_fill() {
        // 所有成交张数逐笔严格 = qty0 (含平仓腿)。
        let mut k = Vec::new();
        push_osc(&mut k, 40, 100.0, 1.2);
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        let qty0 = stat_f64(&report, "stat_eff_qty0");
        assert!(qty0 > 0.0, "qty0 应已换算");
        // 引擎分侧仓位 = 栈剩余, 每笔张数一致 → 期末仓位必为 qty0 的整数倍。
        let pos_l = stat_f64(&report, "stat_pos_long_final");
        let pos_s = stat_f64(&report, "stat_pos_short_final");
        let rem_l = (pos_l / qty0 - (pos_l / qty0).round()).abs();
        let rem_s = (pos_s / qty0 - (pos_s / qty0).round()).abs();
        assert!(rem_l < 1e-6 && rem_s < 1e-6, "期末仓位应为 qty0 整数倍: l={} s={} qty0={}", pos_l, pos_s, qty0);
        assert_invariants(&report);
    }

    #[test]
    fn test_same_bar_double_fill() {
        // 单根大波动 bar: 高低同时越过上下挂单价 → 两栈各 +1、flag 回 0。
        let mut k = vec![bar(0, 100.0, 98.0, 102.0, 100.0)]; // 一根 bar 覆盖 mid±2% > 间距 1%
        k.push(bar(1, 100.0, 99.5, 100.5, 100.0));
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        // 首根 bar 两侧都成交 → 至少各开 1 笔。
        assert!(stat_i64(&report, "stat_open_short_count") >= 1, "上穿应开空");
        assert!(stat_i64(&report, "stat_open_long_count") >= 1, "下穿应开多");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_gap_fill_at_open() {
        // 跳空 bar: 开盘已越过挂单价 → 引擎按开盘价成交, 栈记实际成交价 (非挂单价)。
        let mut k = vec![bar(0, 100.0, 99.5, 100.5, 100.0)]; // 首挂: 卖@101 买@99
        // 跳空高开: 开盘 105 越过卖单 101 → 按 105 成交 (非 101)。
        k.push(bar(1, 105.0, 104.0, 106.0, 105.0));
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_open_short_count") >= 1, "跳空高应开空");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_liq_halt() {
        // 开空后价格持续暴涨、锁仓买盘永不触及 → 裸空浮亏击穿全仓权益 → LIQ- 停机。
        let mut k = Vec::new();
        // bar0: mid≈100, 上穿卖单 101 触发 LGS 开空; 低 99.5 > 99 → 买单 LGB 不成交 (无对冲)。
        k.push(bar(0, 100.0, 99.5, 101.5, 101.0));
        // 单边暴涨: 状态 B 的 LBO 买盘 (mid−1%) 始终低于市价 → 不成交 → 裸空敞口持续放大。
        for i in 1..60i64 {
            let base = 101.0 * (1.03_f64).powi(i as i32);
            k.push(bar(i, base, base * 1.001, base * 1.02, base * 1.02));
        }
        // 名义 16000 @ 5x = 保证金 3200 (现金 10000 可开空, 但裸空遇 3x 涨幅必爆)。
        let params = [("order_notional", ConfigValue::Float(16_000.0))];
        let mut strategy = LockGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&params), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_open_short_count") >= 1, "应至少开一笔空");
        assert_eq!(stat_i64(&report, "stat_halted"), 1, "裸空暴涨应触发爆仓停机");
        assert!(
            stat_i64(&report, "stat_liq_count") >= 1,
            "应触发强平 (liq_count={})",
            stat(&report, "stat_liq_count")
        );
        assert!(
            stat_f64(&report, "stat_liq_pnl") < 0.0,
            "强平应有损失 (liq_pnl={} ask_max={})",
            stat(&report, "stat_liq_pnl"),
            stat(&report, "stat_ask_depth_max")
        );
    }

    #[test]
    fn test_state_restore_roundtrip() {
        let mut k = Vec::new();
        push_osc(&mut k, 30, 100.0, 1.2);
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        let qty0_first = stat_f64(&report, "stat_eff_qty0");
        let fills_first = stat_i64(&report, "stat_fill_count");
        let mut s2 = LockGridFutures::default();
        s2.state_restore(report.strategy_stats.clone());
        let report2 = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut s2, false);
        // 续接不得重算 qty0, 计数只增不减。
        assert_eq!(stat_f64(&report2, "stat_eff_qty0"), qty0_first, "qty0 续接应不变");
        assert!(
            stat_i64(&report2, "stat_fill_count") >= fills_first,
            "成交计数应延续不回退"
        );
        assert!(stat_f64(&report2, "stat_recon_diff").abs() < 0.01);
    }

    #[test]
    fn test_recon_diff_zero() {
        let mut k = Vec::new();
        push_osc(&mut k, 50, 100.0, 1.5);
        let mut strategy = LockGridFutures::default();
        let report = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_f64(&report, "stat_recon_diff").abs() < 0.01, "对账误差应≈0");
        assert_invariants(&report);
    }
}
