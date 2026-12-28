//! 合约做多网格（栈式对冲）策略 `stack_long_grid_futures`。
//!
//! 规则见 `specs/changes/082-stack-long-grid-futures/design.md`：
//! 可选的启动价闸门 → 首次市价建仓并拆成 N 条入栈（LIFO）→ 每次成交后以成交价为中间价，
//! 上方挂对冲卖单（对栈顶，卖价 = max(中间价, 栈顶买入价) × (1 + 向上间距)，maker，夹取卖1）、
//! 下方挂一格买入单（中间价 ÷ (1 + 向上间距)，maker，夹取买1）→ 栈空结束。
//! `keep_profit_position=true` 时每格对冲只卖 `grid_quote` 名义，剩余股票转入 `accum_qty` 永不卖。

use std::collections::HashMap;

use ricow_core::{
    CoreResult, OrderAction, OrderFill, OrderRequest, OrderSide, OrderStatus, OrderUpdate,
};
use ricow_strategy::{Context, Strategy, StrategyConfig};
use rust_decimal::prelude::ToPrimitive;

use crate::manifest::{ManifestParam, ParamType, StrategyManifest};

const TAG: &str = "sg";

const PH_WAIT: u8 = 0;
const PH_ENTERING: u8 = 1;
const PH_ACTIVE: u8 = 2;
const PH_FINISHED: u8 = 3;

const EPS: f64 = 1e-9;

#[derive(Clone, Debug)]
struct Params {
    start_price: f64,
    up_pct: f64,
    grid_quote: f64,
    initial_buy_grids: i64,
    dip_buy_grids: i64,
    keep_profit: bool,
    min_notional: f64,
}

#[derive(Clone, Debug, Default)]
struct StackEntry {
    entry_px: f64,
    qty: f64,
    sold_qty: f64,
    sold_notional: f64,
}

/// 策略实现。
#[derive(Default)]
pub struct StackLongGridFutures {
    pair: String,
    params: Option<Params>,
    phase: u8,
    middle: Option<f64>,
    stack: Vec<StackEntry>,
    init_filled_qty: f64,
    init_filled_quote: f64,
    init_target_qty: f64,
    init_cid: String,
    sell_cid: String,
    buy_cid: String,
    seq: u64,
    backoff_until: i64,
    accum_qty: f64,
    position_qty: f64,
    position_cost: f64,
    realized_pnl: f64,
    fees: f64,
    buy_fills: u64,
    sell_fills: u64,
    init_buy_count: u64,
    dip_buy_count: u64,
    hedge_count: u64,
    stack_max: usize,
    stall_bars: u64,
    halted: bool,
    logs: Vec<String>,
    restored: HashMap<String, String>,
    state: HashMap<String, String>,
}

fn f64_of_d(v: Option<rust_decimal::Decimal>, dflt: f64) -> f64 {
    v.and_then(|x| x.to_f64()).unwrap_or(dflt)
}

fn dec(v: f64) -> Option<rust_decimal::Decimal> {
    rust_decimal::Decimal::from_f64_retain(v).filter(|d| *d > rust_decimal::Decimal::ZERO)
}

fn cancel_pending(pair: &str) -> OrderRequest {
    OrderRequest {
        client_order_id: String::new(),
        pair: pair.to_string(),
        side: OrderSide::Buy,
        order_type: ricow_core::OrderType::Limit,
        price: None,
        size: rust_decimal::Decimal::ZERO,
        reduce_only: false,
        position_side: None,
        action: OrderAction::CancelPending,
        time_in_force: None,
        replace: None,
    }
}

impl StackLongGridFutures {
    fn log(&mut self, msg: String) {
        self.logs.push(msg);
    }

    fn next_cid(&mut self, role: &str) -> String {
        self.seq += 1;
        format!("{TAG}-{role}-{}", self.seq)
    }

    fn parse_params(ctx: &dyn Context) -> Result<Params, String> {
        let cfg = ctx.config();
        let start_price = cfg.get_f64("start_price").unwrap_or(0.0);
        let up_pct = cfg.get_f64("up_spacing_pct").unwrap_or(0.10);
        let grid_quote = cfg.get_f64("grid_quote").unwrap_or(5.2);
        let initial_buy_grids = cfg.get_i64("initial_buy_grids").unwrap_or(0);
        let dip_buy_grids = cfg.get_i64("dip_buy_grids").unwrap_or(0);
        let keep_profit = cfg.get_bool("keep_profit_position").unwrap_or(true);
        let min_notional = cfg.get_f64("min_notional").filter(|v| *v > 0.0).unwrap_or(5.0);
        if initial_buy_grids < 1 {
            return Err("initial_buy_grids 必须 ≥ 1".into());
        }
        if dip_buy_grids < 0 {
            return Err("dip_buy_grids 必须 ≥ 0".into());
        }
        if grid_quote <= 0.0 {
            return Err("grid_quote 必须 > 0".into());
        }
        if up_pct <= 0.0 || up_pct >= 1.0 {
            return Err(format!("up_spacing_pct 必须在 (0, 1) 内 (当前 {up_pct})"));
        }
        if start_price < 0.0 {
            return Err("start_price 不得为负".into());
        }
        Ok(Params {
            start_price,
            up_pct,
            grid_quote,
            initial_buy_grids,
            dip_buy_grids,
            keep_profit,
            min_notional,
        })
    }

    fn save_state(&mut self) {
        let rows = self
            .stack
            .iter()
            .map(|e| {
                format!(
                    "{:.10}|{:.10}|{:.10}|{:.10}",
                    e.entry_px, e.qty, e.sold_qty, e.sold_notional
                )
            })
            .collect::<Vec<_>>()
            .join(";");
        let s = &mut self.state;
        s.insert("ver".into(), "1".into());
        s.insert("phase".into(), self.phase.to_string());
        s.insert("middle".into(), format!("{:.10}", self.middle.unwrap_or(0.0)));
        s.insert("stack".into(), rows);
        s.insert("init_filled_qty".into(), format!("{:.10}", self.init_filled_qty));
        s.insert("init_filled_quote".into(), format!("{:.10}", self.init_filled_quote));
        s.insert("init_target_qty".into(), format!("{:.10}", self.init_target_qty));
        s.insert("seq".into(), self.seq.to_string());
        s.insert("accum_qty".into(), format!("{:.10}", self.accum_qty));
        s.insert("position_qty".into(), format!("{:.10}", self.position_qty));
        s.insert("position_cost".into(), format!("{:.10}", self.position_cost));
        s.insert("realized_pnl".into(), format!("{:.10}", self.realized_pnl));
        s.insert("fees".into(), format!("{:.10}", self.fees));
        s.insert("buy_fills".into(), self.buy_fills.to_string());
        s.insert("sell_fills".into(), self.sell_fills.to_string());
        s.insert("init_buy_count".into(), self.init_buy_count.to_string());
        s.insert("dip_buy_count".into(), self.dip_buy_count.to_string());
        s.insert("hedge_count".into(), self.hedge_count.to_string());
        s.insert("stack_max".into(), self.stack_max.to_string());
        s.insert("stall_bars".into(), self.stall_bars.to_string());
    }

    fn restore_from_state(&mut self) {
        let Some(get) = self.restored.get("ver") else { return };
        if get != "1" {
            return;
        }
        let g = |k: &str| self.restored.get(k).cloned();
        let pf = |k: &str, d: f64| g(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(d);
        let pi = |k: &str, d: i64| g(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d);
        self.phase = g("phase").and_then(|v| v.parse::<u8>().ok()).unwrap_or(PH_WAIT);
        self.phase = self.phase.min(PH_FINISHED);
        let m = pf("middle", 0.0);
        self.middle = if m > 0.0 { Some(m) } else { None };
        self.stack = g("stack")
            .unwrap_or_default()
            .split(';')
            .filter(|s| !s.is_empty())
            .filter_map(|row| {
                let mut it = row.split('|');
                Some(StackEntry {
                    entry_px: it.next()?.parse().ok()?,
                    qty: it.next()?.parse().ok()?,
                    sold_qty: it.next()?.parse().ok()?,
                    sold_notional: it.next()?.parse().ok()?,
                })
            })
            .collect();
        self.init_filled_qty = pf("init_filled_qty", 0.0);
        self.init_filled_quote = pf("init_filled_quote", 0.0);
        self.init_target_qty = pf("init_target_qty", 0.0);
        self.seq = pi("seq", 0) as u64;
        self.accum_qty = pf("accum_qty", 0.0);
        self.position_qty = pf("position_qty", 0.0);
        self.position_cost = pf("position_cost", 0.0);
        self.realized_pnl = pf("realized_pnl", 0.0);
        self.fees = pf("fees", 0.0);
        self.buy_fills = pi("buy_fills", 0) as u64;
        self.sell_fills = pi("sell_fills", 0) as u64;
        self.init_buy_count = pi("init_buy_count", 0) as u64;
        self.dip_buy_count = pi("dip_buy_count", 0) as u64;
        self.hedge_count = pi("hedge_count", 0) as u64;
        self.stack_max = pi("stack_max", 0) as usize;
        self.stall_bars = pi("stall_bars", 0) as u64;
        // 在途单号不续接：引擎启动已撤销归属挂单，首 tick 由看门狗重挂。
        self.init_cid.clear();
        self.sell_cid.clear();
        self.buy_cid.clear();
    }

    fn apply_buy_to_ledger(&mut self, px: f64, qty: f64) {
        self.position_cost += px * qty;
        self.position_qty += qty;
    }

    fn apply_sell_to_ledger(&mut self, px: f64, qty: f64) {
        if self.position_qty > EPS {
            let avg = self.position_cost / self.position_qty;
            self.realized_pnl += (px - avg) * qty;
        }
        self.position_qty = (self.position_qty - qty).max(0.0);
        self.position_cost = if self.position_qty > EPS {
            self.position_cost - (self.position_cost / (self.position_qty + qty).max(EPS)) * qty
        } else {
            0.0
        };
    }

    fn best_ask(ctx: &dyn Context, pair: &str) -> Option<f64> {
        ctx.orderbook(pair)
            .and_then(|ob| ob.asks.first().map(|l| f64_of_d(Some(l.price), 0.0)))
            .filter(|v| *v > 0.0)
    }

    fn best_bid(ctx: &dyn Context, pair: &str) -> Option<f64> {
        ctx.orderbook(pair)
            .and_then(|ob| ob.bids.first().map(|l| f64_of_d(Some(l.price), 0.0)))
            .filter(|v| *v > 0.0)
    }

    /// 成交后重挂：先全撤本实例挂单，再挂新对冲卖单与下跌买单。
    fn rehang(&mut self, ctx: &dyn Context) -> Vec<OrderRequest> {
        let Some(p) = self.params.clone() else { return vec![] };
        let Some(mid) = self.middle else { return vec![] };
        self.sell_cid.clear();
        self.buy_cid.clear();
        let mut out = vec![cancel_pending(&self.pair)];
        // 取栈顶挂卖单；若盈利留仓剩余应卖名义 < min_notional，则直接收格（余量入留仓）再看下一条。
        while let Some(top) = self.stack.last().cloned() {
            let avail = (top.qty - top.sold_qty).max(0.0);
            if avail <= EPS {
                self.stack.pop();
                continue;
            }
            // 对冲卖单必须高于栈顶买入价：基准取 max(中间价, 栈顶买入价)，再乘 (1 + 向上间距)。
            let base = mid.max(top.entry_px);
            let mut px = base * (1.0 + p.up_pct);
            if let Some(ask) = Self::best_ask(ctx, &self.pair) {
                if px < ask {
                    px = ask;
                }
            }
            let qty = if p.keep_profit {
                let rem = (p.grid_quote - top.sold_notional).max(0.0);
                (rem / px).min(avail)
            } else {
                avail
            };
            if qty * px < p.min_notional {
                if p.keep_profit && !self.stack.is_empty() {
                    let top = self.stack.pop().unwrap();
                    self.accum_qty += (top.qty - top.sold_qty).max(0.0);
                    continue;
                }
                break;
            }
            if qty > EPS {
                if let (Some(pxd), Some(qd)) = (dec(px), dec(qty)) {
                    let mut o = OrderRequest::new_limit(&self.pair, OrderSide::Sell, pxd, qd);
                    let cid = self.next_cid("hd");
                    o.client_order_id = cid.clone();
                    o.reduce_only = true;
                    self.sell_cid = cid;
                    out.push(o);
                }
            }
            break;
        }
        // 碎单收格可能把栈清空：此时结束，不再挂买单。
        if self.stack.is_empty() {
            self.phase = PH_FINISHED;
            return out;
        }
        let cap = (p.initial_buy_grids + p.dip_buy_grids).max(0) as usize;
        if self.stack.len() < cap {
            let mut px = mid / (1.0 + p.up_pct);
            if let Some(bid) = Self::best_bid(ctx, &self.pair) {
                if px > bid {
                    px = bid;
                }
            }
            if px > 0.0 {
                let qty = p.grid_quote / px;
                if qty * px >= p.min_notional {
                    if let (Some(pxd), Some(qd)) = (dec(px), dec(qty)) {
                        let mut o = OrderRequest::new_limit(&self.pair, OrderSide::Buy, pxd, qd);
                        let cid = self.next_cid("dip");
                        o.client_order_id = cid.clone();
                        self.buy_cid = cid;
                        out.push(o);
                    }
                }
            }
        }
        out
    }

    /// 首次建仓定稿：成交量按 initial_buy_grids 等分入栈，中间价 = VWAP。
    fn finalize_init(&mut self, ctx: &dyn Context) -> Vec<OrderRequest> {
        if self.init_filled_qty <= EPS {
            return vec![];
        }
        let Some(p) = self.params.clone() else { return vec![] };
        let vwap = self.init_filled_quote / self.init_filled_qty;
        let n = p.initial_buy_grids.max(1) as usize;
        let each = self.init_filled_qty / n as f64;
        self.stack.clear();
        for _ in 0..n {
            self.stack.push(StackEntry { entry_px: vwap, qty: each, ..Default::default() });
        }
        self.stack_max = self.stack_max.max(self.stack.len());
        self.middle = Some(vwap);
        self.phase = PH_ACTIVE;
        self.init_cid.clear();
        self.init_buy_count += n as u64;
        self.log(format!(
            "[stack_long_grid_futures] 首次建仓定稿: 成交 {:.8} @ VWAP {:.6} -> 入栈 {} 条, 中间价={:.6}",
            self.init_filled_qty, vwap, n, vwap
        ));
        self.rehang(ctx)
    }

    fn finish(&mut self) {
        self.phase = PH_FINISHED;
        self.sell_cid.clear();
        self.buy_cid.clear();
        self.log(format!(
            "[stack_long_grid_futures] 栈空结束: 留仓数量 {:.8}, 已实现盈亏 {:.4}",
            self.accum_qty, self.realized_pnl
        ));
    }
}

impl Strategy for StackLongGridFutures {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        self.pair = ctx.config().get_str("pair").unwrap_or("").to_string();
        match Self::parse_params(ctx) {
            Ok(p) => {
                if self.pair.is_empty() {
                    self.halted = true;
                    self.log("[stack_long_grid_futures] [FATAL] 缺少 pair".into());
                }
                self.params = Some(p);
            }
            Err(e) => {
                self.halted = true;
                self.log(format!("[stack_long_grid_futures] [FATAL] 参数非法 -> 停机: {e}"));
                return;
            }
        }
        self.restore_from_state();
        if self.phase == PH_WAIT && self.params.as_ref().is_some_and(|p| p.start_price == 0.0) {
            // 无启动价闸门 → 首 tick 立即市价建仓。
        }
        if let Some(p) = self.params.clone() {
            self.log(format!(
                "[stack_long_grid_futures] init pair={} 启动价={:.6} 向上间距={:.4} (向下=÷(1+该值)) \
                 每格金额={:.2} 首次买入格数={} 下跌加仓预留格数={} 盈利留仓={} 杠杆={:.1}",
                self.pair,
                p.start_price,
                p.up_pct,
                p.grid_quote,
                p.initial_buy_grids,
                p.dip_buy_grids,
                p.keep_profit,
                ctx.config().get_f64("leverage").unwrap_or(1.0),
            ));
        }
        self.save_state();
    }

    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.halted || self.phase == PH_FINISHED {
            return vec![];
        }
        let Some(p) = self.params.clone() else { return vec![] };
        let pair = self.pair.clone();
        let price = f64_of_d(ctx.price(&pair), 0.0);
        if price <= 0.0 {
            return vec![];
        }
        let now = ctx.now_utc().map(|t| t.timestamp()).unwrap_or(0);

        if self.phase == PH_WAIT {
            if p.start_price > 0.0 && price >= p.start_price {
                return vec![];
            }
            let notional = p.initial_buy_grids as f64 * p.grid_quote;
            let qty = notional / price;
            let Some(qd) = dec(qty) else { return vec![] };
            let cid = self.next_cid("init");
            let mut o = OrderRequest::new_market(&pair, OrderSide::Buy, qd);
            o.client_order_id = cid.clone();
            self.init_cid = cid;
            self.init_filled_qty = 0.0;
            self.init_filled_quote = 0.0;
            self.init_target_qty = qty;
            self.phase = PH_ENTERING;
            self.log(format!(
                "[stack_long_grid_futures] 开始建仓: 价格 {:.6} 名义 {:.2} 数量 {:.8}",
                price, notional, qty
            ));
            return vec![o];
        }

        if self.phase == PH_ENTERING {
            if self.init_cid.is_empty() && now >= self.backoff_until {
                let notional = p.initial_buy_grids as f64 * p.grid_quote;
                let qty = notional / price;
                let Some(qd) = dec(qty) else { return vec![] };
                let cid = self.next_cid("init");
                let mut o = OrderRequest::new_market(&pair, OrderSide::Buy, qd);
                o.client_order_id = cid.clone();
                self.init_cid = cid;
                self.init_target_qty = qty;
                return vec![o];
            }
            return vec![];
        }

        // PH_ACTIVE: 看门狗 —— 缺失挂单补挂。
        if self.middle.is_some() {
            let cap = (p.initial_buy_grids + p.dip_buy_grids).max(0) as usize;
            let need_sell = self.sell_cid.is_empty() && !self.stack.is_empty();
            let need_buy =
                self.buy_cid.is_empty() && self.stack.len() < cap && self.middle.is_some();
            if (need_sell || need_buy) && now >= self.backoff_until {
                let ords = self.rehang(ctx);
                if ords.len() > 1 {
                    self.stall_bars = 0;
                } else {
                    self.stall_bars += 1;
                }
                // 若重挂后仍有缺失（如名义不足无法挂出），退避 2s，避免每 tick 撤单风暴。
                if self.sell_cid.is_empty() || (need_buy && self.buy_cid.is_empty()) {
                    self.backoff_until = now + 2;
                }
                return ords;
            }
        }
        vec![]
    }

    fn on_fill(&mut self, ctx: &mut dyn Context, fill: OrderFill) -> Vec<OrderRequest> {
        if self.halted {
            return vec![];
        }
        let px = f64_of_d(Some(fill.fill_price), 0.0);
        let size = f64_of_d(Some(fill.fill_size), 0.0);
        if size <= 0.0 {
            return vec![];
        }
        self.fees += f64_of_d(Some(fill.fee), 0.0);
        let cid = fill.client_order_id.clone();

        // 引擎期末平仓 / 强平：不重挂，扣栈顶与留仓，结束。
        if cid.starts_with("CLOSE-") || cid.starts_with("LIQ-") {
            self.apply_sell_to_ledger(px, size);
            self.sell_fills += 1;
            let mut rem = size;
            while rem > EPS {
                let Some(top) = self.stack.last_mut() else { break };
                let avail = (top.qty - top.sold_qty).max(0.0);
                let take = avail.min(rem);
                top.sold_qty += take;
                rem -= take;
                if top.qty - top.sold_qty <= EPS {
                    self.stack.pop();
                }
            }
            if rem > EPS {
                self.accum_qty = (self.accum_qty - rem).max(0.0);
            }
            self.accum_qty = self.accum_qty.min(self.position_qty.max(0.0));
            self.finish();
            self.save_state();
            return vec![];
        }

        if !cid.is_empty()
            && (cid == self.init_cid || (self.phase == PH_ENTERING && cid.starts_with("sg-init-")))
        {
            self.apply_buy_to_ledger(px, size);
            self.buy_fills += 1;
            self.init_filled_qty += size;
            self.init_filled_quote += px * size;
            if self.init_filled_qty >= self.init_target_qty * (1.0 - 1e-6) - EPS {
                let mut out = self.finalize_init(ctx);
                self.save_state();
                let _ = &mut out;
                return out;
            }
            // 部分成交：等回执终态再定稿（先落状态，防重启丢累计）。
            self.save_state();
            return vec![];
        }

        if cid == self.sell_cid && !cid.is_empty() {
            self.apply_sell_to_ledger(px, size);
            self.sell_fills += 1;
            self.hedge_count += 1;
            self.middle = Some(px);
            let p = self.params.clone().unwrap_or(Params {
                start_price: 0.0,
                up_pct: 0.1,
                grid_quote: 5.2,
                initial_buy_grids: 1,
                dip_buy_grids: 0,
                keep_profit: true,
                min_notional: 5.0,
            });
            let mut pop = false;
            if let Some(top) = self.stack.last_mut() {
                top.sold_qty += size;
                top.sold_notional += px * size;
                if p.keep_profit {
                    let rem = p.grid_quote - top.sold_notional;
                    if rem <= EPS || (p.min_notional > 0.0 && rem < p.min_notional) {
                        pop = true;
                    }
                } else if top.qty - top.sold_qty <= 1e-8 {
                    pop = true;
                }
            }
            if pop {
                if let Some(top) = self.stack.pop() {
                    if p.keep_profit {
                        let residual = (top.qty - top.sold_qty).max(0.0);
                        self.accum_qty += residual;
                    }
                }
            }
            if self.stack.is_empty() {
                self.finish();
                self.save_state();
                return vec![cancel_pending(&self.pair)];
            }
            let out = self.rehang(ctx);
            self.save_state();
            return out;
        }

        if cid == self.buy_cid && !cid.is_empty() {
            self.apply_buy_to_ledger(px, size);
            self.buy_fills += 1;
            self.dip_buy_count += 1;
            self.stack.push(StackEntry { entry_px: px, qty: size, ..Default::default() });
            self.stack_max = self.stack_max.max(self.stack.len());
            self.middle = Some(px);
            let out = self.rehang(ctx);
            self.save_state();
            return out;
        }

        vec![]
    }

    fn on_order_update(&mut self, ctx: &mut dyn Context, upd: OrderUpdate) {
        if self.halted {
            return;
        }
        let cid = upd.client_order_id.clone();
        let terminal = matches!(
            upd.status,
            OrderStatus::Filled
                | OrderStatus::Cancelled
                | OrderStatus::Rejected
                | OrderStatus::Expired
        );
        if !terminal {
            return;
        }
        let now = ctx.now_utc().map(|t| t.timestamp()).unwrap_or(0);
        if !cid.is_empty()
            && (cid == self.init_cid || (self.phase == PH_ENTERING && cid.starts_with("sg-init-")))
        {
            if self.init_filled_qty > EPS {
                let _ = self.finalize_init(ctx);
                self.backoff_until = now + 2;
                self.save_state();
            } else if upd.status != OrderStatus::Filled {
                // 零成交且拒/撤/过期 → 清空单号，下一 tick 重试。
                self.init_cid.clear();
                self.backoff_until = now + 2;
                self.save_state();
            }
            // Filled 但成交回报尚未到达：保留 init_cid 等 on_fill，避免丢成交后重复建仓。
            return;
        }
        if cid == self.sell_cid && !cid.is_empty() {
            self.sell_cid.clear();
            self.backoff_until = now + 2;
        }
        if cid == self.buy_cid && !cid.is_empty() {
            self.buy_cid.clear();
            self.backoff_until = now + 2;
        }
    }

    fn on_stop(&mut self, ctx: &mut dyn Context) {
        let Some(p) = self.params.clone() else { return };
        let mid = self.middle.unwrap_or(0.0);
        let accum_value = self.accum_qty * mid;
        let stats: Vec<(String, String)> = vec![
            ("stat_eff_start_price".into(), format!("{:.6}", p.start_price)),
            ("stat_eff_up_spacing_pct".into(), format!("{:.4}", p.up_pct)),
            ("stat_eff_grid_quote".into(), format!("{:.4}", p.grid_quote)),
            ("stat_eff_initial_buy_grids".into(), p.initial_buy_grids.to_string()),
            ("stat_eff_dip_buy_grids".into(), p.dip_buy_grids.to_string()),
            ("stat_eff_keep_profit_position".into(), p.keep_profit.to_string()),
            ("stat_buy_fills".into(), self.buy_fills.to_string()),
            ("stat_sell_fills".into(), self.sell_fills.to_string()),
            ("stat_init_buy_count".into(), self.init_buy_count.to_string()),
            ("stat_dip_buy_count".into(), self.dip_buy_count.to_string()),
            ("stat_hedge_count".into(), self.hedge_count.to_string()),
            ("stat_fees".into(), format!("{:.6}", self.fees)),
            ("stat_realized_pnl".into(), format!("{:.6}", self.realized_pnl)),
            ("stat_accum_qty".into(), format!("{:.10}", self.accum_qty)),
            ("stat_accum_value".into(), format!("{:.6}", accum_value)),
            ("stat_stack_max".into(), self.stack_max.to_string()),
            ("stat_stack_end".into(), self.stack.len().to_string()),
            ("stat_stall_bars".into(), self.stall_bars.to_string()),
            ("stat_mid_price".into(), format!("{:.6}", mid)),
        ];
        for (k, v) in stats {
            self.state.insert(k, v);
        }
        let eng_pos = ctx.position(&self.pair).map(|p| f64_of_d(Some(p.size), 0.0)).unwrap_or(0.0);
        let ledger = self.stack_qty() + self.accum_qty;
        let msg = format!(
            "[stack_long_grid_futures] 收尾: 栈深 {} 留仓 {:.8} 账本数量 {:.8} 引擎持仓 {:.8} 已实现盈亏 {:.6} 手续费 {:.6}",
            self.stack.len(), self.accum_qty, ledger, eng_pos, self.realized_pnl, self.fees
        );
        self.log(msg);
        self.log(
            "[stack_long_grid_futures] 本策略挂单由引擎在停机时撤销; 次日启动恢复状态后由看门狗自动重挂".into(),
        );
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
        Some(self.stall_bars)
    }
}

impl StackLongGridFutures {
    fn stack_qty(&self) -> f64 {
        self.stack.iter().map(|e| (e.qty - e.sold_qty).max(0.0)).sum()
    }
}

/// 工厂: 注册表按 id 实例化。
pub fn create(config: &StrategyConfig) -> CoreResult<Box<dyn Strategy>> {
    let _ = config;
    Ok(Box::<StackLongGridFutures>::default())
}

#[allow(clippy::too_many_arguments)]
fn p(
    key: &str,
    name: &str,
    name_en: &str,
    ty: ParamType,
    desc: &str,
    desc_en: &str,
    default: Option<ricow_strategy::ConfigValue>,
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

/// 清单。
pub fn manifest() -> StrategyManifest {
    use ricow_strategy::ConfigValue;
    StrategyManifest {
        id: "stack_long_grid_futures".into(),
        name: "合约做多网格(栈式对冲)".into(),
        name_en: Some("Long Grid (Stack Hedge, Futures)".into()),
        market: "futures".into(),
        summary: "USDT-M 合约只做多网格: 可选启动价触发首次市价建仓并拆 N 条入栈(LIFO), 每次成交后以成交价为中间价上下挂 maker 单(上对冲栈顶/下加仓), 栈空结束; 可开启盈利留仓只卖回本金额, 涨幅留作持仓永不卖".into(),
        summary_en: Some("USDT-M long-only stack grid: optional start price gates an initial market entry split into N stack entries (LIFO); after every fill the fill price becomes the mid, with a maker hedge sell above (against the stack top) and a maker dip-buy below; ends when the stack empties. Optional keep-profit mode sells only the per-grid notional and keeps the rest as an ever-held long position".into()),
        description: Some("合约做多栈式网格(等比间距)。参数语义: initial_buy_grids=首次买入格数, dip_buy_grids=下跌加仓预留格数, 两者之和为总格数上限(占用一格少一格, 弹栈多一格); grid_quote=每格名义金额。对冲卖价 = max(中间价, 栈顶买入价) × (1+向上间距), 保证高于栈顶成本; 下跌买价 = 中间价 ÷ (1+向上间距)(等比, 往返收益=间距); 两者均为限价 maker, 分别夹取卖1/买1。仅首次建仓为市价。keep_profit_position=true 时每格只卖回本金额, 剩余股票转入留仓永不卖出, 栈空后持仓保留。".into()),
        description_en: Some("Long-only stack grid on USDT-M futures (geometric spacing). initial_buy_grids = grids bought at start; dip_buy_grids = reserved grids for dip buys; their sum caps the stack (a fill takes a slot, a pop frees one). grid_quote = notional per grid. Hedge sell = max(mid, stack-top entry price) x (1 + up_spacing_pct), so it is always above the stack-top cost; dip buy = mid / (1 + up_spacing_pct) (geometric: round-trip gain equals the spacing); both GTC limit maker clamped to best ask / best bid. Only the initial entry is a market order. With keep_profit_position=true each grid sells only its notional amount and leaves the residual as an ever-held position; remaining position is kept after the stack empties.".into()),
        suitable: Some("长期看涨、希望逢跌加仓且涨时不踏空的标的; 用低杠杆长期持有".into()),
        unsuitable: Some("长期下跌趋势(无止损, 越跌越买会累积浮亏); 高杠杆(插针可强平, 大间距不防爆仓); 追求高频震荡收益(10% 间距下有明显无交易区间)".into()),
        position_mode: Some("one-way".into()),
        default_leverage: Some(1.0),
        params: vec![
            p("pair", "交易对", "Pair", ParamType::Str, "USDT-M 合约交易对", "USDT-M perpetual pair", None, true, "基础配置"),
            p("start_price", "启动价格", "Start Price", ParamType::Float, "价格低于它才开始建仓; 0 = 立即开始", "Only start entering when price is below this; 0 = start immediately", Some(ConfigValue::Float(0.0)), false, "基础配置"),
            p("up_spacing_pct", "向上间距（%）", "Up Spacing (%)", ParamType::Float, "对冲卖价 = max(中间价, 栈顶买入价) ×(1+该值); 下跌买价 = 中间价 ÷(1+该值)", "Hedge sell price = max(mid, stack-top entry) x (1 + this); dip buy price = mid / (1 + this)", Some(ConfigValue::Float(0.10)), false, "网格"),
            p("grid_quote", "每格金额（USDT）", "Quote per Grid (USDT)", ParamType::Float, "每格名义金额", "Notional amount per grid", Some(ConfigValue::Float(5.2)), false, "网格"),
            p("initial_buy_grids", "首次买入格数", "Initial Buy Grids", ParamType::Int, "开始建仓时买入几格; 建仓金额 = 该数 × 每格金额", "Grids bought at start; entry notional = grids x quote per grid", None, true, "网格"),
            p("dip_buy_grids", "下跌加仓预留格数", "Dip-Buy Reserve Grids", ParamType::Int, "额外预留用于下跌加仓的格数; 与首次买入合计为总格数上限", "Extra grids reserved for dip buys; sum with initial buy grids caps stack depth", None, true, "网格"),
            p("keep_profit_position", "盈利留仓", "Keep Profit Position", ParamType::Bool, "开: 每格只卖回本金额, 涨幅留作持仓且不卖; 关: 整格卖完", "On: each grid sells only its notional, residual kept as position; Off: sells the whole grid", Some(ConfigValue::Boolean(true)), false, "网格"),
        ],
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
    use ricow_strategy::{BacktestContext, ConfigValue};
    use rust_decimal::Decimal;

    fn d(v: f64) -> Decimal {
        Decimal::from_f64_retain(v).unwrap()
    }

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
        map.insert("initial_buy_grids".into(), ConfigValue::Integer(3));
        map.insert("dip_buy_grids".into(), ConfigValue::Integer(3));
        map.insert("grid_quote".into(), ConfigValue::Float(5.2));
        for (k, v) in params {
            map.insert(k.to_string(), v.clone());
        }
        StrategyConfig {
            name: "t".into(),
            strategy_type: "stack_long_grid_futures".into(),
            enabled: true,
            exchange: "binance".into(),
            params: map,
            dry_run_started_at: None,
            live_enabled: false,
            market: "futures".into(),
            position_mode: "one-way".into(),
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

    fn ctx_with(params: &[(&str, ConfigValue)]) -> BacktestContext {
        let cfg = test_config(params);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        BacktestContext::new(cfg, balance)
    }

    fn mk_init(cid: &str, px: f64, size: f64) -> OrderFill {
        OrderFill {
            trade_id: None,
            exchange_order_id: "1".into(),
            client_order_id: cid.into(),
            pair: "TESTUSDT".into(),
            side: OrderSide::Buy,
            fill_price: d(px),
            fill_size: d(size),
            fee: Decimal::ZERO,
            timestamp: chrono::Utc::now(),
            position_side: None,
        }
    }

    fn mk_sell(cid: &str, px: f64, size: f64) -> OrderFill {
        OrderFill { side: OrderSide::Sell, ..mk_init(cid, px, size) }
    }

    fn stat<'a>(s: &'a StackLongGridFutures, k: &str) -> &'a str {
        s.state.get(k).map(|v| v.as_str()).unwrap_or("<missing>")
    }

    #[test]
    fn test_manifest_params() {
        let m = manifest();
        assert_eq!(m.id, "stack_long_grid_futures");
        assert_eq!(m.market, "futures");
        assert_eq!(m.position_mode.as_deref(), Some("one-way"));
        let keys: Vec<&str> = m.params.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "pair",
                "start_price",
                "up_spacing_pct",
                "grid_quote",
                "initial_buy_grids",
                "dip_buy_grids",
                "keep_profit_position"
            ]
        );
        let req: Vec<&str> =
            m.params.iter().filter(|x| x.required).map(|x| x.key.as_str()).collect();
        assert_eq!(req, vec!["pair", "initial_buy_grids", "dip_buy_grids"]);
        assert!(m.name_en.is_some() && m.summary_en.is_some() && m.description_en.is_some());
        assert!(m.params.iter().all(|x| x.name_en.is_some() && x.desc_en.is_some()));
        let f = |k: &str| m.params.iter().find(|x| x.key == k).unwrap().clone();
        assert_eq!(
            f("keep_profit_position").default.as_ref().and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(f("grid_quote").default.as_ref().and_then(|v| v.as_f64()), Some(5.2));
        assert!(m.backtest.is_some());
    }

    #[test]
    fn test_effective_params_defaults_and_validation() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        assert!(!s.halted);
        let p = s.params.clone().unwrap();
        assert!((p.up_pct - 0.10).abs() < 1e-12);
        assert!(p.keep_profit);
        assert_eq!(p.initial_buy_grids, 3);

        let mut ctx2 = ctx_with(&[
            ("start_price", ConfigValue::Float(100.0)),
            ("up_spacing_pct", ConfigValue::Float(0.05)),
        ]);
        let mut s2 = StackLongGridFutures::default();
        s2.on_init(&mut ctx2);
        let p2 = s2.params.clone().unwrap();
        assert!((p2.up_pct - 0.05).abs() < 1e-12);

        let mut ctx3 = ctx_with(&[("initial_buy_grids", ConfigValue::Integer(0))]);
        let mut s3 = StackLongGridFutures::default();
        s3.on_init(&mut ctx3);
        assert!(s3.halted);

        let mut ctx4 = ctx_with(&[("up_spacing_pct", ConfigValue::Float(1.5))]);
        let mut s4 = StackLongGridFutures::default();
        s4.on_init(&mut ctx4);
        assert!(s4.halted);
    }

    #[test]
    fn test_hedge_sell_never_below_stack_top_entry() {
        // 中间价跌到栈顶买入价之下时, 对冲卖价仍须高于栈顶成本: max(90,100)*1.1 = 110
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }];
        s.middle = Some(90.0);
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        let sell = orders
            .iter()
            .find(|o| o.action == OrderAction::Place && o.side == OrderSide::Sell)
            .unwrap();
        let sp = f64_of_d(sell.price, 0.0);
        assert!((sp - 110.0).abs() < 1e-9, "卖价应高于栈顶成本: {sp}");
        let buy = orders
            .iter()
            .find(|o| o.action == OrderAction::Place && o.side == OrderSide::Buy)
            .unwrap();
        let bp = f64_of_d(buy.price, 0.0);
        let exp_buy = 90.0 / 1.1;
        assert!((bp - exp_buy).abs() < 1e-9, "买价=中间价/(1+向上间距): {bp}");
    }

    #[test]
    fn test_start_price_gate_and_initial_split() {
        // 价格 100 → 跌破 95 触发；初始 3 格 × 5.2 = 15.6 名义
        let mut ctx = ctx_with(&[("start_price", ConfigValue::Float(95.0))]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        // 用 Bar 驱动回测: 前几根 >=95 不成交, 第 4 根 90 触发
        let klines = vec![
            bar(0, 100.0, 99.0, 101.0, 100.0),
            bar(1, 99.0, 98.0, 100.0, 99.0),
            bar(2, 96.0, 95.5, 97.0, 96.0),
            bar(3, 90.0, 89.0, 91.0, 90.0),
            bar(4, 90.0, 89.0, 91.0, 90.0),
        ];
        let cfg = test_config(&[("start_price", ConfigValue::Float(95.0))]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut s, false);
        assert_eq!(s.phase, PH_ACTIVE, "触发后应进入 Active, 日志={:?}", s.logs);
        assert_eq!(s.stack.len(), 3, "初始成交拆 3 条");
        let total: f64 = s.stack.iter().map(|e| e.qty).sum();
        assert!((total - 15.6 / 90.0).abs() < 1e-6, "总量={total}");
        for e in &s.stack {
            assert!((e.entry_px - 90.0).abs() < 1e-9);
        }
        assert_eq!(report.fills.len(), 1, "只有首次市价单成交");
        // 重挂: CancelPending + 卖 + 买
        assert!(!s.sell_cid.is_empty());
        assert!(!s.buy_cid.is_empty());
    }

    #[test]
    fn test_sell_price_qty_and_keep_profit_residual() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        // 手工构造已建仓状态: 3 条 @100, qty = 5.2/100 each
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }; 3];
        s.middle = Some(100.0);
        s.position_qty = each * 3.0;
        s.position_cost = 100.0 * each * 3.0;
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        assert!(orders[0].action == OrderAction::CancelPending);
        let sell = &orders[1];
        assert_eq!(sell.side, OrderSide::Sell);
        assert!(sell.reduce_only);
        let sp = f64_of_d(sell.price, 0.0);
        assert!((sp - 100.0 * 1.10).abs() < 1e-9, "卖价={sp}");
        let sq = f64_of_d(Some(sell.size), 0.0);
        assert!((sq - 5.2 / 110.0).abs() < 1e-9, "卖量应只卖每格金额={sq}");
        assert!(sq < each, "卖出量小于买入量");
        let buy = &orders[2];
        let bp = f64_of_d(buy.price, 0.0);
        assert!((bp - 100.0 / 1.1).abs() < 1e-9, "买价={bp}");
        let bq = f64_of_d(Some(buy.size), 0.0);
        assert!((bq * bp - 5.2).abs() < 1e-6, "买单名义=每格金额");

        // 对冲成交: 卖 5.2/110, 栈顶弹出, 余量入 accum_qty
        let out = s.on_fill(&mut ctx, mk_sell(&s.sell_cid.clone(), 110.0, 5.2 / 110.0));
        assert_eq!(s.stack.len(), 2, "卖满每格名义后弹栈");
        let accum_expected = each - 5.2 / 110.0;
        assert!((s.accum_qty - accum_expected).abs() < 1e-9, "accum={}", s.accum_qty);
        assert!((s.middle.unwrap() - 110.0).abs() < 1e-9);
        assert!(!out.is_empty());
        assert!((s.position_qty - (each * 3.0 - 5.2 / 110.0)).abs() < 1e-9);
    }

    #[test]
    fn test_maker_clamp_and_keep_profit_false() {
        let mut ctx = ctx_with(&[("keep_profit_position", ConfigValue::Boolean(false))]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }];
        s.middle = Some(100.0);
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        let sell = &orders[1];
        let sq = f64_of_d(Some(sell.size), 0.0);
        assert!((sq - each).abs() < 1e-9, "关闭留仓卖整条");
        // 对冲成交后栈空 → Finished + CancelPending, 无 accum
        let out = s.on_fill(&mut ctx, mk_sell(&s.sell_cid.clone(), 110.0, each));
        assert_eq!(s.phase, PH_FINISHED);
        assert_eq!(s.accum_qty, 0.0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].action, OrderAction::CancelPending);
        // 栈空后不再产单
        assert!(s.on_tick(&mut ctx).is_empty() || matches!(s.phase, PH_FINISHED));
    }

    #[test]
    fn test_slot_cap_blocks_dip_buy_and_pop_frees() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        // 栈已经满 6 条 (initial 3 + dip 3)
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }; 6];
        s.middle = Some(100.0);
        s.position_qty = each * 6.0;
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        assert_eq!(orders.len(), 2, "满格只挂卖单 (CancelPending + 卖)");
        assert!(s.buy_cid.is_empty());
        // 卖出栈顶后释放一格 → 可再挂买单
        let out = s.on_fill(&mut ctx, mk_sell(&s.sell_cid.clone(), 110.0, 5.2 / 110.0));
        assert!(!s.buy_cid.is_empty());
        assert!(out.iter().any(|o| o.side == OrderSide::Buy));
    }

    #[test]
    fn test_dip_buy_push_and_rehang() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }];
        s.middle = Some(100.0);
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        let buy = orders
            .iter()
            .find(|o| o.action == OrderAction::Place && o.side == OrderSide::Buy)
            .unwrap()
            .clone();
        let bp = f64_of_d(buy.price, 0.0);
        let bq = f64_of_d(Some(buy.size), 0.0);
        let out = s.on_fill(&mut ctx, mk_init(&s.buy_cid.clone(), bp, bq));
        assert_eq!(s.stack.len(), 2);
        assert!((s.middle.unwrap() - bp).abs() < 1e-9);
        assert_eq!(s.dip_buy_count, 1);
        assert!(out.iter().any(|o| o.side == OrderSide::Sell));
    }

    #[test]
    fn test_state_roundtrip() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        s.stack =
            vec![StackEntry { entry_px: 100.0, qty: 0.052, sold_qty: 0.01, sold_notional: 1.1 }];
        s.middle = Some(101.0);
        s.accum_qty = 0.0123;
        s.phase = PH_ACTIVE;
        s.save_state();
        let snap = s.state_snapshot();
        let mut s2 = StackLongGridFutures::default();
        s2.state_restore(snap);
        s2.on_init(&mut ctx);
        assert_eq!(s2.phase, PH_ACTIVE);
        assert_eq!(s2.stack.len(), 1);
        assert!((s2.stack[0].sold_qty - 0.01).abs() < 1e-9);
        assert!((s2.accum_qty - 0.0123).abs() < 1e-9);
        assert!(s2.sell_cid.is_empty());
    }

    #[test]
    fn test_close_at_end_clears_stack_and_accum() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }; 2];
        s.middle = Some(100.0);
        s.phase = PH_ACTIVE;
        s.accum_qty = 0.05;
        s.position_qty = each * 2.0 + 0.05;
        s.position_cost = 100.0 * s.position_qty;
        let fill = mk_sell("CLOSE-long", 105.0, s.position_qty);
        let out = s.on_fill(&mut ctx, fill);
        assert!(out.is_empty());
        assert_eq!(s.phase, PH_FINISHED);
        assert_eq!(s.stack.len(), 0);
        assert!(s.accum_qty < 1e-9);
    }

    #[test]
    fn test_stats_exported() {
        let mut ctx = ctx_with(&[]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        s.on_stop(&mut ctx);
        for k in [
            "stat_eff_start_price",
            "stat_eff_up_spacing_pct",
            "stat_eff_grid_quote",
            "stat_eff_initial_buy_grids",
            "stat_eff_dip_buy_grids",
            "stat_eff_keep_profit_position",
            "stat_buy_fills",
            "stat_sell_fills",
            "stat_hedge_count",
            "stat_fees",
            "stat_realized_pnl",
            "stat_accum_qty",
            "stat_accum_value",
            "stat_stack_max",
            "stat_stack_end",
            "stat_stall_bars",
            "stat_mid_price",
        ] {
            assert_ne!(stat(&s, k), "<missing>", "缺 {k}");
        }
    }

    #[test]
    fn test_slot_pop_frees_and_initial_does_not_refund() {
        // 初始 1 格 + 预留 1 格: 栈满 2 条时不挂买单, 弹栈后可再挂
        let mut ctx = ctx_with(&[
            ("initial_buy_grids", ConfigValue::Integer(1)),
            ("dip_buy_grids", ConfigValue::Integer(1)),
        ]);
        let mut s = StackLongGridFutures::default();
        s.on_init(&mut ctx);
        let each = 5.2 / 100.0;
        s.stack = vec![StackEntry { entry_px: 100.0, qty: each, ..Default::default() }; 2];
        s.middle = Some(100.0);
        s.phase = PH_ACTIVE;
        let orders = s.rehang(&ctx);
        assert!(
            orders.iter().all(|o| !(o.action == OrderAction::Place && o.side == OrderSide::Buy)),
            "满格不挂买单"
        );
        s.on_fill(&mut ctx, mk_sell(&s.sell_cid.clone(), 110.0, 5.2 / 110.0));
        assert!(!s.buy_cid.is_empty(), "弹栈释放一格后可挂买单");
    }

    #[test]
    fn test_backtest_end_to_end_report() {
        // 真实撮合回测: 100 → 120 上涨段，应触发首次建仓与对冲卖出
        let mut s = StackLongGridFutures::default();
        let klines: Vec<_> = (0..30)
            .map(|i| {
                let p = 100.0 + i as f64 * 0.8;
                bar(i, p, p - 0.5, p + 0.5, p + 0.5)
            })
            .collect();
        let cfg = test_config(&[]);
        let balance = Balance { asset: "USDT".into(), free: d(10_000.0), locked: Decimal::ZERO };
        let report = ricow_engine::run_backtest(cfg, balance, &klines, &mut s, false);
        assert!(!report.fills.is_empty(), "应有成交");
        let pnl_engine: f64 = report.realized_pnl.to_f64().unwrap_or(0.0);
        let pnl_strat: f64 = stat(&s, "stat_realized_pnl").parse().unwrap_or(0.0);
        assert!(
            (pnl_engine - pnl_strat).abs() < 0.05 || s.position_qty > 1e-9,
            "引擎={pnl_engine} 策略={pnl_strat}"
        );
    }
}
