//! 合约中性网格 (Rust 原生): 币安式固定金额双向网格。
//!
//! 启动不建仓: 中间价 ref 挂买单价 ref−买间距、卖单价 ref+卖间距, 每笔数量 =
//! 每格金额 / 挂单价 (USDT 名义, 买卖统一)。任一成交后成交价即新中间价,
//! 全撤重挂两侧 (事件模型: on_fill 直接返回撤单 + 新挂单指令)。
//!
//! 挂单按净仓位向中和方向整体偏移中间价: 偏移 = −clamp(仓位%×mid_shift_per_pos, ±100%)×间距
//! (默认每 1% 仓位偏移 2.5% 间距, |仓位|≥40% ≈10 格饱和; 0=禁用)。仓位 = 净名义/投资额
//! (买正卖负, 与冻结闸门同口径)。净多后卖腿贴回成本快速减仓、净空后买腿贴回卖价快速回补;
//! ref 锚点仍恒等于成交价, 不受偏移影响。
//!
//! 每笔成交推进净头寸 net_qty (买 + / 卖 −, one-way 先平后开天然中和);
//! 成交入配对栈 (LIFO): 栈非空时, 与栈顶反向的那条挂单腿直接按栈顶 lot 的量下单
//! (净多积累 → 卖单挂栈顶买单的币数; 净空积累 → 买单挂栈顶卖单的 USDT 额/挂单价),
//! 成交即弹出栈顶 —— 一笔成交完成配对与减仓, 配对盈亏如实记录, 用网格防止仓位
//! 单方向积累 (偏移后买入腿贴市价时配对毛利润趋近 0, 属快速回补的设计代价)。间距随 ATR 波动自适应 (含最小间距下限)。净名义敞口 |net_qty|×ref + 每格金额
//! 超过投资额上限时, 冻结趋势侧挂单并报警 (stat_freeze_count), 配对腿 (减仓方向)
//! 照常; 敞口回落自动解冻。
//!
//! 爆仓价实时监控, LIQ- 强平即停机不再交易; 断点续接持久化 ref/net_qty/flag/
//! 成本锚与统计计数; stat_* 经 state_snapshot 导出。
//!
//! 盈亏口径: 已实现/未实现用成本法 (锚定净仓加权均价 anchor_cost)。网格低买高卖
//! 使成本法与引擎"先平后开"已实现口径对同一净仓的成本认定不同 —— 两口径并列导出
//! (stat_realized_cost / stat_realized_engine) 供核对, 引擎口径为报告主账。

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

/// 报价资产推导 (与 `exec.detect_quote` 同口径): pair 尾部匹配, 兜底 "USDT"。
pub(crate) fn detect_quote(pair: &str) -> String {
    const QUOTES: [&str; 8] = ["USDT", "USDC", "BUSD", "FDUSD", "TUSD", "DAI", "EUR", "USD"];
    for q in QUOTES {
        if pair.len() > q.len() && pair.ends_with(q) {
            return q.to_string();
        }
    }
    "USDT".to_string()
}

/// 冻结闸门: 净多超限冻结买腿、净空超限冻结卖腿 (趋势侧 = 加重净敞口的一侧)。
/// 判定: |net_qty|×ref + order_amount > invest_amount 时冻结; 净仓为 0 或参数无效不冻结。
fn frozen_leg(
    net_qty: f64,
    ref_price: f64,
    order_amount: f64,
    invest_amount: f64,
) -> Option<OrderSide> {
    if ref_price <= 0.0 || invest_amount <= 0.0 || order_amount <= 0.0 || net_qty == 0.0 {
        return None;
    }
    if net_qty.abs() * ref_price + order_amount <= invest_amount {
        return None;
    }
    Some(if net_qty > 0.0 { OrderSide::Buy } else { OrderSide::Sell })
}

/// 待配对网格成交 (栈元素): 普通网格成交入栈, 反向成交弹出配对。
#[derive(Clone, Copy, PartialEq)]
struct GridLot {
    side: OrderSide,
    qty: f64,
    price: f64,
    ts: i64,
}

/// 配对腿挂单量: 栈顶 lot 与本腿反向时按栈顶量配对 —— 卖腿配买 lot 直接挂 lot.qty 币,
/// 买腿配卖 lot 挂同 USDT 额 (lot.qty×lot.price/挂单价)。栈空/同向/非法价 → None
/// (该腿用普通网格金额)。成交即弹出栈顶, 一笔完成配对与减仓。
fn pair_qty(top: Option<GridLot>, side: OrderSide, px: f64) -> Option<f64> {
    let lot = top.filter(|l| l.side != side)?;
    if px <= 0.0 {
        return None;
    }
    let q = match side {
        OrderSide::Sell => lot.qty,
        OrderSide::Buy => lot.qty * lot.price / px,
    };
    (q > 0.0).then_some(q)
}

/// 仓位驱动中间价偏移 (快速中和方向): 净多下移、净空上移, 每 1% 净仓位移 step×间距,
/// 饱和于 ±1 个间距 (step=0.025 时 |仓位|≥40% 封顶; step=0 禁用)。
/// pos_ratio = 净名义/投资额 (买正卖负), 与冻结闸门同口径。
fn mid_shift(pos_ratio: f64, step: f64, spacing: f64) -> f64 {
    (-(pos_ratio * 100.0) * step).clamp(-1.0, 1.0) * spacing
}

/// 策略实现。
#[derive(Default)]
pub struct NeutralGridFutures {
    quote_asset: String,
    /// 中间价已初始化 (首根 bar 现价)。
    built: bool,
    need_rehang: bool,
    halted: bool,
    fatal: f64,
    cost_checked: bool,
    last_bar_ts: Option<i64>,
    // 网格核心状态
    ref_price: Option<f64>,
    net_qty: f64,
    flag: i64,
    flag_max: i64,
    flag_min: i64,
    /// 连续方向计数: 与上一笔同向则绝对值 +1, 换向重置为 ±1 (符号 = 连击方向, 买负卖正)。
    /// 净仓加权均价 (成本法盈亏锚); 净仓归零/反手时重置。
    anchor_cost: f64,
    /// 配对栈 (LIFO): 同向入栈, 反向成交弹出配对。
    pending: std::collections::VecDeque<GridLot>,
    pair_count: i64,
    pair_pnl: f64,
    pair_loss_count: i64,
    stack_depth_max: i64,
    realized_cost: f64,
    close_pnl: f64,
    m_fee: f64,
    /// 本决策 bar 的基础间距 (on_tick 算好, do_rehang 复用)。
    spacing_base: f64,
    // 计数
    fill_count: i64,
    buy_count: i64,
    sell_count: i64,
    rehang_count: i64,
    skip_no_atr: i64,
    skip_notional: i64,
    // 冻结闸门
    freeze_count: i64,
    freeze_side: String,
    freeze_active: bool,
    // 爆仓监控
    liq_warned: bool,
    liq_price_final: f64,
    liq_dist_min: Option<f64>,
    liq_dist_min_ts: Option<i64>,
    liq_dist_min_price: f64,
    liq_count: i64,
    liq_pnl: f64,
    // 停摆可观测性 (距上次成交, 单位 = 主时钟 bar)
    stall_bars: i64,
    /// 主时钟周期秒数 (on_init 按 interval 解析), 停摆计数的对齐基准。
    interval_secs: i64,
    /// 上次停摆计数时的主时钟 bar key (实盘行情帧驱动下同 bar 去重、跨 bar 差值补计)。
    stall_bar_key: Option<i64>,
    last_fill_ts: Option<i64>,
    stall_warned_at: Option<i64>,
    // 观测值
    last_price: f64,
    exposure_max: f64,
    buy_px: f64,
    sell_px: f64,
    buy_qty: f64,
    sell_qty: f64,
    /// 期初 quote 现金 (资金费残差核对基准)。
    cash0: f64,
    /// 首次挂单前已用引擎真实净仓对账。
    ledger_synced: bool,
    // 状态持久化与重启注回、日志缓冲
    state: HashMap<String, String>,
    restored: HashMap<String, String>,
    logs: Vec<String>,
}

// ---- ctx 读取助手 (Decimal → f64 快照口径) ----

pub(crate) fn num(ctx: &dyn Context, key: &str, dflt: f64) -> f64 {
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

/// 允许 0 为合法值的数值读取 (num 把 0 当缺失回退默认, 会吞掉 "0=禁用" 语义)。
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

/// 主时钟周期标签 → 秒 (未知/空回退 3600)。
pub(crate) fn interval_secs(tf: &str) -> i64 {
    ricow_strategy::tf_ms_of(tf).map_or(3600, |ms| (ms / 1000).max(1))
}

pub(crate) fn f64_of(d: Option<Decimal>) -> f64 {
    d.and_then(|v| v.to_f64()).unwrap_or(0.0)
}

impl NeutralGridFutures {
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

    fn pos_liq(&self, ctx: &dyn Context, pair: &str, side: OrderSide) -> Option<f64> {
        ctx.position_directional(pair, side)
            .and_then(|p| p.liquidation_price.as_ref().and_then(|d| d.to_f64()))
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

    fn save_state(&mut self) {
        if let Some(r) = self.ref_price {
            self.state_set("ref_price", format!("{r:.10}"));
        }
        self.state_set("built", if self.built { "1" } else { "0" }.to_string());
        self.state_set("net_qty", format!("{:.10}", self.net_qty));
        self.state_set("flag", format!("{}", self.flag));
        self.state_set("stack_n", format!("{}", self.pending.len()));
        let rows: Vec<String> = self
            .pending
            .iter()
            .map(|l| {
                format!(
                    "{}|{:.10}|{:.10}|{}",
                    if l.side == OrderSide::Buy { "B" } else { "S" },
                    l.qty,
                    l.price,
                    l.ts
                )
            })
            .collect();
        for (i, row) in rows.iter().enumerate() {
            self.state_set(&format!("stack_{i}"), row.clone());
        }
        self.state_set("pair_count", format!("{}", self.pair_count));
        self.state_set("pair_pnl", format!("{:.10}", self.pair_pnl));
        self.state_set("pair_loss_count", format!("{}", self.pair_loss_count));
        self.state_set("stack_depth_max", format!("{}", self.stack_depth_max));
        self.state_set("anchor_cost", format!("{:.10}", self.anchor_cost));
        self.state_set("realized_cost", format!("{:.10}", self.realized_cost));
        self.state_set("m_fee", format!("{:.10}", self.m_fee));
        self.state_set("buy_count", format!("{}", self.buy_count));
        self.state_set("sell_count", format!("{}", self.sell_count));
        self.state_set("fill_count", format!("{}", self.fill_count));
        self.state_set("rehang_count", format!("{}", self.rehang_count));
        self.state_set("freeze_count", format!("{}", self.freeze_count));
        self.state_set("freeze_side", self.freeze_side.clone());
        self.state_set("freeze_active", if self.freeze_active { "1" } else { "0" }.to_string());
        self.state_set("cash0", format!("{:.10}", self.cash0));
        if let Some(t) = self.last_fill_ts {
            self.state_set("last_fill_ts", format!("{t}"));
        }
        self.state_set("halted", if self.halted { "1" } else { "0" }.to_string());
    }

    /// 净仓成本法推进: 反向成交先按均价记已实现, 同向加仓加权均价, 反手重置成本。
    fn cost_apply(&mut self, side: OrderSide, size: f64, px: f64) {
        let signed = if side == OrderSide::Buy { size } else { -size };
        let old = self.net_qty;
        let new = old + signed;
        // 削减旧净仓的部分: 已实现 = 平仓量 × (成交价 − 均价) × 旧方向。
        if old != 0.0 && (old > 0.0) != (signed > 0.0) {
            let close_sz = size.min(old.abs());
            self.realized_cost += close_sz * (px - self.anchor_cost) * old.signum();
        }
        if new == 0.0 {
            self.anchor_cost = 0.0;
        } else if old != 0.0 && (old > 0.0) == (new > 0.0) {
            if old.abs() <= new.abs() {
                // 同向加仓: 加权均价。
                self.anchor_cost = (self.anchor_cost * old.abs() + px * signed.abs()) / new.abs();
            } // 部分减仓 (方向不变、净额变小): 均价保持。
        } else {
            // 空仓开新腿或方向反手: 成本 = 成交价。
            self.anchor_cost = px;
        }
        self.net_qty = new;
    }

    /// 冻结闸门记账: 进入新冻结事件 (首次触发或换边) 返回 true (报警一次, 去重)。
    fn update_freeze(&mut self, frozen: Option<OrderSide>) -> bool {
        match frozen {
            Some(side) => {
                let name = if side == OrderSide::Buy { "买" } else { "卖" }.to_string();
                if !self.freeze_active || self.freeze_side != name {
                    self.freeze_active = true;
                    self.freeze_side = name;
                    self.freeze_count += 1;
                    return true;
                }
                false
            }
            None => {
                self.freeze_active = false;
                false
            }
        }
    }

    /// 全撤重挂 (成交与 ref 变更共享出口): 栈顶反向腿按栈顶 lot 量挂配对单
    /// (名义不足门槛退回网格金额), 其余腿挂 order_amount/挂单价; 冻结侧撤而不挂。
    fn do_rehang(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        let pair = cfg_str(ctx, "pair").to_string();
        let Some(r) = self.ref_price else { return vec![] };
        let order_amount = num(ctx, "order_amount", 100.0);
        let invest_amount = num(ctx, "invest_amount", 1000.0);
        let min_notional = num(ctx, "min_notional", 5.0);
        let mut min_pct = num(ctx, "min_spacing_pct", 0.002);
        if min_pct < 0.0 {
            min_pct = 0.0; // 负数 = 禁用下限
        }
        let s = self.spacing_base.max(min_pct * r);
        if s <= 0.0 || order_amount <= 0.0 {
            return vec![];
        }
        // 中间价按净仓位向中和方向偏移 (ref 锚点不变, 仅挂单价平移):
        // 净多下移让卖腿贴回成本快速减仓, 净空对称。
        let shift_step = num_zeroable(ctx, "mid_shift_per_pos", 0.025).max(0.0);
        let pos_ratio = if invest_amount > 0.0 && r > 0.0 {
            self.net_qty * r / invest_amount
        } else {
            0.0
        };
        let shift = mid_shift(pos_ratio, shift_step, s);
        let mid = r + shift;
        let buy_px = mid - s;
        let sell_px = mid + s;
        let frozen = frozen_leg(self.net_qty, r, order_amount, invest_amount);

        let mut orders: Vec<OrderRequest> = vec![cancel_pending(&pair)];
        let mut placed = 0;
        let top = self.pending.back().copied();

        if frozen != Some(OrderSide::Buy) && buy_px > 0.0 {
            let qty = pair_qty(top, OrderSide::Buy, buy_px)
                .filter(|q| q * buy_px >= min_notional)
                .unwrap_or(order_amount / buy_px);
            if qty * buy_px >= min_notional {
                if let (Some(size), Some(px)) =
                    (Decimal::from_f64_retain(qty), Decimal::from_f64_retain(buy_px))
                {
                    orders.push(place_limit(&pair, OrderSide::Buy, px, size));
                    self.buy_px = buy_px;
                    self.buy_qty = qty;
                    placed += 1;
                }
            } else {
                self.skip_notional += 1;
            }
        }
        if frozen != Some(OrderSide::Sell) {
            let qty = pair_qty(top, OrderSide::Sell, sell_px)
                .filter(|q| q * sell_px >= min_notional)
                .unwrap_or(order_amount / sell_px);
            if qty * sell_px >= min_notional {
                if let (Some(size), Some(px)) =
                    (Decimal::from_f64_retain(qty), Decimal::from_f64_retain(sell_px))
                {
                    orders.push(place_limit(&pair, OrderSide::Sell, px, size));
                    self.sell_px = sell_px;
                    self.sell_qty = qty;
                    placed += 1;
                }
            } else {
                self.skip_notional += 1;
            }
        }

        if self.update_freeze(frozen) {
            let e = self.net_qty.abs() * r;
            let msg = format!(
                "[neutral_grid_futures] [WARN] 趋势侧冻结: 净名义敞口 {:.2} + 每格 {:.2} > 投资额 {:.2}, \
                 {}腿不再挂单 (第 {} 次; 敞口回落自动解冻)",
                e,
                order_amount,
                invest_amount,
                self.freeze_side,
                self.freeze_count
            );
            self.log(ctx, msg);
        }

        if placed == 0 {
            // 两侧都挂不出 (间距异常/小名义): 保留旧挂单, 下一 tick 再试 (防永久停摆)。
            return vec![];
        }

        self.need_rehang = false;
        self.rehang_count += 1;
        self.save_state();
        let msg = format!(
            "[neutral_grid_futures] 网格重挂 #{}: 中间价 {:.4} 偏移 {:+.4} 基础间距 {:.4} flag={} \
             买 {:.4}×{:.6} / 卖 {:.4}×{:.6} | 净仓 {:.6} 敞口 {:.2}{}",
            self.rehang_count,
            r,
            shift,
            s,
            self.flag,
            if buy_px > 0.0 { format!("{buy_px:.4}") } else { "-".to_string() },
            self.buy_qty,
            sell_px,
            self.sell_qty,
            self.net_qty,
            self.net_qty.abs() * r,
            match frozen {
                Some(OrderSide::Buy) => " [冻结买腿]",
                Some(OrderSide::Sell) => " [冻结卖腿]",
                None => "",
            }
        );
        self.log(ctx, msg);
        orders
    }
}

/// 撤单指令 (撤该 pair 全部在途挂单)。
pub(crate) fn cancel_pending(pair: &str) -> OrderRequest {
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
pub(crate) fn place_limit(
    pair: &str,
    side: OrderSide,
    price: Decimal,
    size: Decimal,
) -> OrderRequest {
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

impl Strategy for NeutralGridFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        self.quote_asset = detect_quote(&pair);
        // 数据需求声明: 主时钟 + ATR 序列 (周期与根数由策略显式给出)。
        let interval = {
            let v = cfg_str(ctx, "interval");
            if v.is_empty() {
                "1h".to_string()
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

        *self = NeutralGridFutures {
            quote_asset: self.quote_asset.clone(),
            restored: std::mem::take(&mut self.restored),
            ..Default::default()
        };
        // 断点续接: 引擎已把上次会话的状态注入 (state_restore)。
        self.state = self.restored.clone();
        self.interval_secs = interval_secs(&interval);
        self.cash0 = f64_of(ctx.balance(&self.quote_asset));

        // 杠杆校验: 1~50 倍, 越界 FATAL 停机。杠杆唯一权威 = 清单 default_leverage;
        // num() 将 0 折为默认, 下界用 <1 捕获。
        let leverage = num(ctx, "leverage", 10.0);
        if !(1.0..=50.0).contains(&leverage) {
            self.halted = true;
            self.fatal = 1.0;
            let msg = format!(
                "[neutral_grid_futures] [FATAL] 杠杆越界 -> 停机: leverage={leverage:.2} 必须在 1~50 之间 \
                 (默认 10; 与清单 default_leverage / [backtest].leverage 保持一致)"
            );
            self.log(ctx, msg);
            return;
        }

        // 断点续接: 恢复中间价与净仓账本, 重启后必须重挂 (停机撤单兜底已清掉本策略挂单)。
        let r = self.state_get("ref_price").and_then(|s| s.parse::<f64>().ok());
        let built_flag = self.state_get("built").map(|s| s == "1").unwrap_or(false);
        if let Some(r) = r.filter(|v| *v > 0.0) {
            if built_flag {
                self.ref_price = Some(r);
                self.built = true;
                self.net_qty =
                    self.state_get("net_qty").and_then(|s| s.parse().ok()).unwrap_or(0.0);
                self.flag = self.state_get("flag").and_then(|s| s.parse().ok()).unwrap_or(0);
                // 配对栈与计数恢复。
                self.pending.clear();
                let stack_n = self.state_get("stack_n").and_then(|s| s.parse().ok()).unwrap_or(0);
                for i in 0..stack_n.max(0) {
                    if let Some(raw) = self.state_get(&format!("stack_{i}")) {
                        let mut it = raw.split('|');
                        if let (Some(sd), Some(q), Some(p), Some(t)) =
                            (it.next(), it.next(), it.next(), it.next())
                        {
                            if let (Ok(qv), Ok(pv), Ok(tv)) =
                                (q.parse::<f64>(), p.parse::<f64>(), t.parse::<i64>())
                            {
                                let side = if sd == "B" { OrderSide::Buy } else { OrderSide::Sell };
                                self.pending.push_back(GridLot {
                                    side,
                                    qty: qv,
                                    price: pv,
                                    ts: tv,
                                });
                            }
                        }
                    }
                }
                self.pair_count =
                    self.state_get("pair_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.pair_pnl =
                    self.state_get("pair_pnl").and_then(|s| s.parse().ok()).unwrap_or(0.0);
                self.pair_loss_count =
                    self.state_get("pair_loss_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.stack_depth_max =
                    self.state_get("stack_depth_max").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.anchor_cost =
                    self.state_get("anchor_cost").and_then(|s| s.parse().ok()).unwrap_or(0.0);
                self.realized_cost =
                    self.state_get("realized_cost").and_then(|s| s.parse().ok()).unwrap_or(0.0);
                self.m_fee = self.state_get("m_fee").and_then(|s| s.parse().ok()).unwrap_or(0.0);
                self.buy_count =
                    self.state_get("buy_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.sell_count =
                    self.state_get("sell_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.fill_count =
                    self.state_get("fill_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.rehang_count =
                    self.state_get("rehang_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.freeze_count =
                    self.state_get("freeze_count").and_then(|s| s.parse().ok()).unwrap_or(0);
                self.freeze_side = self.state_get("freeze_side").cloned().unwrap_or_default();
                self.freeze_active =
                    self.state_get("freeze_active").map(|s| s == "1").unwrap_or(false);
                self.cash0 =
                    self.state_get("cash0").and_then(|s| s.parse().ok()).unwrap_or(self.cash0);
                self.last_fill_ts = self.state_get("last_fill_ts").and_then(|s| s.parse().ok());
                self.need_rehang = true;
                self.halted = self.state_get("halted").map(|s| s == "1").unwrap_or(false);
                if self.halted {
                    self.log(
                        ctx,
                        "[neutral_grid_futures] 续接: 上次已停机(halted=true) -> 本次不再交易"
                            .to_string(),
                    );
                }
                let msg = format!(
                    "[neutral_grid_futures] 续接上次状态: 中间价 {:.4}, 净仓 {:.6}, flag={}, \
                     成本锚 {:.4}, 已实现(成本法) {:.2}, 冻结 {} 次",
                    self.ref_price.unwrap_or(0.0),
                    self.net_qty,
                    self.flag,
                    self.anchor_cost,
                    self.realized_cost,
                    self.freeze_count
                );
                self.log(ctx, msg);
            }
        }

        let msg = format!(
            "[neutral_grid_futures] init pair={pair} quote={} 投资额(净名义上限)={:.2} 每格金额={:.2} \
             杠杆={:.1}(1~50, 默认 10) 主时钟={} ATR={}×{} 间距乘数={:.2} 间距下限={:.4} \
             min_notional={:.2} fee_side={:.4} liq_warn={:.2} 保证金模式={}",
            self.quote_asset.clone(),
            num(ctx, "invest_amount", 1000.0),
            num(ctx, "order_amount", 100.0),
            leverage,
            interval,
            atr_intv,
            num(ctx, "atr_period", 14.0).floor() as i64,
            num(ctx, "atr_mult", 1.5),
            num(ctx, "min_spacing_pct", 0.002),
            num(ctx, "min_notional", 5.0),
            num(ctx, "fee_side", 0.0005),
            num(ctx, "liq_warn_ratio", 0.1),
            if cfg_str(ctx, "margin_mode").is_empty() { "cross" } else { cfg_str(ctx, "margin_mode") },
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
        let ts_ms = ts * 1000;

        let price = match ctx.price(&pair).and_then(|d| d.to_f64()) {
            Some(p) if p > 0.0 => p,
            _ => return vec![],
        };
        self.last_price = price;

        // ATR → 基础间距 = max(atr_mult×ATR, 间距下限×价格); ATR 无效退化为下限间距。
        let atr_mult = num(ctx, "atr_mult", 1.5);
        let mut min_pct = num(ctx, "min_spacing_pct", 0.002);
        if min_pct < 0.0 {
            min_pct = 0.0;
        }
        let mut atr_intv = cfg_str(ctx, "atr_interval").to_string();
        if atr_intv.is_empty() {
            atr_intv = "1h".to_string();
        }
        let mut atr_period = num(ctx, "atr_period", 14.0).floor();
        if atr_period <= 0.0 {
            atr_period = 14.0;
        }
        let atr = self.atr_tf(ctx, &pair, &atr_intv, atr_period as usize);
        let atr_valid = matches!(atr, Some(a) if a > 0.0);
        if !atr_valid {
            self.skip_no_atr += 1;
        }
        let spacing_base = if atr_valid {
            (atr_mult * atr.unwrap()).max(min_pct * price)
        } else {
            min_pct * price
        };
        self.spacing_base = spacing_base;
        if spacing_base <= 0.0 {
            return vec![]; // ATR 未就绪且无下限: 无法定价, 下一 bar 再试
        }

        // 成本门槛 (启动硬校验一次): 生效间距必须 ≥ 4×单边费率×价格 (严格小于才停机)。
        if !self.cost_checked {
            self.cost_checked = true;
            let fee_side = num(ctx, "fee_side", 0.0005);
            let need = 4.0 * fee_side * price;
            if spacing_base < need {
                self.halted = true;
                self.fatal = 1.0;
                self.save_state();
                let msg = format!(
                    "[neutral_grid_futures] [FATAL] 成本门槛不满足 -> 停机: 生效间距={:.6} (={:.4}% 价格) \
                     必须 ≥ 4×fee_side×价格={:.6} (={:.4}%); atr_mult={:.2} ATR={:.6} 价格={:.4}",
                    spacing_base,
                    spacing_base / price * 100.0,
                    need,
                    need / price * 100.0,
                    atr_mult,
                    atr.unwrap_or(0.0),
                    price
                );
                self.log(ctx, msg);
                return vec![];
            }
            let msg = format!(
                "[neutral_grid_futures] 成本门槛通过(首次校验): 生效间距={:.6} ({:.4}% 价格) ≥ {:.4}%",
                spacing_base,
                spacing_base / price * 100.0,
                4.0 * fee_side * 100.0
            );
            self.log(ctx, msg);
        }

        // 爆仓价监控 (每决策 bar 更新): cross 下 pos_liq 恒 None → 自动静默。
        let long = self.pos_size(ctx, &pair, OrderSide::Buy);
        let short = self.pos_size(ctx, &pair, OrderSide::Sell);
        let mut min_dist: Option<f64> = None;
        for (side, sz) in [(OrderSide::Buy, long), (OrderSide::Sell, short)] {
            if sz > 0.0 {
                if let Some(liq) = self.pos_liq(ctx, &pair, side) {
                    if liq > 0.0 {
                        self.liq_price_final = liq;
                        let dist = (price - liq).abs() / price;
                        min_dist = Some(min_dist.map_or(dist, |m| m.min(dist)));
                        if self.liq_dist_min.is_none_or(|m| dist < m) {
                            self.liq_dist_min = Some(dist);
                            self.liq_dist_min_ts = Some(ts);
                            self.liq_dist_min_price = price;
                        }
                    }
                }
            }
        }
        let liq_ratio = num(ctx, "liq_warn_ratio", 0.1);
        if let Some(md) = min_dist {
            if md < liq_ratio && !self.liq_warned {
                self.liq_warned = true;
                let msg = format!(
                    "[neutral_grid_futures] [WARN] ⚠ 逼近爆仓价: 现价 {:.4} 爆仓价 {:.4} 距离 {:.2}% \
                     (< {:.2}%) —— 合约杠杆风险, 请注意减仓或追加保证金",
                    price, self.liq_price_final, md * 100.0, liq_ratio * 100.0
                );
                self.log(ctx, msg);
            } else if md >= liq_ratio * 1.5 {
                self.liq_warned = false; // 距离回升: 重置
            }
        } else {
            self.liq_warned = false;
        }

        // 启动: 首根 bar 用现价初始化中间价 (无 start_price, 不建仓)。
        if !self.built {
            self.ref_price = Some(price);
            self.built = true;
            self.need_rehang = true;
            self.last_fill_ts = Some(ts_ms);
            self.save_state();
            let msg = format!(
                "[neutral_grid_futures] 启动(不建仓): 中间价 := 现价 {:.4}, 上下各挂一格 (每格 {:.2} USDT 名义)",
                price,
                num(ctx, "order_amount", 100.0)
            );
            self.log(ctx, msg);
        }

        // 首次挂单前用引擎真实净仓对账 (实盘重启/停机期成交场景); 分叉时以引擎为真值。
        if !self.ledger_synced {
            self.ledger_synced = true;
            let eng = self.engine_net(ctx, &pair);
            if (eng - self.net_qty).abs() > 1e-9 {
                let order_amount = num(ctx, "order_amount", 100.0);
                let r = self.ref_price.unwrap_or(price);
                let msg = format!(
                    "[neutral_grid_futures] [WARN] 净仓对账: 状态 {:.8} vs 引擎 {:.8} -> 以引擎为真值 \
                     (停机期成交/手工干预), flag 按名义口径重导",
                    self.net_qty, eng
                );
                self.log(ctx, msg);
                self.net_qty = eng;
                self.anchor_cost = if eng > 0.0 {
                    self.pos_entry(ctx, &pair, OrderSide::Buy)
                } else if eng < 0.0 {
                    self.pos_entry(ctx, &pair, OrderSide::Sell)
                } else {
                    0.0
                };
                if order_amount > 0.0 && r > 0.0 {
                    // 与卖+1/买-1 计法同号: 净多 → flag 为负。
                    self.flag = (-(eng * r / order_amount)).round() as i64;
                }
                self.save_state();
            }
        }

        // 敞口峰值观测。
        let e = self.net_qty.abs() * price;
        if e > self.exposure_max {
            self.exposure_max = e;
        }

        // 停摆计数: 距上次成交每过一 bar +1, 成交清零; ≥1 天无成交 WARN (去重)。
        // 实盘 on_tick 由行情帧驱动 (可达每秒一次), 按主时钟周期对齐 bar key 差值补计;
        // 回测 bar 时间戳天然对齐、逐根到达, 差值恒 1, 行为逐位不变。
        let bar_key = ts / self.interval_secs.max(1);
        match self.stall_bar_key {
            Some(prev) if bar_key > prev => self.stall_bars += bar_key - prev,
            Some(_) => {}
            None => self.stall_bars += 1,
        }
        self.stall_bar_key = Some(bar_key);
        if let Some(lf) = self.last_fill_ts {
            if ts_ms - lf >= 86_400_000
                && self.stall_warned_at.is_none_or(|w| ts_ms - w >= 86_400_000)
            {
                self.stall_warned_at = Some(ts_ms);
                let msg = format!(
                    "[neutral_grid_futures] [WARN] 停摆 ≥1 天: 连续 {} 根 bar 无成交 \
                     (中间价 {:.4} 净仓 {:.6} 敞口 {:.2}, 冻结 {} 次{}) —— 趋势侧冻结为设计行为, 等待回调",
                    self.stall_bars,
                    self.ref_price.unwrap_or(0.0),
                    self.net_qty,
                    e,
                    self.freeze_count,
                    if self.freeze_active { " [冻结中]" } else { "" }
                );
                self.log(ctx, msg);
            }
        }

        if !self.need_rehang {
            return vec![]; // 两侧单未成交 → 中间价不变, 不重挂
        }
        self.do_rehang(ctx)
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        let px = fill.fill_price.to_f64().unwrap_or(self.ref_price.unwrap_or(0.0));
        let size = fill.fill_size.to_f64().unwrap_or(0.0);
        let fee = fill.fee.to_f64().unwrap_or(0.0);
        let pair = cfg_str(ctx, "pair").to_string();
        let now_ms = ctx.now_utc().map(|t| t.timestamp_millis());

        // 爆仓判定: one-way 组合强平 fill 的 client_order_id = "LIQ-{pair}"。
        // fill.side = 被平仓位方向 (Buy=多头被平)。引擎已清零持仓, 不能按网格腿记账,
        // 直接以引擎仓位为真值同步; 爆仓即停机, 之后不再产单。
        if fill.client_order_id.starts_with("LIQ-") {
            self.liq_count += 1;
            if fill.side == OrderSide::Buy {
                self.liq_pnl += size * (px - self.anchor_cost); // 多头被平: 按净仓成本锚
                self.buy_count += 1;
            } else {
                self.liq_pnl += size * (self.anchor_cost - px); // 空头被平
                self.sell_count += 1;
            }
            self.fill_count += 1;
            self.m_fee += fee;
            self.net_qty = self.engine_net(ctx, &pair);
            self.anchor_cost = 0.0;
            self.halted = true;
            self.fatal = 1.0;
            self.save_state();
            let msg = format!(
                "[neutral_grid_futures] [FATAL] 💥 爆仓 -> 停机: 强平成交 {:.6} @ {:.4} (费 {:.4}) | \
                 净仓(引擎) {:.6} | 运行期最近爆仓距离 {}(发生时价格 {:.4}) | \
                 已全撤在途挂单, 不再交易",
                size,
                px,
                fee,
                self.net_qty,
                self.liq_dist_min.map_or("N/A".to_string(), |d| format!("{:.2}%", d * 100.0)),
                self.liq_dist_min_price
            );
            self.log(ctx, msg);
            return vec![cancel_pending(&pair)];
        }

        // 期末清仓 (CLOSE-): 成本法记盈亏, 净仓/flag/成本锚清零重置, 不再重挂。
        if fill.client_order_id.starts_with("CLOSE-") {
            let was_long = match fill.position_side.as_deref() {
                Some("long") => true,
                Some("short") => false,
                _ => self.net_qty > 0.0,
            };
            self.close_pnl += if was_long {
                size * (px - self.anchor_cost)
            } else {
                size * (self.anchor_cost - px)
            };
            self.fill_count += 1;
            self.m_fee += fee;
            self.net_qty = 0.0;
            self.anchor_cost = 0.0;
            self.flag = 0;
            self.flag_max = 0;
            self.flag_min = 0;
            self.pending.clear();
            self.ref_price = Some(px);
            self.freeze_active = false;
            self.save_state();
            let msg = format!(
                "[neutral_grid_futures] 期末清仓成交 {:.6} @ {:.4} (费 {:.4}) -> 净仓/flag/栈 重置",
                size, px, fee
            );
            self.log(ctx, msg);
            return vec![];
        }

        if !self.built {
            return vec![];
        }

        // 普通网格成交: 净仓与成本锚推进, flag 计数, 中间价 := 成交价, 立即全撤重挂。
        self.cost_apply(fill.side, size, px);
        self.m_fee += fee;
        if fill.side == OrderSide::Buy {
            self.buy_count += 1;
            self.flag -= 1;
        } else {
            self.sell_count += 1;
            self.flag += 1;
        }
        if self.flag > self.flag_max {
            self.flag_max = self.flag;
        }
        if self.flag < self.flag_min {
            self.flag_min = self.flag;
        }
        // 配对栈 (LIFO): 栈顶反向 → 弹出配对, 按 min(成交量, lot 量) 记配对盈亏;
        // lot 有剩回推栈顶, 成交有剩按成交价入栈。栈空或同向 → 入栈。
        match self.pending.back().copied() {
            Some(t) if t.side != fill.side => {
                self.pending.pop_back();
                let paired = size.min(t.qty);
                let dir = if fill.side == OrderSide::Buy { -1.0 } else { 1.0 };
                let pnl = dir * (px - t.price) * paired;
                self.pair_count += 1;
                self.pair_pnl += pnl;
                if pnl < 0.0 {
                    self.pair_loss_count += 1;
                }
                if t.qty - paired > 1e-12 {
                    self.pending.push_back(GridLot { qty: t.qty - paired, ..t });
                }
                if size - paired > 1e-12 {
                    self.pending.push_back(GridLot {
                        side: fill.side,
                        qty: size - paired,
                        price: px,
                        ts: now_ms.unwrap_or(0),
                    });
                }
            }
            _ => {
                self.pending.push_back(GridLot {
                    side: fill.side,
                    qty: size,
                    price: px,
                    ts: now_ms.unwrap_or(0),
                });
            }
        }
        if self.pending.len() as i64 > self.stack_depth_max {
            self.stack_depth_max = self.pending.len() as i64;
        }
        self.fill_count += 1;
        self.ref_price = Some(px);
        self.stall_bars = 0;
        self.stall_bar_key = None;
        self.last_fill_ts = now_ms;
        self.stall_warned_at = None;
        self.need_rehang = true;
        self.save_state();
        let msg = format!(
            "[FILL] #{} {} size={:.6} px={:.4} notional={:.2} 费={:.4} | flag={} 栈={} 净仓={:.6} \
             成本锚={:.4} 敞口={:.2} 中间价(新)={:.4} 已实现(成本法)={:.4}",
            self.fill_count,
            fill.side,
            size,
            px,
            size * px,
            fee,
            self.flag,
            self.pending.len(),
            self.net_qty,
            self.anchor_cost,
            self.net_qty.abs() * px,
            px,
            self.realized_cost
        );
        self.log(ctx, msg);
        // 网格成交立即全撤重挂 (事件模型); halted 后仍记账但不再产出订单。
        if self.halted {
            return vec![];
        }
        self.do_rehang(ctx)
    }

    /// 拒单回传: rejected → 重挂防停摆 (cancelled 是策略主动撤单的正常回传, 不处理)。
    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if upd.status == OrderStatus::Rejected {
            self.need_rehang = true;
            let msg = format!(
                "[neutral_grid_futures] 挂单被拒: pair={} filled={:.6} remaining={:.6} → 重挂",
                upd.pair,
                upd.filled_size.to_f64().unwrap_or(0.0),
                upd.remaining_size.to_f64().unwrap_or(0.0)
            );
            self.log(ctx, msg);
        }
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let pair = cfg_str(ctx, "pair").to_string();
        let eng_net = self.engine_net(ctx, &pair);
        let eq = self.equity(ctx, &pair);
        let cash_final = f64_of(ctx.balance(&self.quote_asset));

        // 账本核对: net_qty vs 引擎净仓, 误差必须为 0 (差 > 1e-6 → WARN)。
        let d_pos = self.net_qty - eng_net;
        if d_pos.abs() > 1e-6 {
            let msg = format!(
                "[neutral_grid_futures] [WARN] 净仓分叉: 自维护 {:.8} vs 引擎 {:.8} (差 {:.8})",
                self.net_qty, eng_net, d_pos
            );
            self.log(ctx, msg);
        }

        // 资金费分解 (残差法): 现金变化 − 引擎已实现 + 引擎费用 = 资金费/其他账户级调整。
        let realized_engine = ctx.pnl().realized_pnl().to_f64().unwrap_or(0.0);
        let fees_engine = ctx.pnl().total_fees().to_f64().unwrap_or(0.0);
        let funding_est = cash_final - self.cash0 - realized_engine + fees_engine;
        let unrealized = self.net_qty * (self.last_price - self.anchor_cost);

        let msg = format!(
            "[neutral_grid_futures] 停机(**不清仓**): 成交 {}(买 {} 卖 {}) / 重挂 {} / 冻结 {} 次({}) / \
             跳过(ATR未就绪 {}, 小名义 {}) / flag={}(峰值 +{}/{}) / 爆仓 {} 次(损失 {:.2}, 最近距离 {}) / \
             {} / 中间价 {} / 期末净仓 {:.6}(敞口峰值 {:.2}) 权益 {:.2} / \
             已实现(成本法) {:.2} 未实现 {:.2} 费 {:.4} 资金费(残差) {:.4} / 净仓差 {:.8}",
            self.fill_count,
            self.buy_count,
            self.sell_count,
            self.rehang_count,
            self.freeze_count,
            if self.freeze_side.is_empty() { "-" } else { &self.freeze_side },
            self.skip_no_atr,
            self.skip_notional,
            self.flag,
            self.flag_max,
            self.flag_min,
            self.liq_count,
            self.liq_pnl,
            self.liq_dist_min.map_or("N/A".to_string(), |d| format!("{:.2}%", d * 100.0)),
            if self.halted { "已停机(成本门槛/参数/爆仓)" } else { "正常运行" },
            self.ref_price.map_or("nil".to_string(), |b| format!("{b:.4}")),
            eng_net,
            self.exposure_max,
            eq,
            self.realized_cost,
            unrealized,
            self.m_fee,
            funding_est,
            d_pos
        );
        self.log(ctx, msg);

        // stat_* 导出 (报告"策略统计"区块)
        self.state_set("stat_invest_amount", format!("{:.2}", num(ctx, "invest_amount", 1000.0)));
        self.state_set("stat_order_amount", format!("{:.2}", num(ctx, "order_amount", 100.0)));
        self.state_set("stat_eff_leverage", format!("{:.1}", num(ctx, "leverage", 10.0)));
        self.state_set("stat_eff_atr_interval", cfg_str(ctx, "atr_interval").to_string());
        self.state_set(
            "stat_eff_atr_period",
            format!("{}", num(ctx, "atr_period", 14.0).floor() as i64),
        );
        self.state_set("stat_eff_atr_mult", format!("{:.4}", num(ctx, "atr_mult", 1.5)));
        self.state_set(
            "stat_eff_min_spacing_pct",
            format!("{:.4}", num(ctx, "min_spacing_pct", 0.002)),
        );
        self.state_set("stat_eff_min_notional", format!("{:.2}", num(ctx, "min_notional", 5.0)));
        self.state_set("stat_eff_fee_side", format!("{:.4}", num(ctx, "fee_side", 0.0005)));
        self.state_set("stat_fill_count", format!("{}", self.fill_count));
        self.state_set("stat_buy_count", format!("{}", self.buy_count));
        self.state_set("stat_sell_count", format!("{}", self.sell_count));
        self.state_set("stat_rehang_count", format!("{}", self.rehang_count));
        self.state_set("stat_skip_no_atr", format!("{}", self.skip_no_atr));
        self.state_set("stat_skip_notional", format!("{}", self.skip_notional));
        self.state_set("stat_stall_bars", format!("{}", self.stall_bars));
        self.state_set("stat_freeze_count", format!("{}", self.freeze_count));
        self.state_set("stat_freeze_side", self.freeze_side.clone());
        self.state_set("stat_flag", format!("{}", self.flag));
        self.state_set("stat_flag_max", format!("{}", self.flag_max));
        self.state_set("stat_flag_min", format!("{}", self.flag_min));
        self.state_set("stat_pair_count", format!("{}", self.pair_count));
        self.state_set("stat_pair_pnl", format!("{:.4}", self.pair_pnl));
        self.state_set("stat_pair_loss_count", format!("{}", self.pair_loss_count));
        self.state_set("stat_stack_len", format!("{}", self.pending.len()));
        self.state_set("stat_stack_depth_max", format!("{}", self.stack_depth_max));
        self.state_set(
            "stat_ref_price",
            self.ref_price.map_or(String::new(), |b| format!("{b:.6}")),
        );
        self.state_set("stat_final_price", format!("{:.6}", self.last_price));
        self.state_set("stat_net_pos_final", format!("{:.8}", eng_net));
        self.state_set("stat_exposure_max", format!("{:.2}", self.exposure_max));
        self.state_set("stat_anchor_cost", format!("{:.6}", self.anchor_cost));
        self.state_set("stat_anchor_qty", format!("{:.8}", self.net_qty.abs()));
        self.state_set(
            "stat_anchor_flag",
            format!(
                "{}",
                if self.net_qty > 0.0 {
                    1
                } else if self.net_qty < 0.0 {
                    -1
                } else {
                    0
                }
            ),
        );
        self.state_set("stat_realized_cost", format!("{:.4}", self.realized_cost));
        self.state_set("stat_realized_engine", format!("{:.4}", realized_engine));
        self.state_set("stat_unrealized", format!("{:.4}", unrealized));
        self.state_set("stat_fee_total", format!("{:.4}", self.m_fee));
        self.state_set("stat_close_pnl", format!("{:.4}", self.close_pnl));
        self.state_set("stat_funding_est", format!("{:.4}", funding_est));
        self.state_set("stat_cash_final", format!("{:.2}", cash_final));
        self.state_set("stat_equity_final", format!("{:.2}", eq));
        self.state_set("stat_ledger_diff_pos", format!("{:.8}", d_pos));
        self.state_set("stat_liq_price_final", format!("{:.6}", self.liq_price_final));
        self.state_set(
            "stat_liq_dist_min",
            self.liq_dist_min.map_or(String::new(), |d| format!("{:.6}", d * 100.0)),
        );
        self.state_set(
            "stat_liq_dist_min_ts",
            self.liq_dist_min_ts.map_or(String::new(), |t| format!("{t}")),
        );
        self.state_set("stat_liq_dist_min_price", format!("{:.6}", self.liq_dist_min_price));
        self.state_set("stat_liq_count", format!("{}", self.liq_count));
        self.state_set("stat_liq_pnl", format!("{:.4}", self.liq_pnl));
        self.state_set("stat_halted", if self.halted { "1" } else { "0" }.to_string());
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
    Ok(Box::<NeutralGridFutures>::default())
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

/// 清单 (币安式固定金额双向中性网格)。
pub fn manifest() -> StrategyManifest {
    StrategyManifest {
        id: "neutral_grid_futures".into(),
        name: "合约中性网格".into(),
        name_en: Some("Neutral Grid (Futures)".into()),
        market: "futures".into(),
        summary: "USDT-M 合约单向持仓(可多可空)币安式固定金额双向网格: 启动不建仓, 现价上下各挂一格(每格=固定 USDT 名义); 成交后成交价即新中间价, 全撤重挂; 成交入栈, 反向腿按栈顶量配对挂单、成交即配对弹出, 一笔完成减仓, 防止仓位单方向积累; 净名义敞口达到投资额上限即冻结趋势侧并报警; 中间价按净仓位向中和方向偏移(默认每 1% 仓位 2.5% 间距、封顶一个间距)以快速减仓回补; 全仓清算".into(),
        summary_en: Some("USDT-M one-way (long or short) Binance-style fixed-amount neutral grid: starts flat, hangs one buy and one sell limit a spacing away from the current price (each order is a fixed USDT notional); every fill becomes the new mid price and both sides re-hang; fills stack LIFO and the opposite side re-hangs sized to the stack-top lot, so one fill both pairs (pops the stack) and reduces the position, preventing one-sided build-up; once net notional exposure reaches the investment cap the trend side freezes with an alert; the mid price shifts toward neutralization by a fraction of the spacing per 1% net position (default 2.5%, capped at one spacing) so the position de-risks quickly; cross liquidation".into()),
        description: Some(r##"合约版中性网格(one-way 单向持仓, 可多可空), 币安网格直觉: 杠杆 1~50 倍(默认 10),
启动不建仓: 以当前价为中间价, 下方一个间距挂买单、上方挂卖单, 每笔数量 = 每格交易金额 / 挂单价
(USDT 名义, 买卖统一)。任一成交后成交价成为新中间价, 全撤重挂两侧。
成交入配对栈(LIFO): 同向成交直接入栈。栈非空时, 与栈顶反向的那条腿挂单直接按栈顶 lot
的量下单 —— 净多积累(栈顶是买单)卖单挂该笔买入的币数, 净空积累(栈顶是卖单)买单挂该笔
卖出的 USDT 额/挂单价。成交即弹出栈顶完成配对, 一笔成交同时收割与减仓, 配对盈亏
(卖价−买价)×配对量如实记录(亏损配对也正常), 用网格防止仓位单方向积累, 保持中性。

间距 = max(atr_mult × ATR(atr_interval, atr_period), 最小间距下限 × 价格), 随波动自适应,
下限防低波动期被手续费磨损; 成本门槛自检: 生效间距 < 4×单边费率×价格时 FATAL 停机。

中间价偏移: 两条挂单腿按净仓位向中和方向整体平移 —— 偏移 = −clamp(仓位%×mid_shift_per_pos, ±100%)×间距,
仓位 = 净名义/投资额(买正卖负, 与冻结闸门同口径; 默认每 1% 仓位偏移 2.5% 间距, |仓位|≥40%≈10 格
饱和为一个间距; 设 0 禁用)。净多后卖腿贴回成本快速减仓、净空后买腿贴回卖价快速回补; 代价是趋势中
收割毛利被压缩。中间价锚点(ref)仍恒等于成交价, 偏移只作用于挂单价。

投资额 = 净名义敞口上限(已含杠杆语义, 非保证金预算): 当 |净仓|×中间价 + 每格金额 > 投资额时,
趋势侧(加重净敞口的一侧)不再挂单并报警(stat_freeze_count/stat_freeze_side), 另一侧照常;
敞口回落自动解冻。单边急涨/急跌达到上限后网格会停摆(只报警不追单), 这是投资额封顶的设计行为。
保证金占用 ≈ 敞口/杠杆, 10x 下 1 万投资额最多压 1000 保证金。

爆仓价实时监控(距爆仓 < 阈值告警, 只提示不动作), 运行期记录最近爆仓距离(stat_liq_dist_min);
真发生爆仓(引擎 LIQ- 强平成交)即停机不再交易, 损失单列 stat_liq_pnl。已实现/未实现盈亏用
成本法(锚定净仓加权均价), 与引擎先平后开口径并列导出。断点续接持久化中间价/净仓/flag/成本锚/配对栈。
统计导出 stat_flag/stat_flag_max/stat_flag_min/
stat_pair_count(配对次数)/stat_pair_pnl(配对盈亏)/stat_pair_loss_count(亏损配对次数)/
stat_stack_len(期末栈深)/stat_stack_depth_max/stat_freeze_count/stat_exposure_max/
stat_net_pos_final/stat_ledger_diff_pos(账本核对, 应为 0)。

⚠ 合约有杠杆: 默认全仓(cross)清算 —— 净敞口受投资额封顶, 多空方向盈亏互抵;
逐仓(--param margin_mode=isolated)两腿独立清算。请关注 stat_liq_dist_min 与 stat_exposure_max。
注意: cross 下单侧爆仓价无定义(pos_liq 显示 "-", 策略侧告警通道自动静默), 引擎按组合权益判定强平。"##.into()),
        description_en: Some(r##"Futures neutral grid (one-way position, long or short), Binance-style: leverage 1-50 (default 10). It starts flat: the current price is the mid price, one buy limit hangs one spacing below and one sell limit one spacing above, each sized as a fixed USDT notional (order_amount / price) - identical for both sides. Every fill becomes the new mid price and both sides re-hang. Fills stack LIFO: a same-direction fill is pushed. While the stack is non-empty, the leg opposite to the stack top is re-hung sized to that lot: with long build-up (top is a buy lot) the sell order carries the lot's coin size, with short build-up (top is a sell lot) the buy order carries the lot's USDT notional divided by the limit price. That single fill pops the stack top and pairs it - one trade both harvests and de-risks, and the pair PnL (including losing pairs) is recorded honestly, so the grid keeps the position neutral.

Spacing = max(atr_mult x ATR, a minimum floor x price), so it adapts to volatility; the floor guards against fee churn in dead volatility, and a one-time cost check halts the strategy when the effective spacing is below 4x the one-side fee.

Mid-price shift: both legs translate toward neutralization by clamp(position% x mid_shift_per_pos, ±100%) of the spacing, where position = net notional / investment (+long/−short, the same measure as the freeze gate). With the default 2.5% per 1%, |position| >= 40% (~10 grids) saturates at one spacing; 0 disables. After net longs the sell leg comes back toward cost to de-risk quickly (symmetric after shorts); the trade-off is compressed harvest margin in trends. The mid anchor itself still equals the last fill price - only the order prices shift.

The investment cap is a NET NOTIONAL exposure ceiling (leverage already folded in, not a margin budget): once |net| x mid + one grid amount exceeds it, the trend side stops hanging orders and fires an alert (freeze count/side), while the other side continues; the freeze lifts when exposure falls back. After a one-way move hits the cap the grid goes idle by design - alert only, no chasing. Margin used is roughly exposure / leverage: 10k cap at 10x pins about 1k of margin.

Liquidation price is monitored (advisory warning below a threshold; the closest-ever distance is recorded), and a real liquidation halts the strategy for good with the loss reported separately. Realized/unrealized PnL uses a cost-basis anchor (weighted average cost of the net position), exported alongside the engine's close-first-then-open figures. State persists the mid price, net position, flag and cost anchor for crash-resume.

Warning: leveraged trading. Default cross liquidation - net exposure is capped by the investment ceiling and long/short PnL offset; isolated mode (switch via parameter) settles the two legs independently. Watch the liquidation-distance and max-exposure stats. Under cross a one-side liquidation price is undefined (shown as "-", its alert silenced); the engine judges forced closure by combined equity."##.into()),
        suitable: Some("震荡市双向收割、期望实际仓位保持中性(≈0)的合约网格交易者; 想要币安式固定金额网格直觉、用投资额硬封顶净敞口者".into()),
        unsuitable: Some("极低波动(间距低于成本门槛自动停机)、单边不回头的极端行情(触顶后网格停摆只报警)".into()),
        position_mode: Some("one-way".into()),
        default_leverage: Some(10.0),
        params: vec![
            p("pair", "合约对", "Contract Pair", ParamType::Str, "USDT-M 合约交易对(如 SOLUSDT)", "USDT-M perpetual pair (e.g. SOLUSDT)", None, true, "基础配置"),
            p("interval", "主时钟", "Primary Clock", ParamType::Str, "主时钟周期(回测建议 1m 数据提升撮合粒度)", "Main clock interval (1m recommended in backtests for finer matching)", Some(ConfigValue::String("1h".into())), false, "基础配置"),
            p("invest_amount", "投资额", "Investment Amount", ParamType::Float, "投资额 = 净名义敞口上限(USDT, 已含杠杆语义): |净仓|×中间价+每格金额超过该值时冻结趋势侧; 保证金占用≈敞口/杠杆", "Investment amount = net notional exposure ceiling in USDT (leverage already folded in): once |net| x mid + one grid amount exceeds it the trend side freezes; margin used is roughly exposure / leverage", Some(ConfigValue::Float(1000.0)), false, "资金与杠杆"),
            p("order_amount", "每格交易金额", "Per-Grid Amount", ParamType::Float, "每格交易金额(USDT 名义, 所有买卖单统一): 挂单量 = 该金额 / 挂单价", "Fixed USDT notional per grid order (same for buys and sells): size = amount / limit price", Some(ConfigValue::Float(100.0)), false, "资金与杠杆"),
            p("atr_mult", "ATR 乘数", "ATR Multiplier", ParamType::Float, "网格间距 = atr_mult × ATR", "Grid spacing scales with volatility (ATR)", Some(ConfigValue::Float(1.5)), false, "网格间距"),
            p("atr_interval", "ATR K 线周期", "ATR Candle Interval", ParamType::Str, "用哪根 K 线算 ATR(如 1h/4h/1d)", "Which candle interval ATR is computed on (e.g. 1h/4h/1d)", Some(ConfigValue::String("1h".into())), false, "网格间距"),
            p("atr_period", "ATR 周期", "ATR Period", ParamType::Int, "ATR 回看根数", "Number of candles ATR looks back over", Some(ConfigValue::Integer(14)), false, "网格间距"),
            p("min_spacing_pct", "最小间距(价格占比)", "Min Spacing (Price %)", ParamType::Float, "间距下限(占价格比例, 0.002 = 0.2% ≈ 4×合约费率; 负数 = 禁用下限); 生效间距 = max(atr_mult×ATR, 该下限×价格), 防 ATR 过窄被手续费磨损", "Spacing floor as a share of price (0.002 = 0.2%, about 4x the futures fee; negative disables it); guards against fee churn when volatility is too low", Some(ConfigValue::Float(0.002)), false, "网格间距"),
            p("mid_shift_per_pos", "中间价偏移/仓位", "Mid Shift per Position", ParamType::Float, "每 1% 净仓位(净名义/投资额, 买正卖负)中间价向中和方向偏移的间距比例 (0.025=2.5%, |仓位|≥40%≈10 格封顶一个间距; 0=禁用)。净多后卖腿贴回成本快速减仓、净空后买腿贴回卖价快速回补; 代价是趋势中收割毛利被压缩", "Share of grid spacing the mid price shifts toward neutralization per 1% net position (net notional / investment, +long/−short). 0.025 = 2.5%, saturating at one spacing when |position| >= 40% (~10 grids); 0 disables. After net longs the sell leg comes back toward cost to de-risk quickly (symmetric for shorts); the trade-off is compressed harvest margin in trends", Some(ConfigValue::Float(0.025)), false, "网格间距"),
            p("liq_warn_ratio", "爆仓价告警阈值", "Liquidation Warning Threshold", ParamType::Float, "小数(0.1=10%); 任一方向仓距爆仓价 < 该比例打 WARN(只告警不动作)。与引擎的 liq_warn_pct(百分点)是两条通道", "Fraction (0.1 = 10%); warns when either direction's distance to its liquidation price drops below it (advisory only). A separate channel from the engine-level liquidation warning", Some(ConfigValue::Float(0.1)), false, "风控"),
        ],
        backtest: Some(ricow_strategy::BacktestToml {
            margin_mode: Some("cross".into()),
            leverage: Some(10.0),
            max_leverage: Some(50.0),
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

    /// 主时钟周期 → 秒: 支持集合换算正确, 未知/空回退 3600。
    #[test]
    fn test_interval_secs() {
        assert_eq!(interval_secs("1m"), 60);
        assert_eq!(interval_secs("5m"), 300);
        assert_eq!(interval_secs("15m"), 900);
        assert_eq!(interval_secs("1h"), 3600);
        assert_eq!(interval_secs("4h"), 14_400);
        assert_eq!(interval_secs("1d"), 86_400);
        assert_eq!(interval_secs(""), 3600);
        assert_eq!(interval_secs("7m"), 3600);
    }

    fn test_config(params: &[(&str, ConfigValue)]) -> StrategyConfig {
        let mut map = HashMap::new();
        map.insert("pair".to_string(), ConfigValue::String("TESTUSDT".into()));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "neutral_grid_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "one-way".into(),
            backtest: Some(ricow_strategy::BacktestToml {
                margin_mode: Some("cross".into()),
                leverage: Some(10.0),
                max_leverage: Some(50.0),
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

    /// ② 冻结闸门: 名义口径判定 + 事件去重计数 + 解冻后可再触发。
    #[test]
    fn test_freeze_gate() {
        // 净多 10 @100 = 敞口 1000, +每格 100 > 投资额 1000 → 冻结买腿
        assert_eq!(frozen_leg(10.0, 100.0, 100.0, 1000.0), Some(OrderSide::Buy));
        // 净多 9 → 900 + 100 ≤ 1000 → 不冻结
        assert_eq!(frozen_leg(9.0, 100.0, 100.0, 1000.0), None);
        // 净空对称冻结卖腿
        assert_eq!(frozen_leg(-10.0, 100.0, 100.0, 1000.0), Some(OrderSide::Sell));
        // 净仓为 0 / 参数无效 → 不冻结
        assert_eq!(frozen_leg(0.0, 100.0, 100.0, 1000.0), None);
        assert_eq!(frozen_leg(10.0, 100.0, 100.0, 0.0), None);

        // 事件去重: 同一冻结事件只计一次, 解冻后可再触发
        let mut s = NeutralGridFutures::default();
        assert!(s.update_freeze(Some(OrderSide::Buy)), "首次冻结触发");
        assert_eq!(s.freeze_count, 1);
        assert!(!s.update_freeze(Some(OrderSide::Buy)), "持续冻结去重不重复计");
        assert_eq!(s.freeze_count, 1);
        assert!(!s.update_freeze(None), "解冻不计数");
        assert!(!s.freeze_active);
        assert!(s.update_freeze(Some(OrderSide::Sell)), "解冻后再冻结 = 新事件");
        assert_eq!(s.freeze_count, 2);
        assert_eq!(s.freeze_side, "卖");
    }

    /// ③ 网格行走 (合成 K 线): 先跌后涨, 买卖都有成交, ref 跟随成交价, 净仓与引擎逐分一致。
    #[test]
    fn test_grid_walk_matches_engine() {
        let mut klines = Vec::new();
        // 预热段 30 根: 围绕 100 微幅震荡 (ATR 就绪)。
        for i in 0..30i64 {
            let c = if i % 2 == 0 { 100.0 } else { 99.6 };
            klines.push(bar(i, c, c - 0.5, c + 0.5, c));
        }
        // 下跌段: 每根低 1.5, 触发买腿成交。
        for (j, i) in (30..50i64).enumerate() {
            let c = 100.0 - 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.75, c - 0.75, c + 1.0, c));
        }
        // 上涨段: 每根高 1.5, 触发卖腿成交。
        for (j, i) in (50..70i64).enumerate() {
            let c = 70.0 + 1.5 * (j as i64 + 1) as f64;
            klines.push(bar(i, c - 0.75, c - 1.0, c + 0.75, c));
        }

        let cfg = test_config(&[
            ("invest_amount", ConfigValue::Float(1000.0)),
            ("order_amount", ConfigValue::Float(100.0)),
        ]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut strategy = NeutralGridFutures::default();
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        let buys: i64 = stat(&report, "stat_buy_count").parse().unwrap();
        let sells: i64 = stat(&report, "stat_sell_count").parse().unwrap();
        assert!(buys >= 3, "下跌段应有多笔买成交, got {buys}");
        assert!(sells >= 3, "上涨段应有多笔卖成交, got {sells}");

        // 账本核对: 自维护 net_qty 与引擎净仓逐分一致 (误差 = 0)。
        let diff: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(diff.abs() < 1e-6, "账本核对误差应≈0, got {diff}");

        // 引擎口径净仓 = Σ普通成交(买+/卖−), 与 net_qty 一致。
        let eng_net: f64 = report
            .fills
            .iter()
            .filter(|f| {
                !f.client_order_id.starts_with("LIQ-") && !f.client_order_id.starts_with("CLOSE-")
            })
            .map(|f| {
                let s = f.fill_size.to_f64().unwrap();
                if f.side == OrderSide::Buy {
                    s
                } else {
                    -s
                }
            })
            .sum();
        let net_final: f64 = stat(&report, "stat_net_pos_final").parse().unwrap();
        assert!((eng_net - net_final).abs() < 1e-6, "net_qty {net_final} vs 引擎 Σfill {eng_net}");

        // ref 跟随末笔网格成交价 (末笔成交后不再变动)。
        let last_fill_px = report
            .fills
            .iter()
            .filter(|f| {
                !f.client_order_id.starts_with("LIQ-") && !f.client_order_id.starts_with("CLOSE-")
            })
            .map(|f| f.fill_price.to_f64().unwrap())
            .next_back()
            .expect("应有成交");
        let ref_px: f64 = stat(&report, "stat_ref_price").parse().unwrap();
        assert!((ref_px - last_fill_px).abs() < 1e-6, "ref {ref_px} 应=末笔成交价 {last_fill_px}");
        assert_eq!(stat(&report, "stat_halted"), "0");

        // 配对栈: 先跌后涨必有反向配对弹出; 每笔成交都是网格成交 (无补单)。
        let pairs: i64 = stat(&report, "stat_pair_count").parse().unwrap();
        assert!(pairs >= 3, "应有配对成交, got {pairs}");
        assert_eq!(
            buys + sells,
            report
                .fills
                .iter()
                .filter(|f| !f.client_order_id.starts_with("LIQ-")
                    && !f.client_order_id.starts_with("CLOSE-"))
                .count() as i64,
            "网格腿计数应与引擎成交一致"
        );
        // 配对腿按栈顶量下单 → 卖出量不再受每格金额约束, 上涨段应出现大笔卖出。
        let max_sell = report
            .fills
            .iter()
            .filter(|f| f.side == OrderSide::Sell && !f.client_order_id.starts_with("LIQ-"))
            .map(|f| f.fill_size.to_f64().unwrap() * f.fill_price.to_f64().unwrap())
            .fold(0.0_f64, f64::max);
        assert!(max_sell > 100.0, "配对卖腿名义应可超过每格金额, got {max_sell}");
    }

    /// 配对腿挂单量: 反向栈顶 lot 决定挂单量 (卖配买 lot 挂币数, 买配卖 lot 挂同 USDT 额),
    /// 同向/栈空/非法价 → None 用普通网格量。
    #[test]
    fn test_pair_qty_sizing() {
        let sell_lot = GridLot { side: OrderSide::Sell, qty: 2.0, price: 100.0, ts: 0 };
        let buy_lot = GridLot { side: OrderSide::Buy, qty: 2.0, price: 100.0, ts: 0 };
        // 买腿配卖 lot: 同 USDT 额 200 → 挂单价 110 时 q=200/110。
        let q = pair_qty(Some(sell_lot), OrderSide::Buy, 110.0).unwrap();
        assert!((q - 200.0 / 110.0).abs() < 1e-12);
        // 卖腿配买 lot: 直接挂币数 2.0。
        assert_eq!(pair_qty(Some(buy_lot), OrderSide::Sell, 90.0), Some(2.0));
        // 同向 (积累腿) → None。
        assert_eq!(pair_qty(Some(buy_lot), OrderSide::Buy, 90.0), None);
        assert_eq!(pair_qty(Some(sell_lot), OrderSide::Sell, 90.0), None);
        // 栈空 / 非法价 → None。
        assert_eq!(pair_qty(None, OrderSide::Sell, 90.0), None);
        assert_eq!(pair_qty(Some(sell_lot), OrderSide::Buy, 0.0), None);
    }

    /// 仓位中间价偏移 (快速中和): 每 1% 仓位 2.5% 间距, 净多下移/净空上移, ±40% 饱和, step=0 禁用。
    #[test]
    fn test_mid_shift() {
        assert_eq!(mid_shift(0.0, 0.025, 2.0), 0.0);
        assert!((mid_shift(0.01, 0.025, 2.0) + 0.05).abs() < 1e-12, "净多1% 下移 2.5%×2=0.05");
        assert!((mid_shift(-0.01, 0.025, 2.0) - 0.05).abs() < 1e-12, "净空对称上移");
        assert!((mid_shift(0.40, 0.025, 2.0) + 2.0).abs() < 1e-12, "40% 恰饱和");
        assert!((mid_shift(0.90, 0.025, 2.0) + 2.0).abs() < 1e-12, "正向封顶");
        assert!((mid_shift(-0.90, 0.025, 2.0) - 2.0).abs() < 1e-12, "负向封顶");
        assert_eq!(mid_shift(0.2, 0.0, 2.0), 0.0, "step=0 禁用");
    }

    /// ④ 爆仓停机: LIQ- 强平 → halted、不再产单、净仓以引擎为真值。
    #[test]
    fn test_liquidation_halts() {
        let mut klines = Vec::new();
        for i in 0..30i64 {
            let c = if i % 2 == 0 { 100.0 } else { 99.6 };
            klines.push(bar(i, c, c - 0.5, c + 0.5, c));
        }
        // 单边急跌: 买腿连续成交堆净多, 低杠杆权益击穿触发组合强平。
        for (j, i) in (30..70i64).enumerate() {
            let c = 100.0 - 1.0 * (j as i64 + 1) as f64;
            klines.push(bar(i, c + 0.5, c - 0.5, c + 0.8, c));
        }

        let cfg = test_config(&[
            ("invest_amount", ConfigValue::Float(1000.0)),
            ("order_amount", ConfigValue::Float(50.0)),
        ]);
        // 小权益 + 50x: 净多敞口 ~900 名义时跌到 ~82 附近权益击穿全仓清算。
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(100), locked: Decimal::ZERO };
        let mut strategy = NeutralGridFutures { ..Default::default() };
        // 50x 杠杆声明 (覆盖 test_config 的 10x)。
        let mut cfg = cfg;
        cfg.backtest.as_mut().unwrap().leverage = Some(50.0);
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut strategy, false);

        assert_eq!(stat(&report, "stat_halted"), "1", "爆仓后应停机");
        let liq: i64 = stat(&report, "stat_liq_count").parse().unwrap();
        assert!(liq >= 1, "应记录强平事件, got {liq}");
        // 停机后不再产单: 强平之后无普通成交。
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
        // 账本闭合: 净仓与引擎一致 (强平后应为 0)。
        let diff: f64 = stat(&report, "stat_ledger_diff_pos").parse().unwrap();
        assert!(diff.abs() < 1e-6, "爆仓后账本误差应≈0, got {diff}");
    }

    /// ⑤ 状态 round-trip: snapshot → restore → on_init 后核心状态一致且置重挂。
    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_state_roundtrip() {
        let mut s = NeutralGridFutures::default();
        s.built = true;
        s.ref_price = Some(87.5);
        s.net_qty = 3.25;
        s.flag = -2;
        s.anchor_cost = 91.0;
        s.realized_cost = 1.5;
        s.m_fee = 0.42;
        s.fill_count = 7;
        s.buy_count = 5;
        s.sell_count = 2;
        s.rehang_count = 8;
        s.freeze_count = 1;
        s.freeze_side = "买".into();
        s.freeze_active = true;
        s.pending.push_back(GridLot { side: OrderSide::Buy, qty: 2.5, price: 88.0, ts: 1000 });
        s.pending.push_back(GridLot { side: OrderSide::Buy, qty: 2.4, price: 90.0, ts: 2000 });
        s.pair_count = 3;
        s.pair_pnl = 12.5;
        s.pair_loss_count = 1;
        s.stack_depth_max = 4;
        s.save_state();
        let snap = s.state_snapshot();

        let mut s2 = NeutralGridFutures::default();
        s2.state_restore(snap);
        let cfg = test_config(&[]);
        let balance =
            Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
        let mut ctx = BacktestContext::new(cfg, balance);
        s2.on_init(&mut ctx);

        assert_eq!(s2.ref_price, Some(87.5));
        assert!((s2.net_qty - 3.25).abs() < 1e-9);
        assert_eq!(s2.flag, -2);
        assert!((s2.anchor_cost - 91.0).abs() < 1e-9);
        assert!((s2.realized_cost - 1.5).abs() < 1e-9);
        assert_eq!((s2.fill_count, s2.buy_count, s2.sell_count, s2.rehang_count), (7, 5, 2, 8));
        assert_eq!(s2.freeze_count, 1);
        assert!(s2.freeze_active);
        assert_eq!(s2.pending.len(), 2, "配对栈应逐笔恢复");
        assert!(
            (s2.pending[1].qty - 2.4).abs() < 1e-9 && (s2.pending[1].price - 90.0).abs() < 1e-9
        );
        assert_eq!((s2.pair_count, s2.pair_loss_count, s2.stack_depth_max), (3, 1, 4));
        assert!((s2.pair_pnl - 12.5).abs() < 1e-9);
        assert!(s2.built);
        assert!(s2.need_rehang, "续接后必须重挂");
        assert!(!s2.halted);
    }

    /// 成本法推进: 部分减仓记已实现、同向加仓加权均价、反手重置成本。
    #[test]
    fn test_cost_apply_cost_basis() {
        let mut s = NeutralGridFutures::default();
        s.cost_apply(OrderSide::Buy, 5.0, 100.0); // 开多 5@100
        assert!((s.net_qty - 5.0).abs() < 1e-12 && (s.anchor_cost - 100.0).abs() < 1e-12);
        s.cost_apply(OrderSide::Buy, 5.0, 120.0); // 加仓 → 均价 110
        assert!((s.anchor_cost - 110.0).abs() < 1e-12 && (s.net_qty - 10.0).abs() < 1e-12);
        s.cost_apply(OrderSide::Sell, 4.0, 130.0); // 部分减仓: 已实现 4×(130−110)=80, 均价保持
        assert!((s.realized_cost - 80.0).abs() < 1e-9);
        assert!((s.anchor_cost - 110.0).abs() < 1e-12 && (s.net_qty - 6.0).abs() < 1e-12);
        s.cost_apply(OrderSide::Sell, 10.0, 90.0); // 反手: 平多 6 记 6×(90−110)=−120, 余 4 空成本 90
        assert!((s.realized_cost + 40.0).abs() < 1e-9);
        assert!((s.net_qty + 4.0).abs() < 1e-12 && (s.anchor_cost - 90.0).abs() < 1e-12);
        s.cost_apply(OrderSide::Buy, 4.0, 90.0); // 平空归零: 已实现 +4×(90−90)=0, 成本清零
        assert!(s.net_qty.abs() < 1e-12 && s.anchor_cost == 0.0);
    }

    /// ⑥ manifest 一致性: 参数键/分组/默认值/双语/[backtest] 声明。
    #[test]
    fn test_manifest_params() {
        let m = manifest();
        assert_eq!(m.id, "neutral_grid_futures");
        assert_eq!(m.market, "futures");
        let keys: Vec<&str> = m.params.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "pair",
                "interval",
                "invest_amount",
                "order_amount",
                "atr_mult",
                "atr_interval",
                "atr_period",
                "min_spacing_pct",
                "mid_shift_per_pos",
                "liq_warn_ratio"
            ]
        );
        // 仅 pair 必填 (start_price 已删除)。
        assert!(m.params.iter().filter(|x| x.required).all(|x| x.key == "pair"));
        // 分组按计划表。
        let group = |k: &str| {
            m.params.iter().find(|x| x.key == k).and_then(|x| x.group.clone()).unwrap_or_default()
        };
        assert_eq!(group("interval"), "基础配置");
        assert_eq!(group("invest_amount"), "资金与杠杆");
        assert_eq!(group("order_amount"), "资金与杠杆");
        assert_eq!(group("atr_mult"), "网格间距");
        assert_eq!(group("mid_shift_per_pos"), "网格间距");
        assert_eq!(group("liq_warn_ratio"), "风控");
        // 默认值与代码兜底一致。
        let default_f = |k: &str| {
            m.params
                .iter()
                .find(|x| x.key == k)
                .and_then(|x| x.default.as_ref())
                .and_then(|v| v.as_f64())
        };
        assert_eq!(default_f("invest_amount"), Some(1000.0));
        assert_eq!(default_f("order_amount"), Some(100.0));
        assert_eq!(default_f("atr_mult"), Some(1.5));
        assert_eq!(default_f("min_spacing_pct"), Some(0.002));
        assert_eq!(default_f("mid_shift_per_pos"), Some(0.025));
        // 双语齐备。
        assert!(m.name_en.is_some() && m.summary_en.is_some());
        assert!(m.description.is_some() && m.description_en.is_some());
        assert!(m.params.iter().all(|x| x.name_en.is_some() && x.desc_en.is_some()));
        // 回测声明。
        assert_eq!(m.position_mode.as_deref(), Some("one-way"));
        assert_eq!(m.default_leverage, Some(10.0));
        let bt = m.backtest.expect("[backtest] 段");
        assert_eq!(bt.margin_mode.as_deref(), Some("cross"));
        assert_eq!(bt.leverage, Some(10.0));
        assert_eq!(bt.max_leverage, Some(50.0));
        assert_eq!(bt.fee_maker_bps, Some(2.0));
        assert_eq!(bt.fee_taker_bps, Some(5.0));
        assert_eq!(bt.fee_side, Some(0.0005));
        assert_eq!(bt.min_notional, Some(5.0));
    }
}
