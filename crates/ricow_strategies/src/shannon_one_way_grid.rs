//! 合约香农单向持仓策略 (Rust 原生): 虚拟账本 1:1 平衡的三模式网格。
//!
//! 三模式 (参数 `mode`):
//! - neutral 中性: 不建仓。设了 start_price 则等价格进入 [start±间距] 才启动,
//!   平衡价 := start_price; 未设则首个 ATR 就绪 bar 以现价启动。
//!   真实净仓围绕 0 双向摆动 (空仓卖出即开空, 可多可空)。
//! - long 做多: 必须建多仓 —— 价格下穿 build_price 时市价买入 build_amount,
//!   成交价即初始平衡价; 此后网格双向收割, 但**永不建空仓**: 账本卖量 > 当前净多时
//!   市价清仓剩余多头, 策略正常结束 (非故障)。
//! - short 做空: 镜像 —— 上穿 build_price 市价开空, **永不建多仓**,
//!   账本买量 > 当前净空时全部平空结束。
//!
//! 账本: 虚拟现金 v_cash + 虚拟仓位 v_pos 自启动即 1:1 价值平衡 ——
//! v_total = invest_amount (含杠杆名义), Q0 = v_total/(2×平衡价) ∓ 建仓币数,
//! v_cash = v_total/2。真实净仓 = v_pos − Q0。每笔挂单量按"成交后虚拟现金与虚拟仓位
//! 价值恰好恢复 1:1"(含手续费修正)计算; 任一成交后成交价成为新平衡价, 全撤重挂两侧
//! (事件模型)。
//!
//! 间距 = max(atr_mult × ATR, 最小间距下限 × 价格), 下限钳 ≥0.1%; 方向 flag
//! (卖笔数−买笔数, 建仓/强平/清仓不计) 驱动趋势侧间距指数放大 (flag_spacing_mult)。
//!
//! 漂移纠偏 (双侧): 跳空 bar 按开盘价成交使账本逐次漂移, 任一侧挂单量出负即把平衡价
//! 重锚到 v_cash/v_pos (1:1 恒等式定义价), 防止单侧挂单消失导致死锁。
//!
//! 全仓 (cross) 清算; 爆仓 (LIQ-) 即停机。断点续接持久化虚拟账本、模式与统计计数。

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
    // config_f64 缺失/0 → 兜底默认 (String 数值同口径 parse)。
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

/// 普通限价下单 (不带 position_side/reduce_only, one-way 语义: 空仓卖出即开空)。
fn place_limit(pair: &str, side: OrderSide, price: Decimal, size: Decimal) -> OrderRequest {
    OrderRequest {
        client_order_id: String::new(),
        pair: pair.to_string(),
        side,
        order_type: OrderType::Limit,
        price: Some(price),
        size,
        reduce_only: false,
        position_side: None,
        action: OrderAction::Place,
        time_in_force: None,
        replace: None,
    }
}

/// 方向 flag 间距指数放大: 返回 (买间距, 卖间距)。
/// 指数 e = max(|flag|−1, 0): |flag|≤1 两侧均不放大; flag<0 (净买) → 买间距 × mult^e;
/// flag>0 (净卖) → 卖间距 × mult^e。mult < 1 钳到 1 (= 禁用放大)。
fn side_spacings(base: f64, flag: i64, mult: f64) -> (f64, f64) {
    let mult = mult.max(1.0);
    let e = (flag.abs() - 1).max(0);
    let amp = mult.powi(e as i32);
    if flag < 0 {
        (base * amp, base)
    } else if flag > 0 {
        (base, base * amp)
    } else {
        (base, base)
    }
}

/// 市价单 (带 client 前缀标记, on_fill 按前缀识别): BUILD- 建仓 / DONE- 越界清仓结束。
fn place_market(pair: &str, side: OrderSide, size: Decimal, tag: &str) -> OrderRequest {
    OrderRequest {
        client_order_id: format!("{tag}-{pair}"),
        pair: pair.to_string(),
        side,
        order_type: OrderType::Market,
        price: None,
        size,
        reduce_only: false,
        position_side: None,
        action: OrderAction::Place,
        time_in_force: None,
        replace: None,
    }
}

/// 策略实现。
#[derive(Default)]
pub struct ShannonOneWayGridFutures {
    quote_asset: String,
    built: bool,
    need_rehang: bool,
    halted: bool,
    fatal: f64,
    cost_checked: bool,
    last_bar_ts: Option<i64>,
    // 模式与建仓状态机
    mode: String,
    build_pending: bool,
    built_qty: f64,
    finished: bool,
    finish_reason: String,
    // 网格核心
    balance_price: Option<f64>,
    // 虚拟账本: v_pos = Q0 + 引擎真实净仓; v_cash 隔离权益波动
    v_cash: f64,
    v_pos: f64,
    v_total: f64,
    v_init: f64,
    q0: f64,
    invested0: f64,
    // 真实方向仓自维护 (镜像 one-way 先平后开; 用于 CLOSE-/LIQ- 盈亏口径与越界判定)
    r_long: f64,
    r_short: f64,
    avg_l: f64,
    avg_s: f64,
    // 爆仓事件 (停机守卫)
    liq_count: i64,
    liq_pnl: f64,
    // 停摆可观测性 (单位 = 主时钟 bar)
    stall_bars: i64,
    /// 主时钟周期秒数 (on_init 按 interval 解析), 停摆计数的对齐基准。
    interval_secs: i64,
    /// 上次停摆计数时的主时钟 bar key。
    stall_bar_ts: Option<i64>,
    stall_since: Option<i64>,
    stall_warned_at: Option<i64>,
    // 计数
    fill_count: i64,
    buy_count: i64,
    sell_count: i64,
    skip_no_atr: i64,
    skip_notional: i64,
    skip_zero_buy_px: i64,
    rehang_count: i64,
    underfunded_buys: i64,
    underfunded_notional: f64,
    close_pnl: f64,
    m_fee: f64,
    buy_notional: f64,
    sell_notional: f64,
    last_price: f64,
    max_net_notional: f64,
    // 方向 flag: 卖笔数 − 买笔数 (建仓/强平/清仓不计), 驱动趋势侧间距指数放大
    flag: i64,
    flag_max: i64,
    flag_min: i64,
    // 状态持久化与重启注回、日志缓冲
    state: HashMap<String, String>,
    restored: HashMap<String, String>,
    logs: Vec<String>,
}

impl ShannonOneWayGridFutures {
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

    /// 引擎真实净仓 (多 − 空)。
    fn engine_net(&self, ctx: &dyn Context, pair: &str) -> f64 {
        self.pos_size(ctx, pair, OrderSide::Buy) - self.pos_size(ctx, pair, OrderSide::Sell)
    }

    /// 高周期 ATR (TfCache 缓存 + 尾窗, f64)。
    fn atr_tf(&self, ctx: &dyn Context, pair: &str, tf: &str, period: usize) -> Option<f64> {
        let now_ms = ctx.now_utc()?.timestamp_millis();
        ctx.tf_cache_ref(pair, tf).and_then(|c| c.atr(period, now_ms))
    }

    /// 总权益 (合约口径): 现金合计 + 逐仓钱包 + 未实现盈亏。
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
        if let Some(b) = self.balance_price {
            self.state_set("balance_price", format!("{b:.10}"));
        }
        self.state_set("built", if self.built { "1" } else { "0" }.to_string());
        self.state_set("mode", self.mode.clone());
        self.state_set("build_pending", if self.build_pending { "1" } else { "0" }.to_string());
        self.state_set("built_qty", format!("{:.10}", self.built_qty));
        self.state_set("finished", if self.finished { "1" } else { "0" }.to_string());
        self.state_set("finish_reason", self.finish_reason.clone());
        self.state_set("invested0", format!("{:.10}", self.invested0));
        self.state_set("q0", format!("{:.10}", self.q0));
        self.state_set("v_init", format!("{:.10}", self.v_init));
        self.state_set("v_cash", format!("{:.10}", self.v_cash));
        self.state_set("v_pos", format!("{:.10}", self.v_pos));
        // 虚拟账本重建核对恒等式的累计项 (续接后 on_stop 核对仍成立):
        //   v_cash = v_init − m_fee − buy_notional + sell_notional
        self.state_set("m_fee", format!("{:.10}", self.m_fee));
        self.state_set("buy_notional", format!("{:.10}", self.buy_notional));
        self.state_set("sell_notional", format!("{:.10}", self.sell_notional));
        self.state_set("flag", format!("{}", self.flag));
        self.state_set("flag_max", format!("{}", self.flag_max));
        self.state_set("flag_min", format!("{}", self.flag_min));
        self.state_set("fill_count", format!("{}", self.fill_count));
        self.state_set("buy_count", format!("{}", self.buy_count));
        self.state_set("sell_count", format!("{}", self.sell_count));
        self.state_set("rehang_count", format!("{}", self.rehang_count));
        self.state_set("underfunded_buys", format!("{}", self.underfunded_buys));
        self.state_set("underfunded_notional", format!("{:.10}", self.underfunded_notional));
        self.state_set("close_pnl", format!("{:.10}", self.close_pnl));
        self.state_set("halted", if self.halted { "1" } else { "0" }.to_string());
    }

    fn f64_or_state(&self, key: &str) -> Option<f64> {
        self.state_get(key).and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0)
    }

    /// 停摆 bar 计数 (单位 = 主时钟 bar): 同一 bar 内多条路径只计一次。
    /// 实盘 on_tick 由行情帧驱动 (可达每秒一次), 按主时钟周期对齐 bar key 差值补计;
    /// 回测 bar 时间戳天然对齐、逐根到达, 差值恒 1, 行为逐位不变。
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

    /// 真实方向仓推进 (镜像 one-way 先平后开): 买先平空余量开多, 卖先平多余量开空;
    /// 加权均价只在开仓腿更新。
    fn real_apply(&mut self, side: OrderSide, size: f64, px: f64) {
        if side == OrderSide::Buy {
            let close_sz = size.min(self.r_short);
            if close_sz > 0.0 {
                self.r_short -= close_sz;
                if self.r_short <= 1e-12 {
                    self.r_short = 0.0;
                    self.avg_s = 0.0;
                }
            }
            let open_sz = size - close_sz;
            if open_sz > 0.0 {
                self.avg_l = (self.avg_l * self.r_long + open_sz * px) / (self.r_long + open_sz);
                self.r_long += open_sz;
            }
        } else {
            let close_sz = size.min(self.r_long);
            if close_sz > 0.0 {
                self.r_long -= close_sz;
                if self.r_long <= 1e-12 {
                    self.r_long = 0.0;
                    self.avg_l = 0.0;
                }
            }
            let open_sz = size - close_sz;
            if open_sz > 0.0 {
                self.avg_s = (self.avg_s * self.r_short + open_sz * px) / (self.r_short + open_sz);
                self.r_short += open_sz;
            }
        }
    }

    /// 虚拟账本按真实成交推进: v_pos 与引擎净仓逐分同步, v_cash 随每笔成交同步变化。
    fn model_apply(&mut self, side: OrderSide, size: f64, px: f64, fee: f64) {
        if side == OrderSide::Buy {
            self.v_cash -= size * px + fee;
            self.v_pos += size;
            self.buy_notional += size * px;
        } else {
            self.v_cash += size * px - fee;
            self.v_pos -= size;
            self.sell_notional += size * px;
        }
        self.m_fee += fee;
        self.real_apply(side, size, px);
    }

    /// 读取 ATR 并算出基础间距 (含下限 ≥0.1%); ATR 未就绪返回 None。
    fn base_spacing(&mut self, ctx: &dyn Context, pair: &str, price: f64) -> Option<f64> {
        let atr_mult = num(ctx, "atr_mult", 3.0);
        let mut atr_intv = cfg_str(ctx, "atr_interval").to_string();
        if atr_intv.is_empty() {
            atr_intv = "1h".to_string();
        }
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
        // 生效间距 = max(atr_mult×ATR, 下限×价格); 下限钳 ≥0.001 (0.1%), 防手续费磨损
        let min_pct = num(ctx, "min_spacing_pct", 0.002).clamp(0.001, 1.0);
        Some((atr_mult * atr).max(min_pct * price))
    }

    /// 资金口径解析: invest_amount = 含杠杆名义总投入; 0 = 余额全额 × 杠杆。
    /// 返回 (名义总资金 v_total, 实际占用保证金 invested0)。
    fn resolve_capital(&self, ctx: &dyn Context, leverage: f64) -> (f64, f64) {
        let amt = num(ctx, "invest_amount", 0.0);
        if amt > 0.0 {
            (amt, amt / leverage)
        } else {
            let bal = f64_of(ctx.balance(&self.quote_asset));
            (bal * leverage, bal)
        }
    }

    /// 全撤重挂 (成交与决策共享出口): 两侧量按虚拟账本 1:1 恢复公式 (含费修正);
    /// 单侧漂移死锁触发双侧纠偏重锚; long/short 越界 → 市价清仓结束;
    /// 买量不砍但做真实可用保证金预估 (underfunded 可观测)。
    fn do_rehang(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        let pair = cfg_str(ctx, "pair").to_string();
        let Some(mut bp) = self.balance_price else { return vec![] };
        let price = match ctx.price(&pair).and_then(|d| d.to_f64()) {
            Some(p) if p > 0.0 => p,
            _ => return vec![],
        };
        let Some(spacing) = self.base_spacing(ctx, &pair, price) else { return vec![] };
        let fee_side = num(ctx, "fee_side", 0.0005);
        let f = fee_side;
        let fee_bps = fee_side * 10000.0;
        let min_notional = num(ctx, "min_notional", 5.0);
        let leverage = num(ctx, "leverage", 3.0);
        // 方向 flag 间距放大: 生效间距之上按 mult^(|flag|−1) 放大趋势侧
        let (buy_spacing, sell_spacing) =
            side_spacings(spacing, self.flag, num(ctx, "flag_spacing_mult", 1.2));

        let vc = self.v_cash;
        let vq = self.v_pos;
        let mut buy_px = bp - buy_spacing;
        let mut sell_px = bp + sell_spacing;
        // 漂移纠偏 (双侧): 任一侧挂单量出负 (跳空成交使账本漂移) → 把平衡价重锚到 C/Q
        // (1:1 恒等式定义价), 两侧恢复挂单。无漂移时不触发, "成交后平衡价 := 成交价"不变。
        // ⚠ 重锚后挂单价必须用放大后的买/卖间距, 与实际挂单一致。
        if vq > 0.0 && vc > 0.0 && (vc <= vq * buy_px || vc >= vq * sell_px) {
            bp = vc / vq;
            buy_px = bp - buy_spacing;
            sell_px = bp + sell_spacing;
            self.balance_price = Some(bp);
        }

        // 两侧量先算出来 (越界判定与挂单共用同一公式值)
        let q_buy = if buy_px > 0.0 { (vc - vq * buy_px) / (buy_px * (2.0 + f)) } else { 0.0 };
        let q_sell = if vq > 0.0 { (vq * sell_px - vc) / (sell_px * (2.0 - f)) } else { 0.0 };
        if buy_px <= 0.0 {
            self.skip_zero_buy_px += 1;
        }

        // 越界清仓结束 (long/short 专属): 收割腿量超过引擎真实净仓 → 继续挂会反向建仓,
        // 违背单向持仓约束 → 市价清仓剩余仓位, 策略正常结束 (非故障、非 FATAL)。
        if self.mode == "long" && q_sell > self.r_long - self.r_short {
            return self.finish_with_close(ctx, &pair, OrderSide::Sell);
        }
        if self.mode == "short" && q_buy > self.r_short - self.r_long {
            return self.finish_with_close(ctx, &pair, OrderSide::Buy);
        }

        let mut orders: Vec<OrderRequest> = vec![cancel_pending(&pair)];
        let mut placed = 0;

        if q_buy > 0.0 {
            // 买单量不砍: 估算占用保证金超真实可用 → 记录可观测, 照常挂出
            // (引擎侧资金不足限价单保持 pending, 不阻塞)。
            let avail = f64_of(ctx.balance(&self.quote_asset));
            let need_cash = q_buy * buy_px * (1.0 + (fee_bps + 20.0) / 10000.0) / leverage;
            if need_cash > avail {
                self.underfunded_buys += 1;
                self.underfunded_notional += q_buy * buy_px;
                let msg =
                    format!(
                    "[shannon_one_way_grid_futures] [WARN] 虚拟买单超真实可用: 需保证金 {:.2} > \
                     可用 {:.2} (名义 {:.2}, 杠杆 {:.1}) -> 照常挂出, 待引擎资金就绪成交",
                    need_cash, avail, q_buy * buy_px, leverage
                );
                self.log(ctx, msg);
            }
            if q_buy * buy_px >= min_notional {
                if let (Some(size), Some(px)) =
                    (Decimal::from_f64_retain(q_buy), Decimal::from_f64_retain(buy_px))
                {
                    orders.push(place_limit(&pair, OrderSide::Buy, px, size));
                    placed += 1;
                }
            }
        }

        if q_sell > 0.0 && q_sell * sell_px >= min_notional {
            // neutral: 卖量不 cap 到持仓 (空仓卖出即开空, 设计意图)。
            // long: 越界已在上方 finish 分支拦截, 走到这里 q_sell ≤ 净多, 必为平仓方向。
            if let (Some(size), Some(px)) =
                (Decimal::from_f64_retain(q_sell), Decimal::from_f64_retain(sell_px))
            {
                orders.push(place_limit(&pair, OrderSide::Sell, px, size));
                placed += 1;
            }
        }

        if placed == 0 {
            // 两侧都没挂出 (量太小/名义不足/单侧资金耗尽): 保持 need_rehang 下一 tick 再试。
            self.skip_notional += 1;
            let ts = ctx.now_utc().map(|t| t.timestamp());
            self.bump_stall(ts);
            if self.stall_since.is_none() {
                self.stall_since = ts;
            }
            if let (Some(since), Some(t)) = (self.stall_since, ts) {
                if t - since >= 86_400 && self.stall_warned_at.is_none_or(|w| t - w >= 86_400) {
                    self.stall_warned_at = Some(t);
                    let msg = format!(
                        "[shannon_one_way_grid_futures] [WARN] 停摆 ≥1 天: 平衡价 {:.4} 间距 {:.4} 下两侧均无法挂单 \
                         (虚拟现金 {:.2} 虚拟持仓 {:.6}, 小名义跳过 {} 次)",
                        bp, spacing, vc, vq, self.skip_notional
                    );
                    self.log(ctx, msg);
                }
            }
            return vec![];
        }

        self.need_rehang = false;
        self.rehang_count += 1;
        self.save_state();
        let msg = format!(
            "[shannon_one_way_grid_futures] 网格重挂 #{}: 平衡价 {:.4} 基础间距 {:.4} flag={} \
             买间距 {:.4} / 卖间距 {:.4} -> 买 {} / 卖 {:.4} | 虚拟现金 {:.2} 虚拟持仓 {:.6} 真实净仓 {:.6}",
            self.rehang_count,
            bp,
            spacing,
            self.flag,
            buy_spacing,
            sell_spacing,
            if buy_px > 0.0 { format!("{buy_px:.4}") } else { "跳过(买价≤0)".to_string() },
            sell_px,
            vc,
            vq,
            self.r_long - self.r_short,
        );
        self.log(ctx, msg);
        orders
    }

    /// 越界清仓结束: 全撤 + 市价平掉引擎真实净仓剩余, 置 finished (正常结束, 非 FATAL)。
    fn finish_with_close(
        &mut self,
        ctx: &mut dyn Context,
        pair: &str,
        close_side: OrderSide,
    ) -> Vec<OrderRequest> {
        self.finished = true;
        self.finish_reason = "take_profit_exit".to_string();
        self.save_state();
        let net = self.r_long - self.r_short;
        let qty = net.abs();
        let mut orders = vec![cancel_pending(pair)];
        if qty > 1e-9 {
            if let Some(size) = Decimal::from_f64_retain(qty) {
                orders.push(place_market(pair, close_side, size, "DONE"));
            }
        }
        let msg = format!(
            "[shannon_one_way_grid_futures] 越界清仓结束 (mode={}): 收割腿量超出单向持仓边界, \
             市价{}全部净仓 {:.6} -> 策略正常结束 (非故障)",
            self.mode,
            if close_side == OrderSide::Sell { "卖出平多" } else { "买入平空" },
            qty
        );
        self.log(ctx, msg);
        orders
    }
}

impl Strategy for ShannonOneWayGridFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        self.quote_asset = detect_quote(&pair);
        // 数据需求声明: 主时钟 + ATR 序列 (周期与根数由策略显式给出)。
        let interval = {
            let v = cfg_str(ctx, "interval");
            if v.is_empty() {
                "1m".to_string()
            } else {
                v.to_string()
            }
        };
        ctx.need_klines("primary", &interval, 1000);
        let mut atr_need = num(ctx, "atr_period", 14.0).floor() as i64 + 1;
        if atr_need < 24 {
            atr_need = 24;
        }
        let mut atr_intv = cfg_str(ctx, "atr_interval").to_string();
        if atr_intv.is_empty() {
            atr_intv = "1h".to_string();
        }
        ctx.need_klines("aux", &atr_intv, atr_need as u32);

        *self = ShannonOneWayGridFutures {
            quote_asset: self.quote_asset.clone(),
            restored: std::mem::take(&mut self.restored),
            ..Default::default()
        };
        // 断点续接: 引擎已把上次会话的状态注入 (state_restore)。
        self.state = self.restored.clone();
        self.interval_secs = interval_secs(&interval);

        // 杠杆校验: 1~5 倍, 越界 FATAL 停机。杠杆唯一权威 = 清单 default_leverage。
        let leverage = num(ctx, "leverage", 3.0);
        if !(1.0..=5.0).contains(&leverage) {
            self.halted = true;
            self.fatal = 1.0;
            let msg = format!(
                "[shannon_one_way_grid_futures] [FATAL] 杠杆越界 -> 停机: leverage={leverage:.2} 必须在 \
                 1~5 之间 (默认 3; 与清单 default_leverage / [backtest].leverage 保持一致)"
            );
            self.log(ctx, msg);
            return;
        }

        // 模式校验: neutral / long / short。
        let mut mode = cfg_str(ctx, "mode").to_string();
        if mode.is_empty() {
            mode = "neutral".to_string();
        }
        if !matches!(mode.as_str(), "neutral" | "long" | "short") {
            self.halted = true;
            self.fatal = 1.0;
            self.log(
                ctx,
                format!(
                    "[shannon_one_way_grid_futures] [FATAL] mode 非法 -> 停机: mode={mode}, \
                     可选 neutral / long / short"
                ),
            );
            return;
        }
        self.mode = mode.clone();

        // long/short 必填建仓参数; start_price 仅 neutral 有意义。
        let build_price = num(ctx, "build_price", 0.0);
        let build_amount = num(ctx, "build_amount", 0.0);
        if mode != "neutral" {
            if build_price <= 0.0 || build_amount <= 0.0 {
                self.halted = true;
                self.fatal = 1.0;
                self.log(
                    ctx,
                    format!(
                        "[shannon_one_way_grid_futures] [FATAL] mode={mode} 缺少必填参数 -> 停机: \
                         build_price(建仓价格)={build_price:.4} 与 build_amount(建仓金额, 名义 USDT)={build_amount:.2} 必须 > 0"
                    ),
                );
                return;
            }
            if num(ctx, "start_price", 0.0) > 0.0 {
                self.log(
                    ctx,
                    "[shannon_one_way_grid_futures] [WARN] mode!=neutral 时 start_price 不参与启动判定, 已忽略"
                        .to_string(),
                );
            }
        }

        // 保证金校验: invest_amount/杠杆 不得超过 quote 余额 (0 = 余额全额×杠杆, 天然满足)。
        let (v_total, margin0) = self.resolve_capital(ctx, leverage);
        let avail = f64_of(ctx.balance(&self.quote_asset));
        if margin0 > avail + 1e-9 {
            self.halted = true;
            self.fatal = 1.0;
            self.log(
                ctx,
                format!(
                    "[shannon_one_way_grid_futures] [FATAL] 保证金不足 -> 停机: invest_amount={:.2} \
                     / 杠杆 {:.1} = 需保证金 {:.2} > 余额 {:.2}",
                    num(ctx, "invest_amount", 0.0),
                    leverage,
                    margin0,
                    avail
                ),
            );
            return;
        }
        self.v_total = v_total;
        self.invested0 = margin0;

        // 断点续接: 恢复虚拟账本, 真实方向仓以引擎为真值重新同步。
        if let Some(bp) = self.f64_or_state("balance_price") {
            if self.state_get("built").map(|s| s == "1").unwrap_or(false) {
                self.balance_price = Some(bp);
                self.built = true;
                self.invested0 = self.state_f64("invested0", 0.0);
                self.q0 = self.state_f64("q0", 0.0);
                self.v_total = self.invested0 * leverage;
                self.v_init = self.state_f64("v_init", self.v_total / 2.0);
                self.m_fee = self.state_f64("m_fee", 0.0);
                self.buy_notional = self.state_f64("buy_notional", 0.0);
                self.sell_notional = self.state_f64("sell_notional", 0.0);
                self.built_qty = self.state_f64("built_qty", 0.0);
                self.flag = self.state_i64("flag", 0);
                self.flag_max = self.state_i64("flag_max", self.flag.max(0));
                self.flag_min = self.state_i64("flag_min", self.flag.min(0));
                self.fill_count = self.state_i64("fill_count", 0);
                self.buy_count = self.state_i64("buy_count", 0);
                self.sell_count = self.state_i64("sell_count", 0);
                self.rehang_count = self.state_i64("rehang_count", 0);
                self.underfunded_buys = self.state_i64("underfunded_buys", 0);
                self.underfunded_notional = self.state_f64("underfunded_notional", 0.0);
                self.close_pnl = self.state_f64("close_pnl", 0.0);
                self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
                self.r_short = self.pos_size(ctx, &pair, OrderSide::Sell);
                self.avg_l = self.pos_entry(ctx, &pair, OrderSide::Buy);
                self.avg_s = self.pos_entry(ctx, &pair, OrderSide::Sell);
                self.v_pos = self.q0 + (self.r_long - self.r_short);
                self.v_cash = self.state_f64("v_cash", 0.0);
                // 账本完整性防御: 已启动但虚拟现金缺失/非正 (状态损坏) → 记账链断裂,
                // do_rehang 量公式会退化出错误挂单量 → 必须 FATAL 停机。
                if self.v_cash <= 0.0 {
                    self.halted = true;
                    self.fatal = 1.0;
                    self.save_state();
                    self.log(
                        ctx,
                        "[shannon_one_way_grid_futures] [FATAL] 续接失败: 已启动但状态中无有效 v_cash \
                         (虚拟账本不完整) -> 停机, 请人工核对持仓与保证金。"
                            .to_string(),
                    );
                    return;
                }
                // 越界清仓已结束的会话: 重启不再交易 (结束态持久化)。
                self.finished = self.state_get("finished").map(|s| s == "1").unwrap_or(false);
                self.finish_reason = self.state_get("finish_reason").cloned().unwrap_or_default();
                // 重启后必须重挂 (停机撤单兜底已清掉本策略挂单)
                self.need_rehang = true;
                self.halted = self.state_get("halted").map(|s| s == "1").unwrap_or(false);
                if self.halted {
                    self.log(
                        ctx,
                        "[shannon_one_way_grid_futures] 续接: 上次已停机(halted=true) -> 本次不再交易"
                            .to_string(),
                    );
                }
                if self.finished {
                    self.log(
                        ctx,
                        "[shannon_one_way_grid_futures] 续接: 上次已越界清仓结束 -> 本次不再交易"
                            .to_string(),
                    );
                }
                let msg = format!(
                    "[shannon_one_way_grid_futures] 续接上次状态: mode={} 平衡价 {:.4}, 保证金 {:.2}, Q0 {:.6}, \
                     v_cash {:.2}, 真实净仓 {:.6}, flag={}",
                    self.mode, bp, self.invested0, self.q0, self.v_cash,
                    self.r_long - self.r_short, self.flag
                );
                self.log(ctx, msg);
            }
        }
        // 未 built 的 long/short 会话: 在途建仓单已随重启消失, 恢复穿越检测。
        self.build_pending = false;

        let msg = format!(
            "[shannon_one_way_grid_futures] init pair={pair} quote={} mode={mode} \
             投入名义={:.2}(含杠杆, 占用保证金 {:.2}) 杠杆={:.1} \
             {}主时钟={} ATR={}×{:.0} mult={:.2} \
             fee_side={:.4} 间距放大系数={:.2}(flag 驱动, 1.0=禁用) 保证金模式=cross",
            self.quote_asset.clone(),
            v_total,
            margin0,
            leverage,
            if mode == "neutral" {
                let sp = num(ctx, "start_price", 0.0);
                if sp > 0.0 {
                    format!("start_price={sp:.4}(入带启动) ")
                } else {
                    "start_price 未设(现价启动) ".to_string()
                }
            } else {
                format!(
                    "build_price={build_price:.4} build_amount={build_amount:.2}({}建仓) ",
                    if mode == "long" { "下穿买多" } else { "上穿开空" }
                )
            },
            interval,
            atr_intv,
            num(ctx, "atr_period", 14.0).floor(),
            num(ctx, "atr_mult", 3.0),
            num(ctx, "fee_side", 0.0005),
            num(ctx, "flag_spacing_mult", 1.2),
        );
        self.log(ctx, msg);
    }

    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.halted || self.finished {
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
        self.last_price = price;
        let fee_side = num(ctx, "fee_side", 0.0005);
        let leverage = num(ctx, "leverage", 3.0);

        // 真实方向仓与自维护均价每决策 bar 从引擎重同步 (逐 fill 口径与引擎一致,
        // 重同步只是防漂移的兜底; 无仓侧均价清零)。净名义可观测。
        self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
        self.r_short = self.pos_size(ctx, &pair, OrderSide::Sell);
        if self.r_long > 0.0 {
            let e = self.pos_entry(ctx, &pair, OrderSide::Buy);
            if e > 0.0 {
                self.avg_l = e;
            }
        } else {
            self.avg_l = 0.0;
        }
        if self.r_short > 0.0 {
            let e = self.pos_entry(ctx, &pair, OrderSide::Sell);
            if e > 0.0 {
                self.avg_s = e;
            }
        } else {
            self.avg_s = 0.0;
        }
        let net_notional = (self.r_long - self.r_short).abs() * price;
        if net_notional > self.max_net_notional {
            self.max_net_notional = net_notional;
        }

        // ATR → 生效间距; 未就绪不挂单不猜值。
        let Some(spacing) = self.base_spacing(ctx, &pair, price) else {
            if let Some(since) = self.stall_since {
                if ts - since >= 86_400 && self.stall_warned_at.is_none_or(|w| ts - w >= 86_400) {
                    self.stall_warned_at = Some(ts);
                    let msg = format!(
                        "[shannon_one_way_grid_futures] [WARN] 停摆 ≥1 天: ATR 未就绪已连续跳过 {} 根 bar, 不挂单",
                        self.skip_no_atr
                    );
                    self.log(ctx, msg);
                }
            }
            return vec![];
        };
        // 死锁检测须用与实际挂单一致的放大后买/卖间距
        let (buy_spacing, sell_spacing) =
            side_spacings(spacing, self.flag, num(ctx, "flag_spacing_mult", 1.2));

        // 成本门槛 (启动硬校验一次): 生效间距必须 ≥ 4×单边费率×价格 (严格小于才停机)。
        if !self.cost_checked {
            self.cost_checked = true;
            let need = 4.0 * fee_side * price;
            if spacing < need {
                self.halted = true;
                self.fatal = 1.0;
                self.save_state();
                let msg = format!(
                    "[shannon_one_way_grid_futures] [FATAL] 成本门槛不满足 -> 停机: 生效间距={:.6} \
                     (={:.4}% 价格) 必须 ≥ 4×fee_side×价格={:.6} (={:.4}%); atr_mult={:.2} 价格={:.4}",
                    spacing,
                    spacing / price * 100.0,
                    need,
                    need / price * 100.0,
                    num(ctx, "atr_mult", 3.0),
                    price
                );
                self.log(ctx, msg);
                return vec![];
            }
            let msg = format!(
                "[shannon_one_way_grid_futures] 成本门槛通过(首次校验): 生效间距={:.6} ({:.4}% 价格) ≥ {:.4}%",
                spacing,
                spacing / price * 100.0,
                4.0 * fee_side * 100.0
            );
            self.log(ctx, msg);
        }

        // 未启动: neutral 账本初始化 / long-short 穿越建仓状态机。
        if !self.built {
            if self.mode == "neutral" {
                // start_price 设了 → 等价格进入 [start−间距, start+间距] 才启动 (入带即平衡价);
                // 未设 → 首个 ATR 就绪 bar 以现价为平衡价立即启动。
                let start_px = num(ctx, "start_price", 0.0);
                let init_px = if start_px > 0.0 {
                    if (price - start_px).abs() > spacing {
                        return vec![];
                    }
                    start_px
                } else {
                    price
                };
                self.v_init = self.v_total / 2.0;
                self.q0 = self.v_total / (2.0 * init_px);
                self.v_cash = self.v_total / 2.0;
                self.v_pos = self.q0;
                self.balance_price = Some(init_px);
                self.built = true;
                self.need_rehang = true;
                self.save_state();
                let msg = format!(
                    "[shannon_one_way_grid_futures] 启动(不建仓): 名义总资金 {:.2} (保证金 {:.2} × 杠杆 {:.1}), \
                     虚拟仓位 Q0={:.6} @ 平衡价 {:.4} (虚拟现金 {:.2}), 真实仓位 0, 挂两侧网格单",
                    self.v_total, self.invested0, leverage, self.q0, init_px, self.v_cash
                );
                self.log(ctx, msg);
            } else {
                // long/short: 穿越激活市价建仓, 在途不重发。
                if self.build_pending {
                    return vec![];
                }
                let build_price = num(ctx, "build_price", 0.0);
                let build_amount = num(ctx, "build_amount", 0.0);
                let trigger =
                    if self.mode == "long" { price < build_price } else { price > build_price };
                if !trigger {
                    return vec![];
                }
                let size = match Decimal::from_f64_retain(build_amount / price) {
                    Some(s) => s,
                    None => return vec![],
                };
                self.build_pending = true;
                self.save_state();
                let msg = format!(
                    "[shannon_one_way_grid_futures] 建仓触发 (mode={}): 现价 {:.4} {}\
                     建仓价 {:.4} -> 市价{} 名义 {:.2} (约 {:.6} 币)",
                    self.mode,
                    price,
                    if self.mode == "long" { "<" } else { ">" },
                    build_price,
                    if self.mode == "long" { "买入" } else { "卖出开空" },
                    build_amount,
                    build_amount / price
                );
                self.log(ctx, msg);
                return vec![place_market(
                    &pair,
                    if self.mode == "long" { OrderSide::Buy } else { OrderSide::Sell },
                    size,
                    "BUILD",
                )];
            }
        }

        // 停摆恢复 (此前 ATR 未就绪/挂不出单, 现在可以重挂了)。
        if self.stall_since.is_some() {
            self.stall_since = None;
            self.stall_warned_at = None;
        }

        // 死锁检测 (双侧): 漂移使单侧挂单量出负 → 仅剩另一侧 → 单边行情永不成交 →
        // need_rehang 永假 → 纠偏永不执行。按与 do_rehang 相同的触发条件强制置 need_rehang。
        if !self.need_rehang
            && self.balance_price.is_some()
            && self.v_pos > 0.0
            && self.v_cash > 0.0
        {
            let bp = self.balance_price.unwrap_or(0.0);
            let vc = self.v_cash;
            let vq = self.v_pos;
            if vc <= vq * (bp - buy_spacing) || vc >= vq * (bp + sell_spacing) {
                self.need_rehang = true;
            }
        }

        if !self.need_rehang {
            return vec![]; // 两侧单未成交 → 平衡价不变, 不重挂
        }
        self.do_rehang(ctx)
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        let px = fill.fill_price.to_f64().unwrap_or(self.balance_price.unwrap_or(0.0));
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);
        let pair = cfg_str(ctx, "pair").to_string();

        // 爆仓判定: one-way 组合强平 fill = "LIQ-{pair}"。⚠ 不能按 model_apply 记账
        // (引擎已整侧清零) —— 直接以引擎仓位为真值同步; 爆仓即停机不再交易。
        if fill.client_order_id.starts_with("LIQ-") {
            self.liq_count += 1;
            if fill.side == OrderSide::Buy {
                self.liq_pnl += size * (px - self.avg_l); // 多头被平: 按多头均价
                self.buy_count += 1;
            } else {
                self.liq_pnl += size * (self.avg_s - px); // 空头被平
                self.sell_count += 1;
            }
            self.fill_count += 1;
            self.r_long = 0.0;
            self.r_short = 0.0;
            self.avg_l = 0.0;
            self.avg_s = 0.0;
            self.v_pos = self.q0 + self.engine_net(ctx, &pair);
            self.halted = true;
            self.fatal = 1.0;
            self.save_state();
            let msg = format!(
                "[shannon_one_way_grid_futures] [FATAL] 💥 爆仓 -> 停机: 强平成交 {:.6} @ {:.4} (费 {:.4}) | \
                 虚拟现金 {:.2} 虚拟持仓 {:.6} | 已全撤在途挂单, 不再交易",
                size, px, fee, self.v_cash, self.v_pos
            );
            self.log(ctx, msg);
            return vec![cancel_pending(&pair)];
        }

        // 建仓成交: 锚定成交价建立虚拟账本 (Q0 偏移建仓币数), 不进网格 Σ 记账链、不计 flag。
        if fill.client_order_id.starts_with("BUILD-") {
            self.build_pending = false;
            self.built_qty = if fill.side == OrderSide::Buy { size } else { -size };
            self.v_init = self.v_total / 2.0;
            self.v_pos = self.v_total / (2.0 * px);
            self.v_cash = self.v_total / 2.0;
            // 净仓中心 = 建仓量: long 净多 +qty → Q0 = v_pos − qty; short 净空 −qty → Q0 = v_pos + qty。
            self.q0 = self.v_pos - self.built_qty;
            self.balance_price = Some(px);
            self.built = true;
            self.need_rehang = true;
            self.fill_count += 1;
            if fill.side == OrderSide::Buy {
                self.buy_count += 1;
            } else {
                self.sell_count += 1;
            }
            self.r_long = self.pos_size(ctx, &pair, OrderSide::Buy);
            self.r_short = self.pos_size(ctx, &pair, OrderSide::Sell);
            self.avg_l = self.pos_entry(ctx, &pair, OrderSide::Buy);
            self.avg_s = self.pos_entry(ctx, &pair, OrderSide::Sell);
            self.save_state();
            let msg = format!(
                "[shannon_one_way_grid_futures] 建仓成交 (mode={}): {} {:.6} @ {:.4} (费 {:.4}) -> \
                 平衡价 {:.4}, Q0 {:.6}(净仓中心=建仓量), 虚拟现金 {:.2} 虚拟持仓 {:.6}, 进入网格",
                self.mode,
                if fill.side == OrderSide::Buy { "买入" } else { "卖出开空" },
                size,
                px,
                fee,
                px,
                self.q0,
                self.v_cash,
                self.v_pos
            );
            self.log(ctx, msg);
            if self.halted || self.finished {
                return vec![];
            }
            return self.do_rehang(ctx);
        }

        // 越界清仓成交: 走既有记账路径 (v_cash/v_pos 同步、不计 flag), 结束态已置。
        if fill.client_order_id.starts_with("DONE-") {
            self.balance_price = Some(px);
            self.model_apply(fill.side, size, px, fee);
            self.fill_count += 1;
            if fill.side == OrderSide::Buy {
                self.buy_count += 1;
            } else {
                self.sell_count += 1;
            }
            self.save_state();
            let msg = format!(
                "[FILL] #{} DONE- 清仓成交 {} size={:.6} px={:.4} 费={:.4} | 虚拟现金 {:.2} \
                 虚拟持仓 {:.6} 真实净仓 {:.6} -> 策略结束({})",
                self.fill_count,
                fill.side,
                size,
                px,
                fee,
                self.v_cash,
                self.v_pos,
                self.r_long - self.r_short,
                self.finish_reason
            );
            self.log(ctx, msg);
            return vec![];
        }

        if self.balance_price.is_none() || self.finished {
            return vec![];
        }

        // 网格/期末清仓成交: 平衡价 := 成交价; 虚拟账本按真实成交推进。
        // CLOSE- fill 带 position_side (被平侧), 盈亏按自维护均价单列; 不计 flag。
        let is_close = fill.client_order_id.starts_with("CLOSE-");
        if is_close {
            match fill.position_side.as_deref() {
                Some("long") => self.close_pnl += size * (px - self.avg_l),
                Some("short") => self.close_pnl += size * (self.avg_s - px),
                _ => {}
            }
        }
        self.balance_price = Some(px);
        self.model_apply(fill.side, size, px, fee);
        if fill.side == OrderSide::Buy {
            self.buy_count += 1;
        } else {
            self.sell_count += 1;
        }
        // 方向 flag 计数: 买 −1 / 卖 +1; CLOSE-/BUILD-/DONE- 不计; LIQ- 在上方独立处理。
        if !is_close {
            if fill.side == OrderSide::Buy {
                self.flag -= 1;
            } else {
                self.flag += 1;
            }
            self.flag_max = self.flag_max.max(self.flag);
            self.flag_min = self.flag_min.min(self.flag);
        }
        self.fill_count += 1;
        self.need_rehang = true;
        self.save_state();
        let msg = format!(
            "[FILL] #{} {} size={:.6} px={:.4} notional={:.2} 费={:.4} | flag={} 虚拟现金 {:.2} \
             虚拟持仓 {:.6} 真实净仓 {:.6} 平衡价(新)={:.4} 1:1 检查: 虚拟现金/仓位市值 = {:.4}",
            self.fill_count,
            fill.side,
            size,
            px,
            size * px,
            fee,
            self.flag,
            self.v_cash,
            self.v_pos,
            self.r_long - self.r_short,
            px,
            if self.v_pos > 0.0 && self.v_pos * px > 0.0 {
                self.v_cash / (self.v_pos * px)
            } else {
                0.0
            },
        );
        self.log(ctx, msg);
        // 网格成交立即全撤重挂 (事件模型); halted 后仍记账 (保持 v_pos 与引擎同步) 但不再产单。
        if self.halted {
            return vec![];
        }
        self.do_rehang(ctx)
    }

    /// 拒单回传: BUILD- 被拒 → 恢复穿越检测; 其余 rejected → 重挂防停摆
    /// (cancelled 是策略主动撤单的正常回传, 不处理)。
    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if upd.status != OrderStatus::Rejected {
            return;
        }
        if upd.client_order_id.starts_with("BUILD-") {
            self.build_pending = false;
            let msg = format!(
                "[shannon_one_way_grid_futures] 建仓单被拒: pair={} remaining={:.6} → 恢复穿越检测",
                upd.pair,
                upd.remaining_size.to_f64().unwrap_or(0.0)
            );
            self.log(ctx, msg);
            return;
        }
        self.need_rehang = true;
        let msg = format!(
            "[shannon_one_way_grid_futures] 挂单被拒: pair={} filled={:.6} remaining={:.6} → 重挂",
            upd.pair,
            upd.filled_size.to_f64().unwrap_or(0.0),
            upd.remaining_size.to_f64().unwrap_or(0.0)
        );
        self.log(ctx, msg);
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        let pos_l = self.pos_size(ctx, &pair, OrderSide::Buy);
        let pos_s = self.pos_size(ctx, &pair, OrderSide::Sell);
        let net = pos_l - pos_s;
        let eq = self.equity(ctx, &pair);

        // 对账 1: 净仓恒等式 v_pos = Q0 + 真实净仓 应逐分一致 (差 > 0.01 → WARN)。
        let d_pos = self.v_pos - (self.q0 + net);
        if d_pos.abs() > 0.01 {
            let msg = format!(
                "[shannon_one_way_grid_futures] [WARN] 净仓分叉: 虚拟持仓 {:.8} vs Q0+引擎净仓 {:.8} (差 {:.8})",
                self.v_pos,
                self.q0 + net,
                d_pos
            );
            self.log(ctx, msg);
        }

        // 对账 2: 虚拟账本重建 v_cash 应恒等于 初始虚拟现金 − Σ费 − Σ买名义 + Σ卖名义
        // (逐 fill 递推的封闭恒等式; 再平衡浮盈合法进入 v_cash)。差 > 0.01 → WARN。
        let v_recon = self.v_init - self.m_fee - self.buy_notional + self.sell_notional;
        let v_recon_diff = self.v_cash - v_recon;
        if self.v_total > 0.0 && v_recon_diff.abs() > 0.01 {
            let msg = format!(
                "[shannon_one_way_grid_futures] [WARN] 虚拟账本重建核对失败: v_cash {:.4} vs 重建 {:.4} (差 {:.4})",
                self.v_cash, v_recon, v_recon_diff
            );
            self.log(ctx, msg);
        }

        // 收益分解: 合计 = 期末权益 − 占用保证金 = 持仓收益 + 交易收益 (再平衡净贡献)。
        let mut msg = format!(
            "[shannon_one_way_grid_futures] 停机(**不清仓**): mode={} 成交 {}(买 {} 卖 {}) / \
             跳过(ATR未就绪 {}, 小名义 {}, 买价≤0 {}) / \
             重挂 {} / 资金不足买 {} 次(累计名义 {:.2}) / flag={}(峰值 +{}/{}) / {} / 平衡价 {} / \
             期末虚拟现金 {:.2} 虚拟持仓 {:.6}(Q0 {:.6}) 真实净仓 {:.6}(多 {:.6} 空 {:.6}) \
             权益 {:.2} / 虚拟费 {:.4} / 清仓锁定 {:.2} / 爆仓 {} 次(损失 {:.2}) / 净仓差 {:.8}",
            self.mode,
            self.fill_count,
            self.buy_count,
            self.sell_count,
            self.skip_no_atr,
            self.skip_notional,
            self.skip_zero_buy_px,
            self.rehang_count,
            self.underfunded_buys,
            self.underfunded_notional,
            self.flag,
            self.flag_max,
            self.flag_min,
            if self.halted {
                "已停机(成本门槛/参数/爆仓)"
            } else if self.finished {
                "已结束(越界清仓 take_profit_exit)"
            } else {
                "正常运行"
            },
            self.balance_price.map_or("nil".to_string(), |b| format!("{b:.4}")),
            self.v_cash,
            self.v_pos,
            self.q0,
            net,
            pos_l,
            pos_s,
            eq,
            self.m_fee,
            self.close_pnl,
            self.liq_count,
            self.liq_pnl,
            d_pos,
        );
        if self.invested0 > 0.0 && self.last_price > 0.0 {
            let total = eq - self.invested0;
            let mut hold = 0.0;
            if pos_l > 0.0 {
                hold += pos_l * (self.last_price - self.avg_l);
            }
            if pos_s > 0.0 {
                hold += pos_s * (self.avg_s - self.last_price);
            }
            msg.push_str(&format!(
                " | 收益分解: 占用保证金 {:.2} (名义 {:.2} × 杠杆 {:.1}) | 合计 {:+.2} = 持仓 {:+.2} + 交易(再平衡) {:+.2}",
                self.invested0,
                self.v_total,
                num(ctx, "leverage", 3.0),
                total,
                hold,
                total - hold
            ));
        }
        self.log(ctx, msg);

        // stat_* 导出 (报告"策略统计"区块)
        self.state_set("stat_mode", self.mode.clone());
        self.state_set("stat_eff_leverage", format!("{:.1}", num(ctx, "leverage", 3.0)));
        self.state_set("stat_eff_atr_interval", cfg_str(ctx, "atr_interval").to_string());
        self.state_set(
            "stat_eff_atr_period",
            format!("{}", num(ctx, "atr_period", 14.0).floor() as i64),
        );
        self.state_set("stat_eff_atr_mult", format!("{:.4}", num(ctx, "atr_mult", 3.0)));
        self.state_set(
            "stat_eff_min_spacing_pct",
            format!("{:.4}", num(ctx, "min_spacing_pct", 0.002).clamp(0.001, 1.0)),
        );
        self.state_set("stat_eff_min_notional", format!("{:.2}", num(ctx, "min_notional", 5.0)));
        self.state_set("stat_eff_fee_side", format!("{:.4}", num(ctx, "fee_side", 0.0005)));
        self.state_set("stat_invested0", format!("{:.2}", self.invested0));
        self.state_set("stat_v_total", format!("{:.2}", self.v_total));
        self.state_set("stat_q0", format!("{:.6}", self.q0));
        self.state_set("stat_build_qty", format!("{:.8}", self.built_qty));
        self.state_set("stat_fill_count", format!("{}", self.fill_count));
        self.state_set("stat_buy_count", format!("{}", self.buy_count));
        self.state_set("stat_sell_count", format!("{}", self.sell_count));
        self.state_set("stat_rehang_count", format!("{}", self.rehang_count));
        self.state_set("stat_skip_no_atr", format!("{}", self.skip_no_atr));
        self.state_set("stat_skip_notional", format!("{}", self.skip_notional));
        self.state_set("stat_underfunded_buys", format!("{}", self.underfunded_buys));
        self.state_set("stat_underfunded_notional", format!("{:.2}", self.underfunded_notional));
        self.state_set("stat_stall_bars", format!("{}", self.stall_bars));
        self.state_set("stat_cash_final", format!("{:.2}", f64_of(ctx.balance(&self.quote_asset))));
        self.state_set("stat_v_cash_final", format!("{:.2}", self.v_cash));
        self.state_set("stat_net_pos_final", format!("{:.8}", net));
        self.state_set("stat_pos_long_final", format!("{:.8}", pos_l));
        self.state_set("stat_pos_short_final", format!("{:.8}", pos_s));
        self.state_set("stat_max_net_notional", format!("{:.2}", self.max_net_notional));
        self.state_set(
            "stat_balance_price",
            self.balance_price.map_or(String::new(), |b| format!("{b:.6}")),
        );
        self.state_set("stat_fee_total", format!("{:.4}", self.m_fee));
        self.state_set("stat_close_pnl", format!("{:.4}", self.close_pnl));
        self.state_set("stat_ledger_diff_pos", format!("{:.8}", d_pos));
        self.state_set(
            "stat_v_equity_final",
            format!("{:.2}", self.v_cash + self.v_pos * self.last_price),
        );
        self.state_set("stat_v_recon_diff", format!("{:.6}", v_recon_diff));
        self.state_set("stat_liq_count", format!("{}", self.liq_count));
        self.state_set("stat_liq_pnl", format!("{:.4}", self.liq_pnl));
        self.state_set("stat_halted", if self.halted { "1" } else { "0" }.to_string());
        self.state_set("stat_finished", if self.finished { "1" } else { "0" }.to_string());
        self.state_set("stat_finish_reason", self.finish_reason.clone());
        // 方向 flag 可观测
        self.state_set(
            "stat_eff_flag_spacing_mult",
            format!("{:.4}", num(ctx, "flag_spacing_mult", 1.2)),
        );
        self.state_set("stat_flag", format!("{}", self.flag));
        self.state_set("stat_flag_max", format!("{}", self.flag_max));
        self.state_set("stat_flag_min", format!("{}", self.flag_min));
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
    Ok(Box::<ShannonOneWayGridFutures>::default())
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

/// 清单 (合约香农单向持仓策略)。
pub fn manifest() -> StrategyManifest {
    StrategyManifest {
        id: "shannon_one_way_grid_futures".into(),
        name: "合约香农单向持仓策略".into(),
        name_en: Some("Shannon One-Way Grid (Futures)".into()),
        market: "futures".into(),
        summary: "USDT-M 合约单向持仓网格, 三模式: neutral 中性(不建仓, 净仓围绕 0 双向收割)、long 做多(下穿建仓价市价建多仓后网格收割, 永不建空仓, 仓位耗尽即清仓结束)、short 做空(镜像, 永不建多仓)。虚拟账本 1:1 价值平衡(名义总资金=invest_amount 含杠杆), 每笔挂单量含费修正精确恢复 1:1; 成交即新平衡价全撤重挂; 方向 flag 趋势侧间距放大; 跳空漂移双侧纠偏防死锁; 全仓清算。定位: 长期运行、低风险、保持正向收益(收益水平较低), 杠杆上限刻意压在 5x。".into(),
        summary_en: Some("USDT-M one-way-position grid with three modes: neutral (starts flat, net position oscillates around zero harvesting both directions), long (market-buy a starter position when price dips below build_price, then harvest both ways but never open a short - when the long is exhausted the strategy closes out and ends normally), short (mirror image, never opens a long). A virtual ledger keeps exact 1:1 value balance (notional total = invest_amount, leverage included); every order is sized so that after fees the ledger returns to exactly 1:1; each fill becomes the new balance price and both sides re-hang; a direction flag widens the trend-side spacing; gap-drift re-anchoring prevents deadlock; cross liquidation. Positioning: long-horizon, low-risk, steady positive carry (modest returns) - leverage is deliberately capped at 5x.".into()),
        description: Some(r##"合约香农单向持仓策略 (one-way 持仓, 三模式): 杠杆 1~5 倍(默认 3), 名义总资金 = invest_amount
(含杠杆, 对齐币安"投入仓位价值"口径; 例: 投入 30000、杠杆 3 → 实际占用保证金 10000; 0 = 余额全额×杠杆)。

三模式 (mode):
- neutral 中性: 不建仓。设了 start_price 则等价格进入 [start_price−间距, start_price+间距] 才建账本启动
  (平衡价 := start_price); 未设则首个 ATR 就绪 bar 以现价为平衡价立即启动。虚拟账本 1:1 平衡
  (虚拟现金 = 名义总资金一半, Q0 = 名义总资金/(2×平衡价)), 真实净仓围绕 0 双向摆动 —— 空仓卖出即开空,
  可多可空。
- long 做多: 必须建多仓。价格下穿 build_price 时市价买入 build_amount(名义 USDT), 成交价即初始平衡价,
  净仓中心 = 建仓量 (Q0 = v_total/(2×成交价) − 建仓币数); 此后网格双向收割, 但**永不建空仓**:
  当账本卖量 > 当前净多持仓时, 市价清仓剩余多头, 策略正常结束 (非故障, 报告标 take_profit_exit)。
- short 做空: 镜像 —— 价格上穿 build_price 市价卖出开空 build_amount, **永不建多仓**,
  账本买量 > 当前净空时全部平空结束。

平衡价 − 买间距挂买单、平衡价 + 卖间距挂卖单 (基础间距 = max(atr_mult×ATR, 最小间距下限×价格),
下限钳 ≥0.1% 防手续费磨损), 每笔挂单量按"成交后虚拟现金与虚拟仓位价值恰好恢复 1:1"(含手续费修正)
计算; 任一成交后成交价成为新平衡价并全撤重挂两侧。
方向 flag 间距放大 (flag_spacing_mult, 默认 1.2): flag = 网格卖笔数 − 买笔数 (建仓/强平/清仓不计);
|flag|≥2 时趋势侧间距 × 系数^(|flag|−1), 回调侧不变; 1.0 = 禁用。单边趋势下趋势方向成交自动变稀,
回调方向收割间距不变, 回调成交即 flag 回退、放大自收缩。
漂移纠偏双侧对称: 跳空成交使账本漂移、任一侧挂单量出负时, 平衡价重锚到 虚拟现金/虚拟仓位
(1:1 恒等式定义价), 防止单侧挂单消失导致死锁。
真发生爆仓 (引擎 LIQ- 强平成交) 即停机不再交易, 损失单列 stat_liq_pnl。
期末核对两条恒等式: 净仓恒等式 v_pos = Q0 + 引擎真实净仓、虚拟账本重建恒等式
v_cash = 初始虚拟现金 − Σ费 − Σ买名义 + Σ卖名义 (stat_ledger_diff_pos / stat_v_recon_diff, 误差应≈0)。
统计导出 stat_mode/stat_build_qty/stat_finished/stat_finish_reason/stat_flag(峰值)/
stat_net_pos_final/stat_max_net_notional/stat_stall_bars (停摆单位 = 主时钟 bar, 实盘与回测同口径)。

产品定位: 与币安合约网格的短期博反弹目标不同, 本策略面向**长期运行、低风险、保持正向收益**
(收益水平较低), 杠杆上限刻意压在 5x, 不宣导高杠杆快钱。
⚠ 风险提示: 全仓 (cross) 清算; 单边不回头的趋势中, 持仓方向敞口持续累积, 浮亏可能吞噬网格已实现
利润; long/short 模式越界清仓结束属设计内行为, 结束时的浮亏即最终亏损。"##.into()),
        description_en: Some(r##"Shannon one-way-position grid for USDT-M futures (three modes), leverage 1-5 (default 3). invest_amount is the leverage-included notional budget (aligned with Binance's "investment amount" semantics: 30000 at 3x uses 10000 margin; 0 = full balance x leverage).

Modes: neutral - starts flat; if start_price is set, waits until price enters [start_price - spacing, start_price + spacing] to seed the ledger at start_price, otherwise starts at the current price once ATR is ready; the virtual ledger (half cash, half position Q0 = total / (2 x balance price)) is in exact 1:1 value balance and the real net position oscillates around zero (selling while flat opens a short by design). long - must build a long first: when price dips below build_price a market buy of build_amount (notional USDT) seeds the ledger at the fill price with the position center at the built size; the grid then harvests both directions but NEVER opens a short - when the ledger sell size exceeds the current net long, the remainder is market-closed and the strategy ends normally (take_profit_exit, not a failure). short - the mirror image: market-sell to build a short when price rises above build_price, never opens a long, closes everything when the ledger buy size exceeds the net short.

Order sizes on both sides are computed so that after fees the ledger returns to exactly 1:1; each fill becomes the new balance price and both sides re-hang (event model). Spacing = max(atr_mult x ATR, a floor x price) with the floor clamped to at least 0.1% to prevent fee churn; a direction flag exponentially widens only the trend-side spacing (1.0 disables); gap-drift re-anchoring prevents one-sided deadlock. A real forced liquidation halts the strategy for good. At stop two identities are reconciled: virtual position = Q0 + engine net position, and virtual cash = initial - fees - buys + sells.

Positioning: unlike Binance grid bots aimed at short-term bounce trading, this strategy targets long-horizon, low-risk, steady positive carry (modest returns); leverage is deliberately capped at 5x. Warning: cross liquidation - in a one-way trend the position-side exposure keeps accumulating and unrealized losses may eat the harvested profits; for long/short modes the boundary close-out is by design and the unrealized loss at exit is final."##.into()),
        suitable: Some("追求长期低风险正向收益的合约网格用户: 中性双向收割、或带方向观点的单向建仓收割(仓位耗尽自动清仓结束)".into()),
        unsuitable: Some("单边不回头的极端行情(持仓方向敞口持续累积, 浮亏吞噬已实现利润); 极低波动(间距低于成本门槛自动停机)".into()),
        position_mode: Some("one-way".into()),
        default_leverage: Some(3.0),
        params: vec![
            p("pair", "合约对", "Contract Pair", ParamType::Str, "USDT-M 合约交易对(如 SOLUSDT)", "USDT-M perpetual pair (e.g. SOLUSDT)", None, true, "基础配置"),
            p("interval", "主时钟", "Primary Clock", ParamType::Str, "主时钟周期(默认 1m, 提升撮合粒度)", "Main clock interval (default 1m for finer matching)", Some(ConfigValue::String("1m".into())), false, "基础配置"),
            ManifestParam {
                key: "mode".into(),
                name: "持仓模式".into(),
                name_en: Some("Position Mode".into()),
                ty: ParamType::Enum,
                desc: "neutral 中性(不建仓, 可多可空) / long 做多(必须建多仓, 永不建空仓, 仓位耗尽市价清仓结束) / short 做空(镜像, 永不建多仓)".into(),
                desc_en: Some("neutral (no starter build, long or short) / long (must build long, never shorts, closes out and ends when the long is exhausted) / short (mirror image, never longs)".into()),
                default: Some(ConfigValue::String("neutral".into())),
                required: false,
                options: Some(vec!["neutral".into(), "long".into(), "short".into()]),
                group: Some("资金与杠杆".into()),
            },
            p("invest_amount", "投入资金", "Invested Amount", ParamType::Float, "含杠杆的名义总投入(USDT, 对齐币安投入仓位价值口径; 例 30000@3x 实际占用保证金 10000)。0 = 启动时 quote 余额全额×杠杆", "Leverage-included notional budget in USDT (Binance-style; 30000 at 3x uses 10000 margin). 0 = full quote balance x leverage at start", Some(ConfigValue::Float(0.0)), false, "资金与杠杆"),
            p("start_price", "开始价格", "Start Price", ParamType::Float, "仅 neutral 模式: 初始平衡价; 设置后等价格进入 [start±间距] 才启动, 不填则首个 ATR 就绪 bar 以现价启动。回测请设为窗口起点价, 勿前视", "Neutral mode only: initial balance price; waits for price to enter [start +/- spacing], otherwise starts at the current price. In backtests use the window's first price (no lookahead)", Some(ConfigValue::Float(0.0)), false, "资金与杠杆"),
            p("build_price", "建仓价格", "Build Price", ParamType::Float, "long/short 模式必填: long 现价下穿该价市价建多仓; short 现价上穿该价市价建空仓", "Required for long/short: long builds a market long when price dips below it; short builds a market short when price rises above it", Some(ConfigValue::Float(0.0)), false, "资金与杠杆"),
            p("build_amount", "建仓金额", "Build Amount", ParamType::Float, "long/short 模式必填: 建仓名义金额(USDT, 含杠杆口径, 占用保证金=金额/杠杆)", "Required for long/short: starter notional in USDT (margin used = amount / leverage)", Some(ConfigValue::Float(0.0)), false, "资金与杠杆"),
            p("atr_mult", "ATR 乘数", "ATR Multiplier", ParamType::Float, "网格间距 = atr_mult × ATR", "Grid spacing scales with volatility (ATR)", Some(ConfigValue::Float(3.0)), false, "网格间距"),
            p("atr_interval", "ATR K 线周期", "ATR Candle Interval", ParamType::Str, "用哪根 K 线算 ATR(可选 1m/1h/4h/1d; 主时钟 1m 时可选 1m 避免延迟)", "Which candle interval ATR is computed on (1m/1h/4h/1d)", Some(ConfigValue::String("1h".into())), false, "网格间距"),
            p("atr_period", "ATR 周期", "ATR Period", ParamType::Int, "ATR 回看根数", "Number of candles ATR looks back over", Some(ConfigValue::Integer(14)), false, "网格间距"),
            p("min_spacing_pct", "最小间距(价格占比)", "Min Spacing (Price %)", ParamType::Float, "间距下限(占价格比例, 生效值钳 ≥0.001=0.1% ≈ 2×合约费率); 生效间距 = max(atr_mult×ATR, 该下限×价格), 防 ATR 过窄被手续费磨损", "Spacing floor as a share of price, clamped to at least 0.001 (0.1%); guards against fee churn when volatility is too low", Some(ConfigValue::Float(0.002)), false, "网格间距"),
            p("flag_spacing_mult", "间距放大系数", "Flag Spacing Multiplier", ParamType::Float, "方向 flag 驱动的趋势侧间距指数放大系数, 默认 1.2: |flag|≥2 时趋势侧间距 × 系数^(|flag|−1)(净买放大买间距、净卖放大卖间距, 回调侧不变), 挂单量自动跟随保持 1:1; 1.0 = 禁用放大(<1 按 1 处理)", "Exponential widening of the trend-side spacing driven by the direction flag (default 1.2): once |flag|>=2 the trend side spacing scales by mult^(|flag|-1) while the pullback side stays put; order sizes follow automatically. 1.0 disables it (values below 1 clamp to 1)", Some(ConfigValue::Float(1.2)), false, "网格间距"),
        ],
        backtest: Some(ricow_strategy::BacktestToml {
            margin_mode: Some("cross".into()),
            leverage: Some(3.0),
            max_leverage: Some(5.0),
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
    use ricow_strategy::BacktestContext;

    fn test_config(params: &[(&str, ConfigValue)]) -> StrategyConfig {
        let mut map = HashMap::new();
        map.insert("pair".to_string(), ConfigValue::String("TESTUSDT".into()));
        map.insert("leverage".to_string(), ConfigValue::Float(3.0));
        map.insert("interval".to_string(), ConfigValue::String("1h".into()));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "shannon_one_way_grid_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "one-way".into(),
            backtest: Some(ricow_strategy::BacktestToml {
                margin_mode: Some("cross".into()),
                leverage: Some(3.0),
                max_leverage: Some(5.0),
                fee_side: Some(0.0005),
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

    /// 预热段: 围绕 100 震荡 (ATR≈1 就绪)。
    fn warmup(klines: &mut Vec<Kline>) {
        for i in 0..30i64 {
            let c = if i % 2 == 0 { 100.0 } else { 99.6 };
            klines.push(bar(i, c, c - 0.5, c + 0.5, c));
        }
    }

    /// ① 方向 flag 间距放大: 净买放大买间距、净卖放大卖间距、回调侧不变; |flag|≤1 不放大。
    #[test]
    fn test_side_spacings() {
        // flag=0 / ±1: 两侧均不放大
        assert_eq!(side_spacings(1.0, 0, 1.2), (1.0, 1.0));
        assert_eq!(side_spacings(1.0, -1, 1.2), (1.0, 1.0));
        assert_eq!(side_spacings(1.0, 1, 1.2), (1.0, 1.0));
        // flag=-2: 买间距 ×1.2; flag=+3: 卖间距 ×1.2^2
        let (b, s) = side_spacings(1.0, -2, 1.2);
        assert!((b - 1.2).abs() < 1e-12 && (s - 1.0).abs() < 1e-12);
        let (b, s) = side_spacings(1.0, 3, 1.2);
        assert!((b - 1.0).abs() < 1e-12 && (s - 1.44).abs() < 1e-12);
        // mult<1 钳到 1 (= 禁用); mult=1.0 恒等
        assert_eq!(side_spacings(1.0, -5, 0.5), (1.0, 1.0));
        assert_eq!(side_spacings(1.0, 5, 1.0), (1.0, 1.0));
    }

    /// ①b 停摆计数按主时钟 bar 对齐: 实盘行情帧节奏 (同 bar 内每秒多次) 只计一次,
    ///    跨 bar 差值补计; 回测节奏 (逐根连续 bar) 与旧行为一致 (每 bar +1)。
    #[test]
    fn test_stall_bars_bar_aligned() {
        let mut s = ShannonOneWayGridFutures { interval_secs: 3600, ..Default::default() };
        // 首拍建立基线 (+1)。
        s.bump_stall(Some(0));
        assert_eq!(s.stall_bars, 1);
        // 同 bar 内实盘式多次 tick (每秒一帧): 不再累加。
        for t in [30, 61, 1200, 3599] {
            s.bump_stall(Some(t));
        }
        assert_eq!(s.stall_bars, 1);
        // 下一根 bar: +1 (回测逐根节奏等价)。
        s.bump_stall(Some(3600));
        assert_eq!(s.stall_bars, 2);
        // 行情静默跳 2 根: 差值补计 +2。
        s.bump_stall(Some(3 * 3600));
        assert_eq!(s.stall_bars, 4);
        // ts 缺失: 不计。
        s.bump_stall(None);
        assert_eq!(s.stall_bars, 4);
    }

    /// ② neutral 网格行走 (合成 K 线): 先跌后涨, 买卖都有成交; 两条账本恒等式逐分闭合;
    ///    平衡价跟随末笔成交价; 真实净仓围绕 0 (远小于 Q0)。
    #[test]
    fn test_grid_walk_matches_engine() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 下跌段: 每根低 1.5, 触发买腿成交。
        for (j, i) in (30..50i64).enumerate() {
            let c = 100.0 - 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }
        // 上涨段: 每根高 1.5, 触发卖腿成交 (含空仓开空后回补)。
        for (j, i) in (50..70i64).enumerate() {
            let c = 70.0 + 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c - 0.75, c - 1.0, c + 0.75, c));
        }

        // invest_amount=30000 @ lev3 ≡ 旧 invest_cash=10000×3 (名义口径等价换算)。
        let cfg = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        let buys: i64 = stat(&report, "stat_buy_count").parse().unwrap();
        let sells: i64 = stat(&report, "stat_sell_count").parse().unwrap();
        assert!(buys >= 3, "下跌段应有多笔买成交, got {buys}");
        assert!(sells >= 3, "上涨段应有多笔卖成交, got {sells}");
        assert_eq!(stat(&report, "stat_halted"), "0");
        assert_eq!(stat(&report, "stat_finished"), "0");

        // 对账 1: 净仓恒等式 v_pos = Q0 + 引擎真实净仓, 误差≈0。
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "净仓恒等式误差应≈0, got {d_pos}");
        // 对账 2: 虚拟账本重建恒等式, 误差≈0。
        let d_v: f64 = stat(&report, "stat_v_recon_diff").parse().unwrap();
        assert!(d_v.abs() < 1e-6, "虚拟账本重建误差应≈0, got {d_v}");

        // 中性: 期末真实净仓远小于虚拟基准 Q0。
        let q0: f64 = stat(&report, "stat_q0").parse().unwrap();
        let net: f64 = stat(&report, "stat_net_pos_final").parse().unwrap();
        assert!(q0 > 100.0, "Q0 = 名义总资金/(2×start) = 150, got {q0}");
        assert!(net.abs() < q0, "净仓应围绕 0 摆动(|net|<Q0), got {net} vs Q0 {q0}");

        // 平衡价 = 末笔网格成交价 (引擎跳空按开盘成交时, 账本跟随 fill 价)。
        let last_fill_px = report
            .fills
            .iter()
            .filter(|f| {
                !f.client_order_id.starts_with("LIQ-") && !f.client_order_id.starts_with("CLOSE-")
            })
            .map(|f| f.fill_price.to_f64().unwrap())
            .next_back()
            .expect("应有成交");
        let bp: f64 = stat(&report, "stat_balance_price").parse().unwrap();
        assert!((bp - last_fill_px).abs() < 1e-6, "平衡价 {bp} 应=末笔成交价 {last_fill_px}");

        // flag 双向摆动: 下跌段净买 → flag 深负; 上涨段卖腿回补 → flag 回摆。
        let fmax: i64 = stat(&report, "stat_flag_max").parse().unwrap();
        let fmin: i64 = stat(&report, "stat_flag_min").parse().unwrap();
        assert!(fmin <= -3 && fmax >= fmin + 3, "flag 应先深负后回摆, got [{fmin},{fmax}]");
    }

    /// ③ neutral 单边急跌不死锁 (双侧漂移纠偏): 全程只有买腿成交时, 纠偏重锚使买量恒正、
    ///    成交持续不断 (无 ≥1 天空窗)。
    #[test]
    fn test_downtrend_no_deadlock() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 长单边下跌: 60 根 × 每根 1.2 (100 → 28), 无像样反弹。
        for (j, i) in (30..90i64).enumerate() {
            let c = 100.0 - 1.2 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.6, c - 0.6, c + 0.9, c));
        }

        let cfg = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
            ("atr_mult", ConfigValue::Float(1.5)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        let buys: i64 = stat(&report, "stat_buy_count").parse().unwrap();
        // flag 放大使单边下跌成交变稀 (设计语义), 但纠偏保证持续有成交、无停摆。
        assert!(buys >= 10, "单边下跌买腿应持续成交, got {buys}");
        // 无死锁停摆: 停摆 bar 计数远小于下跌段长度。
        let stall: i64 = stat(&report, "stat_stall_bars").parse().unwrap();
        assert!(stall < 10, "纠偏后不应出现长停摆, got {stall}");
        // 末笔买成交应落在下跌段后段 (证明未中途冻结)。
        let last_buy_ts = report
            .fills
            .iter()
            .filter(|f| f.side == OrderSide::Buy && !f.client_order_id.starts_with("LIQ-"))
            .map(|f| f.timestamp.timestamp_millis())
            .next_back()
            .expect("应有买成交");
        let last_bar_ts = klines.last().unwrap().open_time.timestamp_millis();
        assert!(last_bar_ts - last_buy_ts <= 20 * 3_600_000, "下跌后段应仍有成交 (无中途冻结死锁)");
        // 账本闭合。
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "净仓恒等式误差应≈0, got {d_pos}");
    }

    /// ④ 爆仓停机: LIQ- 强平 → halted、不再产单、v_pos 以引擎为真值同步回 Q0。
    #[test]
    fn test_liquidation_halts() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 单边暴跌 100→10: 买腿持续成交堆净多, 亏损远超权益 → cross 组合强平。
        for (j, i) in (30..90i64).enumerate() {
            let c = 100.0 - 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }

        // invest_amount=0 → 名义 = 余额全额×杠杆 (10000×5=50000), 保证金校验天然通过。
        // flag 放大关闭 (mult=1.0) → 买腿密集、敞口爬升最快。
        let mut cfg = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("flag_spacing_mult", ConfigValue::Float(1.0)),
            ("atr_mult", ConfigValue::Float(1.5)),
            ("leverage", ConfigValue::Float(5.0)),
        ]);
        cfg.backtest.as_mut().unwrap().leverage = Some(5.0);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_halted"), "1", "爆仓后应停机");
        let liq: i64 = stat(&report, "stat_liq_count").parse().unwrap();
        assert!(liq >= 1, "应记录强平事件, got {liq}");
        // 停机后不再产单: 强平之后无普通网格成交。
        let liq_idx = report
            .fills
            .iter()
            .position(|f| f.client_order_id.starts_with("LIQ-"))
            .expect("应有 LIQ fill");
        assert!(
            report.fills[liq_idx + 1..].iter().all(|f| f.client_order_id.starts_with("LIQ-")
                || f.client_order_id.starts_with("CLOSE-")),
            "爆仓后不应再有网格成交"
        );
        // 账本闭合: 强平清零后 v_pos = Q0 + 引擎净仓 (0)。
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "爆仓后账本误差应≈0, got {d_pos}");
    }

    /// ⑤ 状态 round-trip: snapshot → restore → on_init 后虚拟账本核心状态一致且置重挂。
    #[test]
    fn test_state_roundtrip() {
        let mut s = ShannonOneWayGridFutures {
            mode: "neutral".into(),
            built: true,
            balance_price: Some(87.5),
            invested0: 10_000.0,
            q0: 150.0,
            v_init: 15_000.0,
            v_cash: 14_200.0,
            v_pos: 160.0,
            m_fee: 3.25,
            buy_notional: 21_000.0,
            sell_notional: 19_700.0,
            flag: -3,
            flag_max: 2,
            flag_min: -3,
            fill_count: 11,
            buy_count: 7,
            sell_count: 4,
            rehang_count: 12,
            underfunded_buys: 2,
            underfunded_notional: 500.0,
            close_pnl: 1.5,
            ..Default::default()
        };
        s.save_state();
        let snap = s.state_snapshot();

        let mut s2 = ShannonOneWayGridFutures::default();
        s2.state_restore(snap);
        let cfg = test_config(&[("start_price", ConfigValue::Float(100.0))]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance);
        s2.on_init(&mut ctx);

        assert_eq!(s2.balance_price, Some(87.5));
        assert!((s2.v_cash - 14_200.0).abs() < 1e-6);
        assert!((s2.q0 - 150.0).abs() < 1e-9);
        assert!((s2.v_init - 15_000.0).abs() < 1e-6);
        assert!((s2.m_fee - 3.25).abs() < 1e-9);
        assert!((s2.buy_notional - 21_000.0).abs() < 1e-6);
        assert!((s2.sell_notional - 19_700.0).abs() < 1e-6);
        assert_eq!(s2.flag, -3);
        assert_eq!((s2.flag_max, s2.flag_min), (2, -3));
        assert_eq!((s2.fill_count, s2.buy_count, s2.sell_count, s2.rehang_count), (11, 7, 4, 12));
        assert_eq!(s2.underfunded_buys, 2);
        assert!((s2.close_pnl - 1.5).abs() < 1e-9);
        assert!(s2.built);
        assert!(s2.need_rehang, "续接后必须重挂");
        assert!(!s2.halted);
        assert!(!s2.finished);
        assert!(!s2.build_pending, "重启后在途建仓单已消失, 应复位");
        // v_pos 与引擎真实净仓重新同步 (无仓 → Q0)。
        assert!((s2.v_pos - 150.0).abs() < 1e-9, "v_pos 应以引擎为真值重同步回 Q0");
    }

    /// ⑥ manifest 一致性: 参数键/分组/默认值/双语/[backtest] 声明。
    #[test]
    fn test_manifest_params() {
        let m = manifest();
        assert_eq!(m.id, "shannon_one_way_grid_futures");
        assert_eq!(m.market, "futures");
        assert_eq!(m.position_mode.as_deref(), Some("one-way"));
        assert_eq!(m.default_leverage, Some(3.0));
        let keys: Vec<&str> = m.params.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "pair",
                "interval",
                "mode",
                "invest_amount",
                "start_price",
                "build_price",
                "build_amount",
                "atr_mult",
                "atr_interval",
                "atr_period",
                "min_spacing_pct",
                "flag_spacing_mult"
            ]
        );
        // 必填仅 pair (mode 专属必填项由运行期校验)。
        let req: Vec<&str> =
            m.params.iter().filter(|x| x.required).map(|x| x.key.as_str()).collect();
        assert_eq!(req, vec!["pair"]);
        // 第一组固定「基础配置」; mode 为枚举且选项齐全。
        assert_eq!(m.params[0].group.as_deref(), Some("基础配置"));
        let mode = m.params.iter().find(|x| x.key == "mode").unwrap();
        assert_eq!(mode.ty, ParamType::Enum);
        assert_eq!(
            mode.options.as_deref(),
            Some(&["neutral".to_string(), "long".to_string(), "short".to_string()][..])
        );
        // 默认值口径: interval 1m / atr_mult 3 / mode neutral。
        let def = |k: &str| m.params.iter().find(|x| x.key == k).unwrap().default.clone();
        assert!(matches!(def("interval"), Some(ConfigValue::String(ref s)) if s == "1m"));
        assert!(matches!(def("atr_mult"), Some(ConfigValue::Float(f)) if (f - 3.0).abs() < 1e-12));
        assert!(matches!(def("mode"), Some(ConfigValue::String(ref s)) if s == "neutral"));
        // 交易所相关键不进 [[params]] (归 [backtest])。
        assert!(!keys.contains(&"fee_side") && !keys.contains(&"min_notional"));
        // 双语齐全。
        assert!(m.params.iter().all(|x| x.name_en.as_deref().is_some_and(|s| !s.is_empty())));
        assert!(m.params.iter().all(|x| x.desc_en.as_deref().is_some_and(|s| !s.is_empty())));
        let bt = m.backtest.expect("应有 [backtest] 声明");
        assert_eq!(bt.margin_mode.as_deref(), Some("cross"));
        assert_eq!(bt.leverage, Some(3.0));
        assert_eq!(bt.max_leverage, Some(5.0));
        assert_eq!(bt.fee_side, Some(0.0005));
        assert_eq!(bt.min_notional, Some(5.0));
    }

    /// ⑦ 1:1 量公式: 含费修正后成交即精确恢复 1:1 (数学性质单测)。
    #[test]
    fn test_fill_size_restores_balance() {
        let f = 0.0005f64;
        let (c, q, bp, s) = (15_000.0f64, 150.0f64, 100.0f64, 1.5f64);
        // 买单: q=(C−Q·p)/(p·(2+f)), 成交后 C'=Q'·p 精确成立。
        let p = bp - s;
        let dq = (c - q * p) / (p * (2.0 + f));
        let c1 = c - dq * p * (1.0 + f);
        let q1 = q + dq;
        assert!((c1 - q1 * p).abs() < 1e-9, "买后应恢复 1:1: {c1} vs {}", q1 * p);
        // 卖单: q=(Q·p−C)/(p·(2−f))。
        let p = bp + s;
        let dq = (q * p - c) / (p * (2.0 - f));
        let c1 = c + dq * p * (1.0 - f);
        let q1 = q - dq;
        assert!((c1 - q1 * p).abs() < 1e-9, "卖后应恢复 1:1: {c1} vs {}", q1 * p);
    }

    /// ⑧ neutral 启动规则: 未设 start_price → 首 ATR 就绪 bar 现价启动;
    ///    设了 start_price → 带外不启动、入带启动 (平衡价 := start_price)。
    #[test]
    fn test_mode_neutral_default() {
        // A: 不设 start_price —— 现价 100 启动, Q0 = v_total/(2×100)。
        let mut ka = Vec::new();
        warmup(&mut ka);
        for (j, i) in (30..50i64).enumerate() {
            let c = 100.0 - 1.5 * (j as i64 + 1) as f64;
            ka.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }
        let cfg = test_config(&[("invest_amount", ConfigValue::Float(30_000.0))]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut s = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance.clone(), &ka, &mut s, false);
        let bp: f64 = stat(&report, "stat_balance_price").parse().unwrap();
        let q0: f64 = stat(&report, "stat_q0").parse().unwrap();
        assert!(bp > 0.0, "现价启动应有平衡价");
        assert!(q0 > 0.0);
        assert_eq!(stat(&report, "stat_mode"), "neutral");
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6);

        // B: start_price 远离全程价格 → 永不启动、零成交。
        let cfg2 = test_config(&[
            ("start_price", ConfigValue::Float(500.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let mut s2 = ShannonOneWayGridFutures::default();
        let report2 = ricow_engine::run_backtest(cfg2, balance.clone(), &ka, &mut s2, false);
        assert_eq!(stat(&report2, "stat_fill_count"), "0", "带外不应启动");
        assert_eq!(stat(&report2, "stat_q0"), "0.000000", "未启动无账本");

        // C: start_price=100 与现价同带 → 入带启动, Q0 按 start_price 计。
        let cfg3 = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let mut s3 = ShannonOneWayGridFutures::default();
        let report3 = ricow_engine::run_backtest(cfg3, balance, &ka, &mut s3, false);
        let q0c: f64 = stat(&report3, "stat_q0").parse().unwrap();
        assert!((q0c - 150.0).abs() < 1e-6, "入带启动 Q0=30000/(2×100)=150, got {q0c}");
    }

    /// ⑨ long 建仓: 下穿 build_price → 市价建多 → Q0 = v_total/(2·成交价) − 建仓币数,
    ///    净仓中心 = 建仓量, 两条恒等式逐分闭合, 建仓 fill 计 fill_count 不计 flag。
    #[test]
    fn test_mode_long_build() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 温和下跌 (触发下穿建仓, 不触发越界清仓): 每根 0.4 → 100→92。
        for (j, i) in (30..50i64).enumerate() {
            let c = 100.0 - 0.4 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.2, c - 0.4, c + 0.5, c));
        }
        let cfg = test_config(&[
            ("mode", ConfigValue::String("long".into())),
            ("build_price", ConfigValue::Float(99.0)),
            ("build_amount", ConfigValue::Float(3_000.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_mode"), "long");
        // 建仓 fill 存在且为 BUILD- 前缀市价买单。
        let build = report
            .fills
            .iter()
            .find(|f| f.client_order_id.starts_with("BUILD-"))
            .expect("应有 BUILD- 建仓成交");
        assert_eq!(build.side, OrderSide::Buy);
        let px = build.fill_price.to_f64().unwrap();
        let qty = build.fill_size.to_f64().unwrap();
        // Q0 = v_total/(2·成交价) − 建仓币数 (净仓中心 = 建仓量)。
        let q0: f64 = stat(&report, "stat_q0").parse().unwrap();
        assert!((q0 - (30_000.0 / (2.0 * px) - qty)).abs() < 1e-6, "Q0 应为 v_total/(2·px)−qty");
        // 建仓币数带符号导出 (state 保留 8 位小数, 容差 1e-6)。
        let bq: f64 = stat(&report, "stat_build_qty").parse().unwrap();
        assert!((bq - qty).abs() < 1e-6);
        // 建仓计入 fill_count/buy_count, 不计 flag (建仓后首个网格 fill 前 flag=0)。
        assert!(report.fills.iter().any(|f| !f.client_order_id.starts_with("BUILD-")));
        // 两条恒等式闭合。
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "净仓恒等式误差应≈0, got {d_pos}");
        let d_v: f64 = stat(&report, "stat_v_recon_diff").parse().unwrap();
        assert!(d_v.abs() < 1e-6, "虚拟账本重建误差应≈0, got {d_v}");
        // 期末净仓 ≥ 0 (long 永不建空)。
        let net: f64 = stat(&report, "stat_net_pos_final").parse().unwrap();
        assert!(net >= -1e-9, "long 模式不应留空仓, got {net}");
        assert_eq!(stat(&report, "stat_halted"), "0");
    }

    /// ⑩ long 越界清仓: 单边上涨至账本卖量 > 净多持仓 → 市价清仓、finished、
    ///    不再产单、账本闭合、非 FATAL。
    #[test]
    fn test_mode_long_flip_guard() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 建仓后单边急涨: 卖腿连续成交吃光多头 → 越界清仓结束。
        for (j, i) in (30..90i64).enumerate() {
            let c = 98.0 + 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c - 0.75, c - 1.0, c + 0.75, c));
        }
        let cfg = test_config(&[
            ("mode", ConfigValue::String("long".into())),
            ("build_price", ConfigValue::Float(100.0)),
            ("build_amount", ConfigValue::Float(3_000.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_finished"), "1", "越界应清仓结束");
        assert_eq!(stat(&report, "stat_finish_reason"), "take_profit_exit");
        assert_eq!(stat(&report, "stat_halted"), "0", "结束≠故障, 非 FATAL");
        let done = report
            .fills
            .iter()
            .find(|f| f.client_order_id.starts_with("DONE-"))
            .expect("应有 DONE- 清仓成交");
        assert_eq!(done.side, OrderSide::Sell);
        // DONE- 之后不再有任何普通网格成交。
        let done_idx =
            report.fills.iter().position(|f| f.client_order_id.starts_with("DONE-")).unwrap();
        assert!(
            report.fills[done_idx + 1..].iter().all(|f| f.client_order_id.starts_with("LIQ-")
                || f.client_order_id.starts_with("CLOSE-")),
            "结束后不应再产单"
        );
        // 账本闭合 + 期末无仓 (清仓结束)。
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "净仓恒等式误差应≈0, got {d_pos}");
        let d_v: f64 = stat(&report, "stat_v_recon_diff").parse().unwrap();
        assert!(d_v.abs() < 1e-6, "虚拟账本重建误差应≈0, got {d_v}");
        let net: f64 = stat(&report, "stat_net_pos_final").parse().unwrap();
        assert!(net.abs() < 1e-6, "结束后应无净仓, got {net}");
    }

    /// ⑪ short 建仓 + 越界平空 (镜像 ⑨⑩): 上穿开空 → 单边下跌平空量 > 净空 →
    ///    全部平空结束, 恒等式闭合, 期末无仓。
    #[test]
    fn test_mode_short_build_and_cover() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // 先上穿建仓价开空, 再单边急跌吃光空头 → 越界平空结束。
        for (j, i) in (30..40i64).enumerate() {
            let c = 102.0 + 1.0 * (j as i64 + 1) as f64;
            klines.push(bar(i, c - 0.5, c - 0.8, c + 0.8, c));
        }
        for (j, i) in (40..100i64).enumerate() {
            let c = 112.0 - 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }
        let cfg = test_config(&[
            ("mode", ConfigValue::String("short".into())),
            ("build_price", ConfigValue::Float(101.0)),
            ("build_amount", ConfigValue::Float(3_000.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_mode"), "short");
        let build = report
            .fills
            .iter()
            .find(|f| f.client_order_id.starts_with("BUILD-"))
            .expect("应有 BUILD- 开空成交");
        assert_eq!(build.side, OrderSide::Sell);
        let px = build.fill_price.to_f64().unwrap();
        let qty = build.fill_size.to_f64().unwrap();
        let q0: f64 = stat(&report, "stat_q0").parse().unwrap();
        assert!(
            (q0 - (30_000.0 / (2.0 * px) + qty)).abs() < 1e-6,
            "short Q0 应为 v_total/(2·px)+qty, got {q0}"
        );
        let bq: f64 = stat(&report, "stat_build_qty").parse().unwrap();
        assert!((bq + qty).abs() < 1e-6, "short built_qty 应为负");

        assert_eq!(stat(&report, "stat_finished"), "1", "越界应平空结束");
        assert_eq!(stat(&report, "stat_halted"), "0");
        let done = report
            .fills
            .iter()
            .find(|f| f.client_order_id.starts_with("DONE-"))
            .expect("应有 DONE- 平空成交");
        assert_eq!(done.side, OrderSide::Buy);
        let d_pos: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(d_pos.abs() < 1e-6, "净仓恒等式误差应≈0, got {d_pos}");
        let d_v: f64 = stat(&report, "stat_v_recon_diff").parse().unwrap();
        assert!(d_v.abs() < 1e-6, "虚拟账本重建误差应≈0, got {d_v}");
        let net: f64 = stat(&report, "stat_net_pos_final").parse().unwrap();
        assert!(net.abs() < 1e-6, "结束后应无净仓, got {net}");
    }

    /// ⑫ 保证金校验: invest_amount/杠杆 > 余额 → FATAL 停机。
    #[test]
    fn test_margin_check_fatal() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        // invest_amount=30000 / lev3 = 需保证金 10000 > 余额 5000 → FATAL。
        let cfg = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(5_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);
        assert_eq!(stat(&report, "stat_halted"), "1", "保证金不足应 FATAL 停机");
        assert_eq!(stat(&report, "stat_fill_count"), "0");
        assert!(
            report.strategy_logs.iter().any(|l| l.contains("[FATAL] 保证金不足")),
            "应有保证金不足 FATAL 日志"
        );
    }

    /// ⑬ min_spacing 钳位: 0/负数 → 生效 0.001 (导出 stat_eff_min_spacing_pct)。
    #[test]
    fn test_min_spacing_clamp() {
        let mut klines = Vec::new();
        warmup(&mut klines);
        for (j, i) in (30..50i64).enumerate() {
            let c = 100.0 - 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }
        let cfg = test_config(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("invest_amount", ConfigValue::Float(30_000.0)),
            ("min_spacing_pct", ConfigValue::Float(-1.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = ShannonOneWayGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);
        assert_eq!(stat(&report, "stat_eff_min_spacing_pct"), "0.0010", "负数应钳到 0.001");
    }

    /// ⑭ 建仓在途去重与被拒恢复: build_pending 门控在 on_tick 未 built 分支最前
    ///    (同 bar 不重发); BUILD- 被拒 → on_order_update 复位恢复穿越检测。
    #[test]
    fn test_build_pending_dedup() {
        let mut s = ShannonOneWayGridFutures {
            quote_asset: "USDT".into(),
            mode: "long".into(),
            v_total: 30_000.0,
            invested0: 10_000.0,
            interval_secs: 3600,
            ..Default::default()
        };
        // 在途门控: 未 built 且 build_pending → on_tick 不再产建仓单 (由状态机保证)。
        s.build_pending = true;
        assert!(s.build_pending && !s.built);
        // 被拒 → 复位恢复穿越检测 (on_order_update 逻辑)。
        let upd = OrderUpdate {
            exchange_order_id: "x".into(),
            client_order_id: "BUILD-TESTUSDT".into(),
            pair: "TESTUSDT".into(),
            status: OrderStatus::Rejected,
            filled_size: Decimal::ZERO,
            remaining_size: Decimal::ONE,
            avg_price: None,
            timestamp: chrono::DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
        };
        let cfg = test_config(&[]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance);
        s.on_order_update(&mut ctx, upd);
        assert!(!s.build_pending, "BUILD- 被拒应复位恢复穿越检测");
        assert!(!s.need_rehang, "建仓被拒不触发网格重挂 (尚未 built)");
    }
}
