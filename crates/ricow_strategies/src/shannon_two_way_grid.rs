//! 合约香农双向持仓策略 (Rust 原生): hedge 持仓模式下的纯多头网格 (市价单事件模型)。
//!
//! 主时钟 1h; 信号周期 (默认 1h) EMA 快慢线金叉/死叉作为方向状态: 金叉只买、死叉只卖。
//! 间距是成交门槛 —— 买卖都要求 |现价 − 平衡价| > 最小网格间距 (间距 = max(atr_mult×ATR,
//! 下限×价格), 下限钳 ≥0.1%) 才市价成交; 成交后平衡价 := 成交价。
//!
//! 开局不建仓。金叉且尚无平衡价 → 首次交易 (不受门槛约束): 平衡价 := 现价 + 间距, 按投入
//! 资金播种 1:1 虚拟账本 (v_cash = v_total/2, v_pos = v_total/(2×平衡价)), 买量按"成交后
//! 恢复 1:1"含费修正公式 q_buy = (v_cash − v_pos·p) / (p·(2+f))。死叉且无平衡价 → 不处理。
//!
//! 买入开多 (position_side=long), 卖出平多 (reduce_only), 全程不产生空仓订单。卖量
//! q_sell = (v_pos·p − v_cash) / (p·(2−f)), cap 到引擎多仓 (有多少卖多少); 无仓位时影子
//! 卖出: 不下单, 虚拟账本按意向量推进、平衡价 := 现价 (虚拟账本是决策权威, 真实仓位是封顶
//! 执行, 分叉可观测)。买入名义受投入资金封顶 (v_pos·p + q·p ≤ v_total)。
//!
//! invest_amount 为含杠杆名义口径 (0 = 余额全额×杠杆), 杠杆 1~20; 全仓 cross;
//! 爆仓 (LIQ-) 即停机。断点续接持久化账本、平衡价与统计计数。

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

// ---- ctx 读取助手 ----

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

fn cfg_str<'a>(ctx: &'a dyn Context, key: &str) -> &'a str {
    ctx.config().get_str(key).unwrap_or("")
}

/// 主时钟周期标签 → 秒 (未知/空回退 3600)。
fn interval_secs(tf: &str) -> i64 {
    ricow_strategy::tf_ms_of(tf).map_or(3600, |ms| (ms / 1000).max(1))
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

/// hedge 定向市价单 (client 前缀标记: GRID-B 买开多 / GRID-S 卖平多)。
fn place_market_ps(
    pair: &str,
    side: OrderSide,
    ps: &str,
    size: Decimal,
    tag: &str,
    reduce_only: bool,
) -> OrderRequest {
    OrderRequest {
        client_order_id: format!("{tag}-{pair}"),
        pair: pair.to_string(),
        side,
        order_type: OrderType::Market,
        price: None,
        size,
        reduce_only,
        position_side: Some(ps.to_string()),
        action: OrderAction::Place,
        time_in_force: None,
        replace: None,
    }
}

fn signal_interval(ctx: &dyn Context) -> String {
    let v = cfg_str(ctx, "signal_interval");
    if v.is_empty() {
        "1h".to_string()
    } else {
        v.to_string()
    }
}

fn atr_interval(ctx: &dyn Context) -> String {
    let v = cfg_str(ctx, "atr_interval");
    if v.is_empty() {
        "1h".to_string()
    } else {
        v.to_string()
    }
}

/// 策略实现 (纯多头网格, 市价单事件模型)。
#[derive(Default)]
pub struct ShannonTwoWayGridFutures {
    quote_asset: String,
    halted: bool,
    fatal: f64,
    cost_checked: bool,
    last_bar_ts: Option<i64>,
    // 信号: 1 金叉态 / -1 死叉态 / 0 未定
    cross_state: i64,
    // 1:1 虚拟账本 (决策权威): 恒等式 v_cash = v_pos × lb
    lb: Option<f64>,
    v_total: f64,
    v_cash: f64,
    v_pos: f64,
    v_cash_seed: f64,
    v_pos_seed: f64,
    // 播种后尚未执行的首次交易 (不受间距门槛约束)
    first_pending: bool,
    // 真实成交累计 (账本恒等式核对)
    l_buy_notional: f64,
    l_buy_fee: f64,
    l_buy_qty: f64,
    l_buy_count: i64,
    l_sell_notional: f64,
    l_sell_fee: f64,
    l_sell_qty: f64,
    l_sell_count: i64,
    // 影子卖出 (死叉无仓位: 不下单, 虚拟按意向量推进)
    shadow_notional: f64,
    shadow_fee: f64,
    shadow_qty: f64,
    shadow_count: i64,
    // 引擎镜像
    r_long: f64,
    avg_l: f64,
    // 爆仓事件
    liq_count: i64,
    liq_pnl: f64,
    // 停摆可观测性 (单位 = 主时钟 bar)
    stall_bars: i64,
    interval_secs: i64,
    stall_bar_ts: Option<i64>,
    stall_since: Option<i64>,
    stall_warned_at: Option<i64>,
    // 计数
    fill_count: i64,
    skip_no_atr: i64,
    skip_no_signal: i64,
    skip_notional: i64,
    buy_rejects: i64,
    sell_rejects: i64,
    underfunded_buys: i64,
    // 方向不变量观测: 成交发生时信号状态与腿方向不符的笔数 (应恒为 0)
    l_buy_offstate: i64,
    l_sell_offstate: i64,
    invested0: f64,
    // 状态持久化与重启注回、日志缓冲
    state: HashMap<String, String>,
    restored: HashMap<String, String>,
    logs: Vec<String>,
}

impl ShannonTwoWayGridFutures {
    fn log(&mut self, ctx: &dyn Context, msg: String) {
        ctx.log(&msg);
        self.logs.push(msg);
    }

    fn pos_size(&self, ctx: &dyn Context, pair: &str, side: OrderSide) -> f64 {
        ctx.position_directional(pair, side).map(|p| p.size.to_f64().unwrap_or(0.0)).unwrap_or(0.0)
    }

    fn pos_entry(&self, ctx: &dyn Context, pair: &str, side: OrderSide) -> f64 {
        ctx.position_directional(pair, side)
            .map(|p| p.entry_price.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0)
    }

    /// 高周期指标 (TfCache 缓存 + 可见前缀, 无前视)。
    fn ema_tf(&self, ctx: &dyn Context, pair: &str, tf: &str, period: usize) -> Option<f64> {
        let now_ms = ctx.now_utc()?.timestamp_millis();
        ctx.tf_cache_ref(pair, tf).and_then(|c| c.ema(period, now_ms))
    }

    fn atr_tf(&self, ctx: &dyn Context, pair: &str, tf: &str, period: usize) -> Option<f64> {
        let now_ms = ctx.now_utc()?.timestamp_millis();
        ctx.tf_cache_ref(pair, tf).and_then(|c| c.atr(period, now_ms))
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
        self.state_set("cross_state", format!("{}", self.cross_state));
        self.state_set("lb", self.lb.map_or(String::new(), |v| format!("{v:.10}")));
        // 1:1 虚拟账本 (播种基线 + 现值)
        self.state_set("v_total", format!("{:.10}", self.v_total));
        self.state_set("v_cash", format!("{:.10}", self.v_cash));
        self.state_set("v_pos", format!("{:.10}", self.v_pos));
        self.state_set("v_cash_seed", format!("{:.10}", self.v_cash_seed));
        self.state_set("v_pos_seed", format!("{:.10}", self.v_pos_seed));
        self.state_set("first_pending", if self.first_pending { "1" } else { "0" }.to_string());
        // 真实成交累计
        self.state_set("l_buy_notional", format!("{:.10}", self.l_buy_notional));
        self.state_set("l_buy_fee", format!("{:.10}", self.l_buy_fee));
        self.state_set("l_buy_qty", format!("{:.10}", self.l_buy_qty));
        self.state_set("l_buy_count", format!("{}", self.l_buy_count));
        self.state_set("l_sell_notional", format!("{:.10}", self.l_sell_notional));
        self.state_set("l_sell_fee", format!("{:.10}", self.l_sell_fee));
        self.state_set("l_sell_qty", format!("{:.10}", self.l_sell_qty));
        self.state_set("l_sell_count", format!("{}", self.l_sell_count));
        // 影子卖出
        self.state_set("shadow_notional", format!("{:.10}", self.shadow_notional));
        self.state_set("shadow_fee", format!("{:.10}", self.shadow_fee));
        self.state_set("shadow_qty", format!("{:.10}", self.shadow_qty));
        self.state_set("shadow_count", format!("{}", self.shadow_count));
        // 计数
        self.state_set("fill_count", format!("{}", self.fill_count));
        self.state_set("skip_no_atr", format!("{}", self.skip_no_atr));
        self.state_set("skip_no_signal", format!("{}", self.skip_no_signal));
        self.state_set("skip_notional", format!("{}", self.skip_notional));
        self.state_set("buy_rejects", format!("{}", self.buy_rejects));
        self.state_set("sell_rejects", format!("{}", self.sell_rejects));
        self.state_set("underfunded_buys", format!("{}", self.underfunded_buys));
        self.state_set("l_buy_offstate", format!("{}", self.l_buy_offstate));
        self.state_set("l_sell_offstate", format!("{}", self.l_sell_offstate));
        self.state_set("invested0", format!("{:.10}", self.invested0));
        self.state_set("liq_count", format!("{}", self.liq_count));
        self.state_set("liq_pnl", format!("{:.10}", self.liq_pnl));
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

    /// 读取 ATR 并算出生效间距 (含下限 ≥0.1%); ATR 未就绪返回 None。
    fn base_spacing(&mut self, ctx: &dyn Context, pair: &str, price: f64) -> Option<f64> {
        let atr_mult = num(ctx, "atr_mult", 1.5);
        let atr_intv = atr_interval(ctx);
        let mut atr_period = num(ctx, "atr_period", 14.0).floor();
        if atr_period <= 0.0 {
            atr_period = 14.0;
        }
        let atr = self.atr_tf(ctx, pair, &atr_intv, atr_period as usize);
        let Some(atr) = atr.filter(|a| *a > 0.0) else {
            self.skip_no_atr += 1;
            let ts = ctx.now_utc().map(|t| t.timestamp());
            self.bump_stall(ts);
            if self.stall_since.is_none() {
                self.stall_since = ts;
            }
            return None;
        };
        let min_pct = num(ctx, "min_spacing_pct", 0.001).clamp(0.001, 1.0);
        Some((atr_mult * atr).max(min_pct * price))
    }

    /// 资金口径解析: invest_amount = 含杠杆名义总投入; 0 = 余额全额 × 杠杆。
    /// 返回 (名义总资金 v_total, 实际占用保证金 invest/杠杆)。
    fn resolve_capital(&self, ctx: &dyn Context, leverage: f64) -> (f64, f64) {
        let amt = num(ctx, "invest_amount", 0.0);
        if amt > 0.0 {
            (amt, amt / leverage)
        } else {
            let bal = f64_of(ctx.balance(&self.quote_asset));
            (bal * leverage, bal)
        }
    }

    /// 首次交易播种: 平衡价 := 现价 + 间距, 虚拟账本按投入资金 1:1 建立。
    fn seed_ledger(&mut self, ctx: &mut dyn Context, price: f64, spacing: f64, leverage: f64) {
        let (v_total, _) = self.resolve_capital(ctx, leverage);
        if v_total <= 0.0 {
            return;
        }
        let b0 = price + spacing;
        self.v_total = v_total;
        self.v_cash_seed = v_total / 2.0;
        self.v_pos_seed = v_total / (2.0 * b0);
        self.v_cash = self.v_cash_seed;
        self.v_pos = self.v_pos_seed;
        self.lb = Some(b0);
        self.first_pending = true;
        self.save_state();
        let msg = format!(
            "[shannon_two_way_grid_futures] 首次交易播种: 平衡价 {:.4} (现价 {:.4} + 间距 {:.4}), \
             虚拟 1:1: 现金 {:.2} 仓位 {:.6} (投入资金 {:.2})",
            b0, price, spacing, self.v_cash, self.v_pos, v_total
        );
        self.log(ctx, msg);
    }

    /// 金叉市价买开多: 1:1 恢复公式含费修正; 名义封顶投入资金; 量过小跳过。
    fn buy_order(
        &mut self,
        ctx: &mut dyn Context,
        pair: &str,
        price: f64,
        fee_side: f64,
        min_notional: f64,
        leverage: f64,
    ) -> Option<OrderRequest> {
        let mut q = (self.v_cash - self.v_pos * price) / (price * (2.0 + fee_side));
        if q <= 0.0 {
            return None;
        }
        // 名义封顶: 买后虚拟持仓价值不得超过投入资金 (保证金自然满足)
        let cap = (self.v_total - self.v_pos * price) / price;
        if q > cap {
            q = cap;
        }
        let notional = q * price;
        if notional < min_notional {
            self.skip_notional += 1;
            return None;
        }
        let avail = f64_of(ctx.balance(&self.quote_asset));
        let need = notional * (1.0 + (fee_side * 10000.0 + 20.0) / 10000.0) / leverage;
        if need > avail {
            self.underfunded_buys += 1;
            let msg = format!(
                "[shannon_two_way_grid_futures] [WARN] 买单超真实可用: 需保证金 {:.2} > 可用 {:.2} \
                 (名义 {:.2}, 杠杆 {:.1}) -> 照常下单, 引擎资金就绪后成交",
                need, avail, notional, leverage
            );
            self.log(ctx, msg);
        }
        Decimal::from_f64_retain(q)
            .map(|size| place_market_ps(pair, OrderSide::Buy, "long", size, "GRID-B", false))
    }

    /// 死叉市价卖平多: 1:1 恢复公式, cap 到引擎多仓; 无仓位 → 影子卖出 (虚拟推进, 无订单)。
    fn sell_orders(
        &mut self,
        ctx: &mut dyn Context,
        pair: &str,
        price: f64,
        fee_side: f64,
        min_notional: f64,
    ) -> Vec<OrderRequest> {
        let q = (self.v_pos * price - self.v_cash) / (price * (2.0 - fee_side));
        if q <= 0.0 {
            return vec![];
        }
        if self.r_long <= 1e-9 {
            // 影子卖出: 无仓可平, 虚拟账本按意向量推进, 平衡价 := 现价。
            self.v_cash += q * price * (1.0 - fee_side);
            self.v_pos -= q;
            self.lb = Some(price);
            self.shadow_notional += q * price;
            self.shadow_fee += q * price * fee_side;
            self.shadow_qty += q;
            self.shadow_count += 1;
            self.save_state();
            let msg = format!(
                "[shannon_two_way_grid_futures] 死叉无仓影子卖出: 意向 {:.6} @ {:.4} -> \
                 虚拟仓位 {:.6} 平衡 {:.4} (影子 {} 次)",
                q, price, self.v_pos, price, self.shadow_count
            );
            self.log(ctx, msg);
            return vec![];
        }
        let qs = q.min(self.r_long);
        let notional = qs * price;
        if notional < min_notional {
            self.skip_notional += 1;
            return vec![];
        }
        Decimal::from_f64_retain(qs)
            .map(|size| place_market_ps(pair, OrderSide::Sell, "long", size, "GRID-S", true))
            .into_iter()
            .collect()
    }

    /// 真实成交记账 (多腿): 现金/仓位 ± 实际量价费, 平衡价 := 成交价。
    fn book_fill(&mut self, ctx: &mut dyn Context, side: OrderSide, size: f64, px: f64, fee: f64) {
        if side == OrderSide::Buy {
            if self.cross_state != 1 {
                self.l_buy_offstate += 1;
            }
            self.v_cash -= size * px + fee;
            self.v_pos += size;
            self.l_buy_notional += size * px;
            self.l_buy_fee += fee;
            self.l_buy_qty += size;
            self.l_buy_count += 1;
        } else {
            if self.cross_state != -1 {
                self.l_sell_offstate += 1;
            }
            self.v_cash += size * px - fee;
            self.v_pos -= size;
            self.l_sell_notional += size * px;
            self.l_sell_fee += fee;
            self.l_sell_qty += size;
            self.l_sell_count += 1;
        }
        self.lb = Some(px);
        self.fill_count += 1;
        self.save_state();
        let msg = format!(
            "[FILL] #{} {} size={:.6} px={:.4} 费={:.4} | 平衡 {:.4} 虚拟现金 {:.2} 虚拟仓位 {:.6}",
            self.fill_count,
            side,
            size,
            px,
            fee,
            self.lb.unwrap_or(0.0),
            self.v_cash,
            self.v_pos,
        );
        self.log(ctx, msg);
    }
}

impl Strategy for ShannonTwoWayGridFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        self.quote_asset = detect_quote(&pair);
        let interval = {
            let v = cfg_str(ctx, "interval");
            if v.is_empty() {
                "1h".to_string()
            } else {
                v.to_string()
            }
        };
        ctx.need_klines("primary", &interval, 1000);
        let sig_intv = signal_interval(ctx);
        let ema_slow_need = (num(ctx, "ema_slow", 6.0).floor() as i64 * 5).clamp(24, 1000);
        ctx.need_klines("aux", &sig_intv, ema_slow_need as u32);
        let atr_intv = atr_interval(ctx);
        let mut atr_need = num(ctx, "atr_period", 14.0).floor() as i64 + 1;
        if atr_need < 24 {
            atr_need = 24;
        }
        if atr_intv != sig_intv {
            ctx.need_klines("aux", &atr_intv, atr_need as u32);
        }

        *self = ShannonTwoWayGridFutures {
            quote_asset: self.quote_asset.clone(),
            restored: std::mem::take(&mut self.restored),
            ..Default::default()
        };
        self.state = self.restored.clone();
        self.interval_secs = interval_secs(&interval);

        // 杠杆校验: 1~20 倍, 越界 FATAL 停机。
        let leverage = num(ctx, "leverage", 3.0);
        if !(1.0..=20.0).contains(&leverage) {
            self.halted = true;
            self.fatal = 1.0;
            let msg = format!(
                "[shannon_two_way_grid_futures] [FATAL] 杠杆越界 -> 停机: leverage={leverage:.2} 必须在 \
                 1~20 之间 (默认 3)"
            );
            self.log(ctx, msg);
            return;
        }

        self.invested0 = f64_of(ctx.balance(&self.quote_asset));

        // 断点续接: 恢复虚拟账本与累计计数, 引擎仓位为真值重同步。
        let lb_restored = self
            .state_get("lb")
            .cloned()
            .unwrap_or_default()
            .parse::<f64>()
            .ok()
            .filter(|v| *v > 0.0);
        if let Some(b) = lb_restored {
            self.lb = Some(b);
            self.v_total = self.state_f64("v_total", 0.0);
            self.v_cash = self.state_f64("v_cash", 0.0);
            self.v_pos = self.state_f64("v_pos", 0.0);
            self.v_cash_seed = self.state_f64("v_cash_seed", 0.0);
            self.v_pos_seed = self.state_f64("v_pos_seed", 0.0);
            self.first_pending = self.state_get("first_pending").map(|s| s == "1").unwrap_or(false);
            self.l_buy_notional = self.state_f64("l_buy_notional", 0.0);
            self.l_buy_fee = self.state_f64("l_buy_fee", 0.0);
            self.l_buy_qty = self.state_f64("l_buy_qty", 0.0);
            self.l_buy_count = self.state_i64("l_buy_count", 0);
            self.l_sell_notional = self.state_f64("l_sell_notional", 0.0);
            self.l_sell_fee = self.state_f64("l_sell_fee", 0.0);
            self.l_sell_qty = self.state_f64("l_sell_qty", 0.0);
            self.l_sell_count = self.state_i64("l_sell_count", 0);
            self.shadow_notional = self.state_f64("shadow_notional", 0.0);
            self.shadow_fee = self.state_f64("shadow_fee", 0.0);
            self.shadow_qty = self.state_f64("shadow_qty", 0.0);
            self.shadow_count = self.state_i64("shadow_count", 0);
            self.fill_count = self.state_i64("fill_count", 0);
            self.skip_no_atr = self.state_i64("skip_no_atr", 0);
            self.skip_no_signal = self.state_i64("skip_no_signal", 0);
            self.skip_notional = self.state_i64("skip_notional", 0);
            self.buy_rejects = self.state_i64("buy_rejects", 0);
            self.sell_rejects = self.state_i64("sell_rejects", 0);
            self.underfunded_buys = self.state_i64("underfunded_buys", 0);
            self.l_buy_offstate = self.state_i64("l_buy_offstate", 0);
            self.l_sell_offstate = self.state_i64("l_sell_offstate", 0);
            self.invested0 = self.state_f64("invested0", self.invested0);
            self.cross_state = self.state_i64("cross_state", 0);
            self.liq_count = self.state_i64("liq_count", 0);
            self.liq_pnl = self.state_f64("liq_pnl", 0.0);
            self.halted = self.state_get("halted").map(|s| s == "1").unwrap_or(false);
            self.cost_checked = true;
            self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
            self.avg_l = self.pos_entry(ctx, &pair, OrderSide::Buy);
            // 引擎仓位为真值重同步: 重锚虚拟仓位基线, 使镜像恒等式 (引擎多仓 = 虚拟仓位 −
            // 播种仓位 + 影子卖出量) 从续接点起成立。
            self.v_pos_seed = self.v_pos + self.shadow_qty - self.r_long;
            let msg = if self.halted {
                self.fatal = 1.0;
                "[shannon_two_way_grid_futures] 续接: 上次已停机(halted=true) -> 本次不再交易"
                    .to_string()
            } else {
                format!(
                    "[shannon_two_way_grid_futures] 续接: 平衡 {:.4} 多仓 {:.6} 虚拟仓位 {:.6}",
                    b, self.r_long, self.v_pos
                )
            };
            self.log(ctx, msg);
        } else {
            // 全新启动: 保证金校验 (invest_amount/杠杆 不得超过 quote 余额; 0 = 全额×杠杆天然满足)。
            let (v_total, margin_need) = self.resolve_capital(ctx, leverage);
            if v_total <= 0.0 {
                self.halted = true;
                self.fatal = 1.0;
                let msg = format!(
                    "[shannon_two_way_grid_futures] [FATAL] 投入资金非法 -> 停机: invest_amount={:.2} \
                     且余额为 0",
                    num(ctx, "invest_amount", 0.0)
                );
                self.log(ctx, msg);
                return;
            }
            if margin_need > self.invested0 + 1e-9 {
                self.halted = true;
                self.fatal = 1.0;
                let msg = format!(
                    "[shannon_two_way_grid_futures] [FATAL] 保证金不足 -> 停机: invest_amount={:.2} \
                     需保证金 {:.2} > 余额 {:.2} (杠杆 {:.1})",
                    num(ctx, "invest_amount", 0.0),
                    margin_need,
                    self.invested0,
                    leverage
                );
                self.log(ctx, msg);
                return;
            }
        }

        let msg = format!(
            "[shannon_two_way_grid_futures] init pair={pair} quote={} 主时钟={interval} \
             信号={sig_intv}×EMA{:.0}/{:.0} ATR={}×{:.0} mult={:.2} 间距下限={:.4} \
             投入资金={:.2}(0=全额×杠杆) 杠杆={:.1} 保证金模式=cross \
             fee_side={:.4} 初始现金={:.2}",
            self.quote_asset.clone(),
            num(ctx, "ema_fast", 3.0),
            num(ctx, "ema_slow", 6.0),
            atr_intv,
            num(ctx, "atr_period", 14.0).floor(),
            num(ctx, "atr_mult", 1.5),
            num(ctx, "min_spacing_pct", 0.001).clamp(0.001, 1.0),
            num(ctx, "invest_amount", 0.0),
            leverage,
            num(ctx, "fee_side", 0.0005),
            self.invested0,
        );
        self.log(ctx, msg);
    }

    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.halted {
            return vec![];
        }
        let pair = cfg_str(ctx, "pair").to_string();

        // 决策节流: 只在主时钟新 bar 时决策一次。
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
        let fee_side = num(ctx, "fee_side", 0.0005);
        let leverage = num(ctx, "leverage", 3.0);

        // 引擎仓位每决策 bar 重同步 (卖侧 cap 真值)。
        self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
        self.avg_l =
            if self.r_long > 0.0 { self.pos_entry(ctx, &pair, OrderSide::Buy) } else { 0.0 };

        // 网格运行期每 bar 先清历史在途 (未成交的旧市价单属过期决策)。
        let stale_sweep: Vec<OrderRequest> =
            if self.lb.is_some() { vec![cancel_pending(&pair)] } else { vec![] };

        // ATR → 生效间距。
        let Some(spacing) = self.base_spacing(ctx, &pair, price) else {
            if let Some(since) = self.stall_since {
                if ts - since >= 86_400 && self.stall_warned_at.is_none_or(|w| ts - w >= 86_400) {
                    self.stall_warned_at = Some(ts);
                    let msg = format!(
                        "[shannon_two_way_grid_futures] [WARN] 停摆 ≥1 天: ATR 未就绪已连续跳过 {} 根 bar",
                        self.skip_no_atr
                    );
                    self.log(ctx, msg);
                }
            }
            return stale_sweep;
        };

        // 成本门槛 (启动硬校验一次): 生效间距必须 ≥ 4×单边费率×价格。
        if !self.cost_checked {
            self.cost_checked = true;
            let need = 4.0 * fee_side * price;
            if spacing < need {
                self.halted = true;
                self.fatal = 1.0;
                self.save_state();
                let msg = format!(
                    "[shannon_two_way_grid_futures] [FATAL] 成本门槛不满足 -> 停机: 生效间距={:.6} \
                     (={:.4}% 价格) 必须 ≥ 4×fee_side×价格={:.6} (={:.4}%)",
                    spacing,
                    spacing / price * 100.0,
                    need,
                    need / price * 100.0
                );
                self.log(ctx, msg);
                return vec![];
            }
        }

        // EMA 交叉状态 (信号周期, 可见前缀无前视)。
        let sig_intv = signal_interval(ctx);
        let ema_f = self.ema_tf(ctx, &pair, &sig_intv, num(ctx, "ema_fast", 3.0).floor() as usize);
        let ema_s = self.ema_tf(ctx, &pair, &sig_intv, num(ctx, "ema_slow", 6.0).floor() as usize);
        let Some((ef, es)) = ema_f.zip(ema_s) else {
            self.skip_no_signal += 1;
            return stale_sweep;
        };
        let diff = ef - es;
        self.cross_state = if diff > 0.0 {
            1
        } else if diff < 0.0 {
            -1
        } else {
            self.cross_state
        };
        if self.lb.is_some() && self.stall_since.is_some() {
            self.stall_since = None;
            self.stall_warned_at = None;
        }

        let min_notional = num(ctx, "min_notional", 5.0);
        let mut trade: Vec<OrderRequest> = vec![];
        if self.cross_state == 1 {
            if self.lb.is_none() {
                self.seed_ledger(ctx, price, spacing, leverage);
            }
            let gated = self.first_pending || self.lb.is_some_and(|b| (price - b).abs() > spacing);
            if gated {
                if let Some(req) =
                    self.buy_order(ctx, &pair, price, fee_side, min_notional, leverage)
                {
                    self.first_pending = false;
                    trade.push(req);
                }
            }
        } else if self.cross_state == -1 {
            if let Some(b) = self.lb {
                if (price - b).abs() > spacing {
                    trade = self.sell_orders(ctx, &pair, price, fee_side, min_notional);
                }
            }
        }

        if !trade.is_empty() {
            let mut out = vec![cancel_pending(&pair)];
            out.append(&mut trade);
            return out;
        }
        // 无新单: 播种后每 bar 回传清途指令 (撤历史未成交市价单, 属过期决策)。
        stale_sweep
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        let px = fill.fill_price.to_f64().unwrap_or(self.lb.unwrap_or(0.0));
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);
        let pair = cfg_str(ctx, "pair").to_string();

        // 爆仓判定 (hedge cross 强平 fill 带 LIQ-{pair}-long 侧标): 停机不再产单。
        if fill.client_order_id.starts_with("LIQ-") {
            self.liq_count += 1;
            // 均值成本取策略自记账 (LIQ 派发时引擎仓位已清, pos_entry 不可得)。
            let avg_cost = if self.l_buy_qty > 0.0 {
                self.l_buy_notional / self.l_buy_qty
            } else {
                self.avg_l
            };
            self.liq_pnl += size * (px - avg_cost);
            self.fill_count += 1;
            self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
            self.halted = true;
            self.fatal = 1.0;
            self.save_state();
            let msg = format!(
                "[shannon_two_way_grid_futures] [FATAL] 💥 爆仓 -> 停机: 强平成交 {:.6} @ {:.4} \
                 (侧={:?} 费 {:.4}) -> 全撤在途挂单, 不再交易",
                size, px, fill.position_side, fee
            );
            self.log(ctx, msg);
            return vec![cancel_pending(&pair)];
        }

        // 期末强平 fill (--close-at-end): 按卖腿记账, 不再产单。
        if fill.client_order_id.starts_with("CLOSE-") {
            self.book_fill(ctx, OrderSide::Sell, size, px, fee);
            return vec![];
        }

        // 网格成交: GRID-B 买开多 / GRID-S 卖平多 (含无标记回退, 按方向入账)。
        self.book_fill(ctx, fill.side, size, px, fee);
        vec![]
    }

    /// 拒单回传: 市价单被拒 (小名义等) → 计数, 下一决策 bar 自然重估重试。
    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if upd.status != OrderStatus::Rejected {
            return;
        }
        if upd.client_order_id.starts_with("GRID-B") {
            self.buy_rejects += 1;
            let msg = format!(
                "[shannon_two_way_grid_futures] 买开多市价单被拒: pair={} size={:.6} → 下 bar 重估",
                upd.pair,
                upd.remaining_size.to_f64().unwrap_or(0.0)
            );
            self.log(ctx, msg);
            return;
        }
        if upd.client_order_id.starts_with("GRID-S") {
            self.sell_rejects += 1;
            let msg = format!(
                "[shannon_two_way_grid_futures] 卖平多市价单被拒: pair={} size={:.6} → 下 bar 重估",
                upd.pair,
                upd.remaining_size.to_f64().unwrap_or(0.0)
            );
            self.log(ctx, msg);
        }
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        let pos_l = self.pos_size(ctx, &pair, OrderSide::Buy);
        let eq = self.equity(ctx, &pair);

        // 对账 1: 现金恒等式 v_cash = 播种现金 − Σ买(名义+费) + Σ卖(名义−费) + Σ影子卖(名义−费)。
        let l_fee_total = self.l_buy_fee + self.l_sell_fee;
        let v_recon = self.v_cash_seed - (self.l_buy_notional + self.l_buy_fee)
            + (self.l_sell_notional - self.l_sell_fee)
            + (self.shadow_notional - self.shadow_fee);
        let v_recon_diff = self.v_cash - v_recon;
        if self.v_total > 0.0 && !self.halted && v_recon_diff.abs() > 0.01 {
            let msg = format!(
                "[shannon_two_way_grid_futures] [WARN] 虚拟账本现金恒等式核对失败: v_cash {:.4} vs \
                 重建 {:.4} (差 {:.4})",
                self.v_cash, v_recon, v_recon_diff
            );
            self.log(ctx, msg);
        }
        // 对账 2: 引擎多仓 = 虚拟仓位 − 播种仓位 + 影子卖出量 (真实成交镜像, 观测口径)。
        let mirror_expect = self.v_pos - self.v_pos_seed + self.shadow_qty;
        let mirror_diff = pos_l - mirror_expect;
        if self.v_total > 0.0 && !self.halted && mirror_diff.abs() > 0.01 {
            let msg = format!(
                "[shannon_two_way_grid_futures] [WARN] 仓位镜像分叉: 引擎多仓 {:.8} vs 重建 {:.8} \
                 (差 {:.8}) —— 存在未成交在途单或部分成交",
                pos_l, mirror_expect, mirror_diff
            );
            self.log(ctx, msg);
        }

        let mut msg = format!(
            "[shannon_two_way_grid_futures] 停机(**不清仓**): 信号={} 成交 {} | \
             买 {} 卖 {} 影子卖 {} (买名义 {:.2} 卖名义 {:.2} 影子名义 {:.2} 费 {:.4}) | \
             跳过(ATR {}, 信号 {}, 小名义 {}) 买拒 {} 卖拒 {} 资金不足买 {} | \
             期末多仓 {:.6} 平衡 {} | 虚拟现金 {:.2} 虚拟仓位 {:.6} | \
             权益 {:.2} / 爆仓 {} 次(损失 {:.2}) / 镜像差 {:.8}",
            if self.cross_state == 1 {
                "金叉"
            } else if self.cross_state == -1 {
                "死叉"
            } else {
                "未定"
            },
            self.fill_count,
            self.l_buy_count,
            self.l_sell_count,
            self.shadow_count,
            self.l_buy_notional,
            self.l_sell_notional,
            self.shadow_notional,
            l_fee_total + self.shadow_fee,
            self.skip_no_atr,
            self.skip_no_signal,
            self.skip_notional,
            self.buy_rejects,
            self.sell_rejects,
            self.underfunded_buys,
            pos_l,
            self.lb.map_or("nil".to_string(), |b| format!("{b:.4}")),
            self.v_cash,
            self.v_pos,
            eq,
            self.liq_count,
            self.liq_pnl,
            mirror_diff,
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
        self.state_set("stat_cross_state", format!("{}", self.cross_state));
        self.state_set("stat_fill_count", format!("{}", self.fill_count));
        self.state_set("stat_l_buy_count", format!("{}", self.l_buy_count));
        self.state_set("stat_l_sell_count", format!("{}", self.l_sell_count));
        self.state_set("stat_l_buy_qty", format!("{:.8}", self.l_buy_qty));
        self.state_set("stat_l_sell_qty", format!("{:.8}", self.l_sell_qty));
        self.state_set("stat_l_buy_notional", format!("{:.2}", self.l_buy_notional));
        self.state_set("stat_l_sell_notional", format!("{:.2}", self.l_sell_notional));
        self.state_set("stat_l_fee", format!("{:.4}", l_fee_total));
        self.state_set("stat_shadow_count", format!("{}", self.shadow_count));
        self.state_set("stat_shadow_qty", format!("{:.8}", self.shadow_qty));
        self.state_set("stat_shadow_notional", format!("{:.2}", self.shadow_notional));
        self.state_set("stat_shadow_fee", format!("{:.4}", self.shadow_fee));
        self.state_set("stat_fee_total", format!("{:.4}", l_fee_total + self.shadow_fee));
        self.state_set("stat_skip_no_atr", format!("{}", self.skip_no_atr));
        self.state_set("stat_skip_no_signal", format!("{}", self.skip_no_signal));
        self.state_set("stat_skip_notional", format!("{}", self.skip_notional));
        self.state_set("stat_buy_rejects", format!("{}", self.buy_rejects));
        self.state_set("stat_sell_rejects", format!("{}", self.sell_rejects));
        self.state_set("stat_underfunded_buys", format!("{}", self.underfunded_buys));
        self.state_set("stat_l_buy_offstate", format!("{}", self.l_buy_offstate));
        self.state_set("stat_l_sell_offstate", format!("{}", self.l_sell_offstate));
        self.state_set("stat_stall_bars", format!("{}", self.stall_bars));
        self.state_set("stat_cash_final", format!("{:.2}", f64_of(ctx.balance(&self.quote_asset))));
        self.state_set("stat_equity_final", format!("{:.2}", eq));
        self.state_set("stat_invested0", format!("{:.2}", self.invested0));
        self.state_set("stat_pos_long_final", format!("{:.8}", pos_l));
        self.state_set("stat_lb", self.lb.map_or(String::new(), |b| format!("{b:.6}")));
        self.state_set("stat_v_total", format!("{:.2}", self.v_total));
        self.state_set("stat_v_cash_final", format!("{:.2}", self.v_cash));
        self.state_set("stat_v_pos_final", format!("{:.6}", self.v_pos));
        self.state_set("stat_mirror_diff", format!("{:.8}", mirror_diff));
        self.state_set("stat_v_recon_diff", format!("{:.6}", v_recon_diff));
        self.state_set("stat_liq_count", format!("{}", self.liq_count));
        self.state_set("stat_liq_pnl", format!("{:.4}", self.liq_pnl));
        self.state_set("stat_halted", if self.halted { "1" } else { "0" }.to_string());
        self.state_set("stat_eff_leverage", format!("{:.1}", num(ctx, "leverage", 3.0)));
        self.state_set("stat_eff_invest_amount", format!("{:.2}", num(ctx, "invest_amount", 0.0)));
        self.state_set("stat_eff_signal_interval", signal_interval(ctx));
        self.state_set(
            "stat_eff_ema_fast",
            format!("{}", num(ctx, "ema_fast", 3.0).floor() as i64),
        );
        self.state_set(
            "stat_eff_ema_slow",
            format!("{}", num(ctx, "ema_slow", 6.0).floor() as i64),
        );
        self.state_set("stat_eff_atr_interval", atr_interval(ctx));
        self.state_set(
            "stat_eff_atr_period",
            format!("{}", num(ctx, "atr_period", 14.0).floor() as i64),
        );
        self.state_set("stat_eff_atr_mult", format!("{:.4}", num(ctx, "atr_mult", 1.5)));
        self.state_set(
            "stat_eff_min_spacing_pct",
            format!("{:.4}", num(ctx, "min_spacing_pct", 0.001).clamp(0.001, 1.0)),
        );
        self.state_set("stat_eff_fee_side", format!("{:.4}", num(ctx, "fee_side", 0.0005)));
        self.state_set("stat_eff_min_notional", format!("{:.2}", num(ctx, "min_notional", 5.0)));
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
    Ok(Box::<ShannonTwoWayGridFutures>::default())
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

/// 清单 (合约香农双向持仓策略)。
pub fn manifest() -> StrategyManifest {
    StrategyManifest {
        id: "shannon_two_way_grid_futures".into(),
        name: "合约香农双向持仓策略".into(),
        name_en: Some("Shannon Two-Way Grid (Futures)".into()),
        market: "futures".into(),
        summary: "USDT-M 合约 hedge 持仓模式下的纯多头网格 (市价单事件模型, 暂不对冲、不开空仓): 信号周期 (默认 1h) EMA 快慢线金叉死叉作为方向状态 —— 金叉市价买入开多、死叉市价卖出平多 (量 cap 到引擎多仓), 买卖都要求 |现价 − 平衡价| 超过最小网格间距才成交, 成交后平衡价 := 成交价。买卖量由 1:1 虚拟账本恢复公式计算; 开局不建仓, 首个金叉以 现价+间距 为平衡价播种虚拟账本后直接买入。投入资金 invest_amount 为含杠杆名义口径 (0 = 余额全额×杠杆)。全仓 cross, 杠杆 1~20 (默认 3), 爆仓即停机。间距 = max(atr_mult×ATR, 下限×价格)。定位: 长期运行、低风险、正向收益 (收益水平较低)。".into(),
        summary_en: Some("Long-only grid on USDT-M futures in hedge position mode (market-order event model, no short hedge for now): EMA fast/slow golden/dead cross state on the signal interval (1h by default) drives direction - golden cross market-buys to open the long, dead cross market-sells to close it (capped at the engine long), and either side only trades when |price - balance price| exceeds the minimum grid spacing; each fill resets the balance price to the fill price. Sizes come from the fee-corrected 1:1 virtual-ledger recovery formula. Starts flat: the first golden cross seeds the ledger at current price + spacing as the balance price, then buys. invest_amount is the leverage-included notional budget (0 = full balance x leverage). Cross margin, leverage 1-20 (default 3), halts on liquidation. Spacing = max(atr_mult x ATR, floor x price). Positioning: long-horizon, low-risk, steady positive carry (modest returns).".into()),
        description: Some(r##"合约香农双向持仓策略 (hedge 持仓模式, 当前纯多头运行, 暂不对冲): 唯一仓位为多仓, 全程不产生任何空仓订单。

持仓与信号: 买入开多 (position_side=long), 卖出平多 (reduce_only)。信号周期 (默认 1h) 的
EMA 快慢线 (默认 3/6, 可配) 金叉死叉作为方向状态: 金叉只买、死叉只卖。间距是成交门槛 ——
买卖都要求 |现价 − 平衡价| > 最小网格间距 (间距 = max(atr_mult × ATR(默认 1h×14),
最小间距下限 × 价格), 下限钳 ≥0.1% 防手续费磨损) 才市价成交, 成交后平衡价 := 成交价。

投入资金 invest_amount 为含杠杆名义口径 (例 30000@3x 实际占用保证金 10000; 0 = 启动时
余额全额×杠杆)。开局不建仓: 首个金叉时平衡价 := 现价 + 间距, 按投入资金播种 1:1 虚拟
账本 (虚拟现金 = 投入资金/2, 虚拟仓位 = 投入资金/(2×平衡价)), 随即按"成交后恢复 1:1"
含费修正公式市价买入 (首次交易不受间距门槛约束)。死叉时若尚无平衡价则不处理。

虚拟账本是决策权威: 买量 q_buy = (v_cash − v_pos·p) / (p·(2+f)), 名义封顶投入资金;
卖量 q_sell = (v_pos·p − v_cash) / (p·(2−f)), cap 到引擎多仓 (有多少卖多少)。无仓位时
死叉照常更新: 不下单, 但虚拟账本按意向量推进、平衡价 := 现价 (影子卖出, 单列统计)。

全仓 (cross): 权益跌破维持保证金即清算; 真发生爆仓 (引擎 LIQ- 强平成交) 即停机不再交易,
损失单列 stat_liq_pnl。期末核对两条恒等式: 虚拟现金重建、引擎多仓镜像 (虚拟仓位 − 播种
仓位 + 影子卖出量), 误差应≈0; 另导出方向不变量计数 (金叉只买/死叉只卖, 违例笔数应恒为 0)。
统计导出成交笔数/数量/名义/手续费、影子卖出、拒单与资金不足计数、stat_stall_bars
(停摆单位 = 主时钟 bar, 实盘与回测同口径)。

⚠ 风险提示: 金叉状态沿下跌持续低吸使多头敞口被动放大, 死叉状态反弹渐次平多; 单边不回头的
行情敞口单向累积, 宽幅震荡反复交叉会累积手续费。"##.into()),
        description_en: Some(r##"Shannon two-way-position mode (hedge) grid for USDT-M futures, currently running long-only (no short hedge): buys open the long, sells close it, and no short order is ever issued.

Signal: EMA fast/slow (default 3/6, configurable) golden/dead cross state on the signal interval (1h by default) drives direction - golden buys only, dead sells. Spacing is the trade gate: either side fires a market order only when |price - balance price| exceeds the minimum grid spacing (spacing = max(atr_mult x ATR (1h x 14 by default), a floor x price), floor clamped to at least 0.1%); each fill resets the balance price to the fill price.

invest_amount is the leverage-included notional budget (30000 at 3x uses 10000 margin; 0 = full balance x leverage). The run starts flat: on the first golden cross the balance price becomes current price + spacing, the 1:1 virtual ledger is seeded from the invested capital (virtual cash = capital/2, virtual position = capital/(2 x balance price)), and a market buy fires immediately (the first trade skips the spacing gate). A dead cross before any balance price does nothing.

The virtual ledger is the decision authority: q_buy = (v_cash - v_pos x p) / (p x (2+f)) capped so notional never exceeds the invested capital; q_sell = (v_pos x p - v_cash) / (p x (2-f)) capped at the engine long (sell what there is). With no position a dead cross still updates the model: no order is placed, but the virtual ledger advances by the intended size and the balance price moves to the current price (shadow sells, counted separately).

Cross margin (combined liquidation); a real forced liquidation halts the strategy for good (stat_liq_pnl). At stop two identities are reconciled (virtual cash rebuild, engine long = virtual position - seeded position + shadow-sold quantity), plus direction-invariant counters (golden buys only / dead sells only) which must stay 0.

Warning: in a one-way slide the golden state keeps buying dips so the long accumulates passively; in a one-way rally the dead state keeps selling into strength; wide choppy ranges accumulate fees through repeated crosses."##.into()),
        suitable: Some("追求长期低风险正向收益、希望趋势信号门控收割波动的合约网格用户".into()),
        unsuitable: Some("单边不回头的极端行情 (敞口持续累积); 极低波动 (间距低于成本门槛自动停机)".into()),
        position_mode: Some("hedge".into()),
        default_leverage: Some(3.0),
        params: vec![
            p("pair", "合约对", "Contract Pair", ParamType::Str, "USDT-M 合约交易对(如 SOLUSDT)", "USDT-M perpetual pair (e.g. SOLUSDT)", None, true, "基础配置"),
            p("interval", "主时钟", "Primary Clock", ParamType::Str, "主时钟周期(默认 1h, 每根 bar 决策一次)", "Main clock interval (default 1h, one decision per bar)", Some(ConfigValue::String("1h".into())), false, "基础配置"),
            p("signal_interval", "信号周期", "Signal Interval", ParamType::Str, "EMA 金叉死叉所用 K 线周期(默认 1h)", "Candle interval for EMA cross signals (default 1h)", Some(ConfigValue::String("1h".into())), false, "信号"),
            p("ema_fast", "EMA 快线", "EMA Fast", ParamType::Int, "快线周期(默认 3)", "Fast EMA period (default 3)", Some(ConfigValue::Integer(3)), false, "信号"),
            p("ema_slow", "EMA 慢线", "EMA Slow", ParamType::Int, "慢线周期(默认 6); 金叉/死叉状态决定买卖方向", "Slow EMA period (default 6); golden/dead cross state drives trade direction", Some(ConfigValue::Integer(6)), false, "信号"),
            p("invest_amount", "投入资金", "Invested Amount", ParamType::Float, "含杠杆的名义总投入(USDT, 对齐币安投入仓位价值口径; 例 30000@3x 实际占用保证金 10000)。0 = 启动时 quote 余额全额×杠杆", "Leverage-included notional budget in USDT (Binance-style; 30000 at 3x uses 10000 margin). 0 = full quote balance x leverage at start", Some(ConfigValue::Float(0.0)), false, "资金与杠杆"),
            p("atr_mult", "ATR 乘数", "ATR Multiplier", ParamType::Float, "网格间距 = atr_mult × ATR(默认 1.5)", "Grid spacing = atr_mult x ATR (default 1.5)", Some(ConfigValue::Float(1.5)), false, "网格间距"),
            p("atr_interval", "ATR K 线周期", "ATR Candle Interval", ParamType::Str, "用哪根 K 线算 ATR(默认 1h)", "Which candle interval ATR is computed on (default 1h)", Some(ConfigValue::String("1h".into())), false, "网格间距"),
            p("atr_period", "ATR 周期", "ATR Period", ParamType::Int, "ATR 回看根数(默认 14)", "Number of candles ATR looks back over (default 14)", Some(ConfigValue::Integer(14)), false, "网格间距"),
            p("min_spacing_pct", "最小间距(价格占比)", "Min Spacing (Price %)", ParamType::Float, "间距下限(占价格比例, 生效值钳 ≥0.001=0.1%); 生效间距 = max(atr_mult×ATR, 该下限×价格), 防 ATR 过窄被手续费磨损", "Spacing floor as a share of price, clamped to at least 0.001; guards against fee churn when volatility is too low", Some(ConfigValue::Float(0.001)), false, "网格间距"),
        ],
        backtest: Some(ricow_strategy::BacktestToml {
            margin_mode: Some("cross".into()),
            leverage: Some(3.0),
            max_leverage: Some(20.0),
            fee_maker_bps: Some(2.0),
            fee_taker_bps: Some(5.0),
            fee_side: Some(0.0005),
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
        map.insert("interval".to_string(), ConfigValue::String("1h".into()));
        map.insert("signal_interval".to_string(), ConfigValue::String("1h".into()));
        map.insert("ema_fast".to_string(), ConfigValue::Float(3.0));
        map.insert("ema_slow".to_string(), ConfigValue::Float(6.0));
        map.insert("atr_interval".to_string(), ConfigValue::String("1h".into()));
        map.insert("atr_period".to_string(), ConfigValue::Float(14.0));
        map.insert("atr_mult".to_string(), ConfigValue::Float(1.5));
        map.insert("min_spacing_pct".to_string(), ConfigValue::Float(0.001));
        map.insert("invest_amount".to_string(), ConfigValue::Float(0.0));
        map.insert("leverage".to_string(), ConfigValue::Float(3.0));
        map.insert("fee_side".to_string(), ConfigValue::Float(0.0005));
        map.insert("min_notional".to_string(), ConfigValue::Float(5.0));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "shannon_two_way_grid_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "hedge".into(),
            backtest: Some(ricow_strategy::BacktestToml {
                margin_mode: Some("cross".into()),
                leverage: Some(3.0),
                max_leverage: Some(10.0),
                fee_side: Some(0.0005),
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

    /// 两条账本恒等式 + 方向不变量 (所有非停机场景通用断言)。
    fn assert_invariants(report: &Report) {
        assert!(
            stat_f64(report, "stat_v_recon_diff").abs() < 0.01,
            "虚拟现金恒等式分叉: diff={}",
            stat_f64(report, "stat_v_recon_diff")
        );
        assert!(
            stat_f64(report, "stat_mirror_diff").abs() < 0.01,
            "仓位镜像分叉: diff={}",
            stat_f64(report, "stat_mirror_diff")
        );
        assert_eq!(stat_i64(report, "stat_l_buy_offstate"), 0, "金叉外买入违例");
        assert_eq!(stat_i64(report, "stat_l_sell_offstate"), 0, "死叉外卖出违例");
    }

    fn bar(i: i64, open: f64, low: f64, high: f64, close: f64) -> Kline {
        const HOUR_MS: i64 = 3_600_000;
        let open_ms = 1_700_000_000_000 + i * HOUR_MS;
        let d = |v: f64| Decimal::from_f64_retain(v).unwrap();
        Kline {
            open_time: chrono::DateTime::from_timestamp_millis(open_ms).unwrap(),
            open: d(open),
            high: d(high),
            low: d(low),
            close: d(close),
            volume: Decimal::from(1000),
            close_time: chrono::DateTime::from_timestamp_millis(open_ms + HOUR_MS - 1).unwrap(),
        }
    }

    /// 等差上升段 (接在已有序列尾部)。
    fn push_ramp(k: &mut Vec<Kline>, n: i64, start: f64, step: f64) {
        for i in 0..n {
            let o = start + step * i as f64;
            let c = start + step * (i + 1) as f64;
            k.push(bar(k.len() as i64, o, c.min(o) * 0.998, c.max(o) * 1.002, c));
        }
    }

    /// 等差下降段。
    fn push_dip(k: &mut Vec<Kline>, n: i64, start: f64, step: f64) {
        for i in 0..n {
            let o = start - step * i as f64;
            let c = start - step * (i + 1) as f64;
            k.push(bar(k.len() as i64, o, c * 0.998, o * 1.002, c));
        }
    }

    #[test]
    fn test_manifest_hedge_declared() {
        let m = manifest();
        assert_eq!(m.id, "shannon_two_way_grid_futures");
        assert_eq!(m.market, "futures");
        assert_eq!(m.position_mode.as_deref(), Some("hedge"));
        assert_eq!(m.default_leverage, Some(3.0));
        let bt = m.backtest.expect("内置策略必须声明 [backtest] 段");
        assert_eq!(bt.margin_mode.as_deref(), Some("cross"));
        assert_eq!(bt.leverage, Some(3.0));
        assert_eq!(bt.max_leverage, Some(20.0));
        assert_eq!(bt.fee_side, Some(0.0005));
        assert_eq!(bt.min_notional, Some(5.0));
        for key in [
            "pair",
            "interval",
            "signal_interval",
            "ema_fast",
            "ema_slow",
            "invest_amount",
            "atr_mult",
            "atr_interval",
            "atr_period",
            "min_spacing_pct",
        ] {
            assert!(m.params.iter().any(|p| p.key == key), "缺少参数 {key}");
        }
        for p in &m.params {
            // 引擎通道键 (pair/interval) 允许声明 (与 CLI 透传兼容), 其余不得撞。
            if p.key == "pair" || p.key == "interval" {
                continue;
            }
            assert!(
                !ricow_strategy::is_engine_channel_key(&p.key),
                "参数键撞引擎通道键: {}",
                p.key
            );
        }
    }

    #[test]
    fn test_no_trade_until_golden() {
        // 开局不建仓: 单边下跌 (死叉态) 无平衡价 → 全程零订单零成交零仓位。
        let mut k = Vec::new();
        push_ramp(&mut k, 25, 100.0, 1.0); // 预热 (ATR/EMA 就绪)
        push_dip(&mut k, 40, 125.0, 1.0); // 死叉态下跌
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert_eq!(stat_i64(&report, "stat_l_buy_count"), 0, "死叉不得买入");
        assert_eq!(stat_i64(&report, "stat_l_sell_count"), 0, "无平衡价不得卖出");
        assert_eq!(stat_i64(&report, "stat_shadow_count"), 0, "无平衡价不得影子卖出");
        assert_eq!(stat_f64(&report, "stat_pos_long_final"), 0.0);
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_first_trade_on_golden() {
        // 首个金叉: 播种 (平衡价 = 现价+间距) 后立即市价买入开多, 成交后平衡价 := 成交价。
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0);
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_l_buy_count") >= 1, "金叉首次交易应买入");
        assert!(stat_f64(&report, "stat_pos_long_final") > 0.0, "应持有引擎多仓");
        assert!(stat_f64(&report, "stat_lb") > 0.0, "平衡价应已建立");
        assert_eq!(stat_f64(&report, "stat_v_total"), 30_000.0, "投入资金 = 余额×杠杆");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_spacing_gate_blocks_churn() {
        // 缓升 (间距≈0.75 < 步长 1.0): 播种首买后价格持续高于平衡价, 1:1 买公式出负
        // → 全程仅首次交易一笔, 门槛与公式共同抑制追涨 churn。
        let mut k = Vec::new();
        push_ramp(&mut k, 60, 100.0, 1.0);
        let params = [("atr_mult", ConfigValue::Float(0.5))];
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&params), balance(), &k, &mut strategy, false);
        assert_eq!(stat_i64(&report, "stat_l_buy_count"), 1, "缓升应只有首次交易一笔");
        assert_eq!(stat_i64(&report, "stat_l_sell_count"), 0, "金叉态不得卖出");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_grid_buy_dip_sell_rally() {
        // 金叉段深回调 → 间距门槛触发加仓; 死叉段反弹 → 高抛平多。
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0); // 金叉预热 + 首买
        push_dip(&mut k, 10, 130.0, 2.0); // 金叉态回调: 每次跌破 平衡−间距 加仓
        push_ramp(&mut k, 12, 110.0, 2.0); // 回调转涨 (信号滞后翻金叉, 卖待死叉)
        push_dip(&mut k, 8, 134.0, 1.0); // 翻死叉
        push_ramp(&mut k, 12, 126.0, 1.5); // 死叉态反弹: 高抛平多
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_l_buy_count") >= 2, "回调段应低吸加仓");
        assert!(stat_i64(&report, "stat_l_sell_count") >= 1, "反弹段应高抛平多");
        assert_eq!(stat_i64(&report, "stat_halted"), 0);
        assert_invariants(&report);
    }

    #[test]
    fn test_sell_capped_at_position() {
        // 卖量 cap 到引擎多仓: 真实卖出数量不得超过真实买入数量。
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0);
        push_dip(&mut k, 10, 130.0, 2.0);
        push_ramp(&mut k, 12, 110.0, 2.0);
        push_dip(&mut k, 8, 134.0, 1.0);
        push_ramp(&mut k, 12, 126.0, 1.5);
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        assert!(
            stat_f64(&report, "stat_l_sell_qty") <= stat_f64(&report, "stat_l_buy_qty") + 1e-9,
            "卖出量不得超过买入量"
        );
        assert_invariants(&report);
    }

    #[test]
    fn test_notional_cap_invest_amount() {
        // 名义封顶: invest_amount=6000 → 引擎多仓名义 ≤ 6000 (期末价≈130)。
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0);
        push_dip(&mut k, 12, 130.0, 2.0); // 深回调连续低吸
        let params = [("invest_amount", ConfigValue::Float(6_000.0))];
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&params), balance(), &k, &mut strategy, false);
        assert!(stat_i64(&report, "stat_l_buy_count") >= 1);
        let pos = stat_f64(&report, "stat_pos_long_final");
        assert!(pos * 130.0 <= 6_600.0, "多仓名义应受投入资金封顶: pos={pos}");
        assert_invariants(&report);
    }

    #[test]
    fn test_liq_halt() {
        // 10x 满额投入 + 大间距 (首次交易买量 ∝ 间距) → 单笔大仓位遇崩盘 bar 权益击穿
        // 维持保证金 → LIQ- 停机。
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0);
        k.push(bar(30, 131.0, 35.0, 132.0, 40.0));
        for i in 31..35 {
            k.push(bar(i, 40.0, 38.0, 42.0, 39.0));
        }
        let params = [
            ("leverage", ConfigValue::Float(10.0)),
            ("invest_amount", ConfigValue::Float(100_000.0)),
            ("atr_mult", ConfigValue::Float(200.0)),
        ];
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&params), balance(), &k, &mut strategy, false);
        assert_eq!(stat_i64(&report, "stat_halted"), 1, "崩盘应触发爆仓停机");
        assert!(stat_i64(&report, "stat_liq_count") >= 1, "应触发强平");
        assert_eq!(stat_f64(&report, "stat_pos_long_final"), 0.0, "强平后多仓应清零");
        assert!(stat_f64(&report, "stat_liq_pnl") < 0.0);
    }

    #[test]
    fn test_state_restore_roundtrip() {
        let mut k = Vec::new();
        push_ramp(&mut k, 30, 100.0, 1.0);
        push_dip(&mut k, 6, 130.0, 2.0);
        let mut strategy = ShannonTwoWayGridFutures::default();
        let report =
            ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut strategy, false);
        let mut s2 = ShannonTwoWayGridFutures::default();
        s2.state_restore(report.strategy_stats.clone());
        let report2 = ricow_engine::run_backtest(test_config(&[]), balance(), &k, &mut s2, false);
        // 恢复态不得重新播种: 投入资金与虚拟仓位基线延续, 计数只增不减。
        assert_eq!(stat_f64(&report2, "stat_v_total"), stat_f64(&report, "stat_v_total"));
        assert!(
            stat_i64(&report2, "stat_l_buy_count") >= stat_i64(&report, "stat_l_buy_count"),
            "买入计数应延续不回退"
        );
        assert!(stat_f64(&report2, "stat_v_recon_diff").abs() < 0.01);
        assert!(stat_f64(&report2, "stat_mirror_diff").abs() < 0.01);
    }
}
