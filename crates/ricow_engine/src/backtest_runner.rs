//! 回测执行: 策略 + 历史 K 线 → 回测报告。
//!
//! - `run_backtest`: 单标的路径 (v0.2 起, 回归硬门槛 — 行为零改动)。
//! - `run_portfolio_backtest`: 组合路径 (M2, bs_momentum 轮动) — 同一撮合账本,
//!   多标的按统一时间轴逐 tick 驱动; 市价单由 BacktestContext 在 place_order 时
//!   按本 tick 各 pair bar open 即时撮合 (无前视: bar 于 tick 内已开盘)。

use std::collections::{BTreeMap, HashMap};

use chrono::{NaiveDate, Utc};
use ricow_core::{Balance, Kline, OrderStatus};
use ricow_strategy::{BacktestContext, BacktestReport, Context, Strategy, StrategyConfig};

/// 034 事件驱动决策: "下单 → 撮合 → 成交派发 on_fill" 的有界递归闭环。
///
/// - 下单后拒单/撤单/过期回传 `on_order_update` (审计 #3);
/// - 撮合出的成交**立即**入账并派发 `on_fill`; on_fill 返回的订单再次下单、
///   新成交再次派发 —— 成交→决策→挂单零节流 (对齐 NautilusTrader 事件驱动语义);
/// - 深度上限 [`MAX_FILL_DECISION_DEPTH`] 防病态策略 ("成交即市价反手") 无限递归,
///   超限时不再静默丢批 —— 每笔被丢弃的订单回传 `on_order_update(Cancelled)` (038 R2);
/// - 038 R1 撮合保真: on_fill 链内 (depth ≥ 1) 返回的**限价单**次 bar 生效 (defer 开关),
///   市价单仍即时撮合; depth 0 (on_tick) 下单语义零改动。
/// - on_fill 返回空(现有全部策略)时行为与旧逐 bar 循环逐分一致。
pub(crate) const MAX_FILL_DECISION_DEPTH: u32 = 8;

pub(crate) fn settle_orders(
    ctx: &mut BacktestContext,
    strategy: &mut dyn Strategy,
    orders: Vec<ricow_core::OrderRequest>,
    depth: u32,
) {
    if depth > MAX_FILL_DECISION_DEPTH {
        tracing::warn!(
            target: "backtest",
            depth,
            "on_fill 递归决策深度超限, 停止派发 (疑似'成交即反手'病态逻辑)"
        );
        // 038 R2: 丢批不静默 —— 每笔被丢弃订单回传 Cancelled, 策略可感知并重挂。
        for req in orders {
            let ack = ricow_core::OrderAck {
                exchange_order_id: String::new(),
                client_order_id: req.client_order_id.clone(),
                pair: req.pair,
                side: req.side,
                price: req.price.unwrap_or_default(),
                size: req.size,
                filled_size: rust_decimal::Decimal::ZERO,
                status: OrderStatus::Cancelled,
            };
            strategy.on_order_update(ctx, ack.to_update(Utc::now()));
        }
        return;
    }
    for req in orders {
        // 038 R1: 链内限价单次 bar 生效 (defer 开关); 市价单/撤单指令照旧即时处理。
        let defer = depth > 0 && req.order_type == ricow_core::OrderType::Limit;
        if defer {
            ctx.set_defer_new_limits(true);
        }
        match ctx.place_order(req) {
            Ok(ack)
                if matches!(
                    ack.status,
                    OrderStatus::Rejected | OrderStatus::Cancelled | OrderStatus::Expired
                ) =>
            {
                // 审计 #3: 拒单/撤单回传给策略 (终态非成交)。
                strategy.on_order_update(ctx, ack.to_update(Utc::now()));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target: "backtest", "下单失败: {e}");
            }
        }
        if defer {
            ctx.set_defer_new_limits(false);
        }
    }
    for fill in ctx.drain_fills() {
        let follow_ups = strategy.on_fill(ctx, fill);
        settle_orders(ctx, strategy, follow_ups, depth + 1);
    }
}

/// 在历史 K 线上运行一次回测 (单标的)。
///
/// 流程: on_init → 逐 bar [step_bar → settle_orders(成交先入账 + on_fill 事件驱动闭环) →
/// on_tick → settle_orders(下单即撮即派发)] → report。
/// 期末 finalize/force_close 的 fill 只入账派发, 不再触发下单 (回测已收尾)。
/// `close_at_end` = true 时收尾按期末价强制平掉所有方向仓 (032+ 可观测性, `--close-at-end`)。
pub fn run_backtest(
    config: StrategyConfig,
    initial_balance: Balance,
    klines: &[Kline],
    strategy: &mut dyn Strategy,
    close_at_end: bool,
) -> BacktestReport {
    let pair = config.get_str("pair").map(str::to_string);
    let mut ctx = BacktestContext::new(config, initial_balance);

    // 阶段一: 声明收集。on_init 里策略 need_klines 写入 declarations(幂等, 只依赖 config)。
    strategy.on_init(&mut ctx);

    // 阶段二: 按声明从主时钟全段重采样出高周期序列, 并据此推 warmup(预热根数)。
    // primary 声明给出主时钟周期(换算用); aux 声明给出要重采样的 tf 与最少根数。
    let declarations = ctx.declarations();
    let main_tf_ms = declarations
        .iter()
        .find(|d| d.role == "primary")
        .and_then(|d| ricow_strategy::tf_ms_of(&d.tf))
        .unwrap_or_else(|| infer_main_tf_ms(klines));
    let mut warmup = 0usize;
    if let Some(pair) = pair.as_deref() {
        for d in &declarations {
            if d.role != "aux" {
                continue;
            }
            let Some(tf_ms) = ricow_strategy::tf_ms_of(&d.tf) else {
                tracing::warn!(
                    target: "multiframe",
                    tf = d.tf.as_str(),
                    "声明的周期不受支持, 该通道关闭"
                );
                continue;
            };
            let bars = ricow_strategy::resample_complete(klines, tf_ms);
            tracing::info!(
                target: "multiframe",
                pair,
                tf = d.tf.as_str(),
                buckets = bars.len(),
                "高周期序列预装"
            );
            ctx.set_tf_klines(pair, &d.tf, bars);
            // 向上取整 (div_ceil 在部分工具链 unstable, 用 (a+b-1)/b 等价实现)。
            let need = ((i64::from(d.min_bars) * tf_ms + main_tf_ms - 1) / main_tf_ms) as usize;
            warmup = warmup.max(need.max(1));
        }
    }

    // 预热段跳过(仅当预热段短于全段时; 数据不足时退化为整段回测, 不静默丢数据)。
    let skip = if warmup > 0 && warmup < klines.len() { warmup } else { 0 };
    for k in &klines[skip..] {
        ctx.step_bar(k.clone());
        // 时序保真 (032 复审根因 B): 撮合成交先于决策入账 —— step_bar 撮合出的成交
        // 立即 drain + on_fill, 使 on_tick 看到含本 bar 成交的最新账本 (与实盘
        // "WS 成交推送先于下一决策"语义对齐); 此前成交滞留到决策之后派发, 账本滞后
        // 一根 bar, 策略按陈旧栈顶定单尺寸 → 账本/引擎残仓分叉。
        // 034: on_fill 返回的订单立即下单并继续派发 (事件驱动闭环, 空返回 = 旧行为)。
        settle_orders(&mut ctx, strategy, Vec::new(), 0);
        let orders = strategy.on_tick(&mut ctx);
        // 本 tick 即时撮合的成交 (市价单/越线限价单) 仍在 place 后派发, 不跨 bar。
        settle_orders(&mut ctx, strategy, orders, 0);
    }

    // 尾 bar 补结算 (013 FR-005): 最后一根 bar 的资金费/强平不由 push 路径触发
    ctx.finalize();
    // 期末强制平仓 (032+ 可观测性, `--close-at-end`): 按期末价平掉所有方向仓,
    // 让报告的净盈亏/权益是"已实现、干净"的。默认关闭 (行为零改动)。
    if close_at_end {
        ctx.force_close_all();
        // 期末强平 fill 派发给策略 (032 复审): force_close_all 走同一 fill_queue,
        // 不 drain 则策略账本残留幻影 lot、强平锁定损益不入策略统计(分侧归因缺失)。
        for fill in ctx.drain_fills() {
            strategy.on_fill(&mut ctx, fill);
        }
    }
    // 023: 回测收尾也跑一次 `on_stop` —— 策略的统计输出(跳过计数/重挂次数/末次方向)必须能在
    // 回测里看到, 否则"跳过占比"这类验收数字无处可取。语义是"收尾回调", 与实盘停机清理
    // 无关(回测没有交易所资源可清); 当前无内置策略在 on_stop 里下单。
    strategy.on_stop(&mut ctx);
    let mut report = ctx.report();
    // 2026-10-05: 收尾日志 (on_stop 的"收益分解"等) 也要带上, 故在 on_stop 之后取。
    report.strategy_logs = strategy.take_logs();
    // 策略级统计透传 (032+ 可观测性): state_snapshot 原样进报告"策略统计"区块。
    // 引擎只搬运 key-value 字符串, 不读键名、不解释含义 (架构铁律安全)。
    report.strategy_stats = strategy.state_snapshot();
    report
}

/// 主时钟周期推断: 策略未声明 primary 时(异常), 用相邻 bar 时间差兜底; 无法推断则 1h。
fn infer_main_tf_ms(klines: &[Kline]) -> i64 {
    if klines.len() >= 2 {
        let d = klines[1].open_time.timestamp_millis() - klines[0].open_time.timestamp_millis();
        if d > 0 {
            return d;
        }
    }
    3_600_000
}

/// 把多标的日线对齐成统一日历 tick 序列 (组合回测驱动数据, M2-2)。
///
/// - 输入: pair → 日线 (每 pair 按 open_time 升序)。
/// - 输出: 按 UTC 日升序每交易日一个 tick, tick = 当日有 bar 的各 pair (pair, bar);
///   停牌/未上市/数据缺失的 pair 自然缺席 (其持仓估值沿用最近收盘, 见 step_portfolio)。
/// - 防御: 同 pair 同 UTC 日多根 bar 时取当日最后一根 (当日收盘口径; 输入应为 1d,
///   该分支仅为防错); 每 tick 内按 pair 名排序, 输出确定可测。
/// - 键语义: 成交轨 pair (币安完整 symbol, 如 TSLABUSDT); 前视边界 (信号日 d 名单
///   在 d+1 tick 执行) 由装配层负责, 本函数只做纯日历对齐。
pub fn build_daily_ticks(klines: &HashMap<String, Vec<Kline>>) -> Vec<Vec<(String, Kline)>> {
    let mut by_day: BTreeMap<NaiveDate, HashMap<String, Kline>> = BTreeMap::new();
    for (pair, bars) in klines {
        // 防御: 不依赖调用方升序 (乱序输入会破坏"同日取最后一根")。
        let mut sorted: Vec<&Kline> = bars.iter().collect();
        sorted.sort_by_key(|k| k.open_time);
        for bar in sorted {
            // 同 pair 同日多根 → 后者覆盖 (升序后取当日最后一根)。
            by_day.entry(bar.open_time.date_naive()).or_default().insert(pair.clone(), bar.clone());
        }
    }
    by_day
        .into_values()
        .map(|m| {
            let mut v: Vec<(String, Kline)> = m.into_iter().collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        })
        .collect()
}

/// 把多标的 K 线按任意 interval 分桶成统一 tick 序列 (盘中口径, 2026-09-11 新增)。
///
/// - 与 `build_daily_ticks` 同构, 唯一差别: 分桶键 = `open_time / interval_ms` 的整数除法
///   (⇒ 桶起点 = interval 边界对齐, 如 15m/30m/1h)。
/// - 用途: 盘中策略 (如"美股开盘 1 小时后按当日短期数据决策") 需要逐 15m/1h tick 推进,
///   而日线 tick 无法表达"当日盘中时刻"。
/// - 语义与防御同 `build_daily_ticks`: 同 pair 同桶多根取后者; 桶内按 pair 名排序; 缺档自然缺席。
pub fn build_interval_ticks(
    klines: &HashMap<String, Vec<Kline>>,
    interval_ms: i64,
) -> Vec<Vec<(String, Kline)>> {
    assert!(interval_ms > 0, "interval_ms 必须为正");
    let mut by_bucket: BTreeMap<i64, HashMap<String, Kline>> = BTreeMap::new();
    for (pair, bars) in klines {
        let mut sorted: Vec<&Kline> = bars.iter().collect();
        sorted.sort_by_key(|k| k.open_time);
        for bar in sorted {
            let key = bar.open_time.timestamp_millis().div_euclid(interval_ms);
            by_bucket.entry(key).or_default().insert(pair.clone(), bar.clone());
        }
    }
    by_bucket
        .into_values()
        .map(|m| {
            let mut v: Vec<(String, Kline)> = m.into_iter().collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        })
        .collect()
}

/// 组合回测 (M2): 多标的统一时间轴驱动。
///
/// 流程与 `run_backtest` 对齐: on_init → 逐 tick [step_portfolio(推进 + 撮合前 tick
/// 残留限价单) → drain_fills/on_fill(撮合成交先入账) → on_tick 产单 → place_order
/// (市价即时按本 tick 各 pair bar open 成交; 资金不足拒单计数) → drain_fills/on_fill]
/// → on_stop → report_portfolio (策略统计 state_snapshot 透传进报告)。
///
/// `signal_klines` (组合信号模式, 2026-09-09 引入): 美股信号日线 (键 = 原始 pair 名,
/// 装配层按窗口截取), 构造 ctx 后装载 — 组合信号模式下 ctx.klines(pair) 返回按全局
/// tick 时间截断的信号段 (无前视); 空 map = 信号通道关闭 (纯成交轨, 现行为)。
pub fn run_portfolio_backtest(
    config: StrategyConfig,
    initial_balance: Balance,
    ticks: &[Vec<(String, Kline)>],
    strategy: &mut dyn Strategy,
    signal_klines: HashMap<String, Vec<Kline>>,
) -> BacktestReport {
    let mut ctx = BacktestContext::new(config, initial_balance);
    ctx.set_signal_klines(signal_klines);
    strategy.on_init(&mut ctx);

    for bars in ticks {
        ctx.step_portfolio(bars);
        // 时序保真: 与 run_backtest 同步 —— 撮合成交先于决策入账 (032 复审根因 B)。
        // 034: on_fill 返回的订单立即下单并继续派发 (事件驱动闭环, 空返回 = 旧行为)。
        settle_orders(&mut ctx, strategy, Vec::new(), 0);
        let orders = strategy.on_tick(&mut ctx);
        settle_orders(&mut ctx, strategy, orders, 0);
    }

    // 与 run_backtest 对齐 (061): 收尾回调 on_stop 先跑, 策略统计透传进报告。
    strategy.on_stop(&mut ctx);
    let mut report = ctx.report_portfolio();
    report.strategy_logs = strategy.take_logs();
    report.strategy_stats = strategy.state_snapshot();
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use ricow_core::{OrderAction, OrderRequest, OrderSide, OrderType};
    use rust_decimal::prelude::ToPrimitive;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn kline(day: i64, open: i64, close: i64) -> Kline {
        Kline {
            open_time: chrono::DateTime::from_timestamp_millis(day * 86_400_000).unwrap(),
            open: Decimal::from(open),
            high: Decimal::from(open.max(close) + 1),
            low: Decimal::from(open.min(close) - 1),
            close: Decimal::from(close),
            volume: dec!(1000),
            close_time: chrono::DateTime::from_timestamp_millis(day * 86_400_000 + 1).unwrap(),
        }
    }

    fn strategy_config() -> StrategyConfig {
        StrategyConfig {
            name: "bsm-runner".into(),
            strategy_type: "test".into(),
            enabled: true,
            exchange: "binance".into(),
            params: Default::default(),
            dry_run_started_at: None,
            live_enabled: false,
            market: "spot".into(),
            position_mode: "one-way".into(),
            backtest: None,
        }
    }

    fn kline_at(ms: i64, open: i64) -> Kline {
        Kline {
            open_time: chrono::DateTime::from_timestamp_millis(ms).unwrap(),
            open: Decimal::from(open),
            high: Decimal::from(open),
            low: Decimal::from(open),
            close: Decimal::from(open),
            volume: dec!(1),
            close_time: chrono::DateTime::from_timestamp_millis(ms + 1).unwrap(),
        }
    }

    /// 盘中 tick 生成: 按 interval 边界分桶, 桶内确定性排序; 日线路径不受影响。
    #[test]
    fn build_interval_ticks_buckets_by_interval_and_orders_pairs() {
        let ms15 = 900_000_i64;
        let mut m: HashMap<String, Vec<Kline>> = HashMap::new();
        m.insert("ABUSDT".into(), (0..8).map(|i| kline_at(i * ms15, 100 + i)).collect());
        m.insert("BBUSDT".into(), (2..8).map(|i| kline_at(i * ms15, 200 + i)).collect());
        let t = build_interval_ticks(&m, ms15);
        assert_eq!(t.len(), 8, "每个 15m 桶一个 tick");
        assert_eq!(t[0].len(), 1, "首桶只有 ABUSDT");
        assert_eq!(t[2].len(), 2, "第 2 桶起两只都有");
        assert_eq!(t[2][0].0, "ABUSDT", "桶内按 pair 名排序 (确定性)");
        assert_eq!(t[2][1].0, "BBUSDT");
        // 同一 UTC 日内的 8 根 15m bar → 日线口径仍折成 1 个 tick (回归: 旧路径零改动)
        assert_eq!(build_daily_ticks(&m).len(), 1);
    }

    fn balance(initial: i64) -> Balance {
        Balance { asset: "USDT".into(), free: Decimal::from(initial), locked: Decimal::ZERO }
    }

    // ---- 测试用 Rust 策略 (070: 引擎测试不依赖任何脚本运行时) ----

    /// 名单型轮动 (组合冒烟): plan[tick] = 目标名单, truth-based diff 先卖后买,
    /// 预算 = min(E'/5, cash/m) 净回笼口径 —— 与旧脚本冒烟语义一致。
    struct RotationStrategy {
        plan: Vec<Vec<String>>,
        pool: Vec<String>,
        tick: usize,
    }
    impl Strategy for RotationStrategy {
        fn on_init(&mut self, _ctx: &mut dyn Context) {}
        fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
            self.tick += 1;
            let targets: Vec<String> = self.plan.get(self.tick - 1).cloned().unwrap_or_default();
            let mut orders = Vec::new();
            // 先卖: 池内持有但不在目标名单 → 全平 (reduce_only)。
            for p in &self.pool {
                let sz = ctx
                    .position_directional(p, OrderSide::Buy)
                    .map(|x| x.size)
                    .unwrap_or(Decimal::ZERO);
                if sz > Decimal::ZERO && !targets.contains(p) {
                    let mut o = OrderRequest::new_market(p.clone(), OrderSide::Sell, sz);
                    o.reduce_only = true;
                    orders.push(o);
                }
            }
            // 后买: 目标名单内未持有 → 按预算市价建仓。
            let newcomers: Vec<String> = self
                .pool
                .iter()
                .filter(|p| {
                    targets.contains(p)
                        && ctx
                            .position_directional(p, OrderSide::Buy)
                            .map(|x| x.size)
                            .unwrap_or(Decimal::ZERO)
                            <= Decimal::ZERO
                })
                .cloned()
                .collect();
            let m = newcomers.len();
            if m > 0 {
                let cash = ctx.balance("USDT").and_then(|d| d.to_f64()).unwrap_or(0.0);
                let per = (cash / 5.0).min(cash / m as f64) * 0.9999;
                for p in &newcomers {
                    if let Some(px) = ctx.price(p).and_then(|d| d.to_f64()) {
                        if px > 0.0 {
                            let size = Decimal::from_f64_retain(per / px).unwrap();
                            orders.push(OrderRequest::new_market(p.clone(), OrderSide::Buy, size));
                        }
                    }
                }
            }
            orders
        }
    }

    #[test]
    fn test_build_daily_ticks_gap_alignment() {
        // 三标的起始/停牌不同: A 全程; B 晚上市 (day2 起); C day2 停牌。
        // day1 = 2026-09-01, day2 = 09-02, day3 = 09-03。
        let mut by_pair: HashMap<String, Vec<Kline>> = HashMap::new();
        by_pair.insert(
            "AAPLUSDT".into(),
            vec![kline(1, 100, 101), kline(2, 101, 102), kline(3, 102, 103)],
        );
        by_pair.insert("TSLABUSDT".into(), vec![kline(2, 200, 201), kline(3, 201, 202)]);
        by_pair.insert("NVDABUSDT".into(), vec![kline(1, 50, 51), kline(3, 52, 53)]);

        let ticks = build_daily_ticks(&by_pair);
        assert_eq!(ticks.len(), 3, "三个 UTC 日各一个 tick");
        let days: Vec<Vec<String>> = ticks
            .iter()
            .map(|t| {
                let mut ps: Vec<String> = t.iter().map(|(p, _)| p.clone()).collect();
                ps.sort();
                ps
            })
            .collect();
        assert_eq!(days[0], vec!["AAPLUSDT", "NVDABUSDT"], "day1: A + C");
        assert_eq!(days[1], vec!["AAPLUSDT", "TSLABUSDT"], "day2: A + B (C 停牌缺席)");
        assert_eq!(days[2], vec!["AAPLUSDT", "NVDABUSDT", "TSLABUSDT"], "day3 全在");
        // 同日多根防御: 追加一根同日 bar → 取最后一根。
        by_pair.get_mut("AAPLUSDT").unwrap().push(kline(3, 103, 110));
        let ticks = build_daily_ticks(&by_pair);
        let last_day = &ticks[2];
        let aapl = last_day.iter().find(|(p, _)| p == "AAPLUSDT").unwrap();
        assert_eq!(aapl.1.close, dec!(110), "同日多根取当日最后一根");
    }

    #[test]
    fn test_run_portfolio_two_pairs_match_and_route() {
        // 端到端 (Rust 策略驱动): 名单 [TSLA] tick2 → 建 TSLA; [TSLA, NVDA]
        // tick3 → 留存 TSLA + 买入 NVDA。断言撮合按 pair 路由、成交价 = 本 tick open
        // (非前视)、预算净回笼口径零拒单。
        let initial = balance(100_000);
        let mut s = RotationStrategy {
            plan: vec![
                vec![],
                vec!["TSLABUSDT".into()],
                vec!["TSLABUSDT".into(), "NVDABUSDT".into()],
            ],
            pool: vec!["TSLABUSDT".into(), "NVDABUSDT".into()],
            tick: 0,
        };

        // 3 tick 日历; TSLA tick2 open=100 close=200 (大幅拉升, 防"按 close 成交"静默前视)。
        let ticks = vec![
            vec![
                ("TSLABUSDT".to_string(), kline(1, 90, 91)),
                ("NVDABUSDT".to_string(), kline(1, 200, 201)),
            ],
            vec![
                ("TSLABUSDT".to_string(), kline(2, 100, 200)),
                ("NVDABUSDT".to_string(), kline(2, 201, 202)),
            ],
            vec![
                ("TSLABUSDT".to_string(), kline(3, 200, 205)),
                ("NVDABUSDT".to_string(), kline(3, 205, 210)),
            ],
        ];

        let report = run_portfolio_backtest(
            strategy_config(),
            initial,
            &ticks,
            &mut s,
            HashMap::new(), // 空信号 map = 纯成交轨 (现行为)
        );

        assert_eq!(report.total_bars, 3);
        assert_eq!(report.rejected_count, 0, "无资金不足拒单");
        assert_eq!(report.fills.len(), 2, "TSLA tick2 建仓 + NVDA tick3 建仓");
        let tsla_fill =
            report.fills.iter().find(|f| f.pair == "TSLABUSDT").expect("TSLA 成交必须存在");
        // 成交价 = tick2 (建仓日) open=100 附近 (滑点内), 而非 close=200 — 前视防护断言。
        let tsla_price = tsla_fill.fill_price.to_f64().unwrap();
        assert!(
            (tsla_price - 100.0).abs() < 1.0,
            "TSLA 成交价应≈tick2 open 100, 实得 {tsla_price} (若≈200 即静默前视)"
        );
        let nvda_fill =
            report.fills.iter().find(|f| f.pair == "NVDABUSDT").expect("NVDA 成交必须存在");
        let nvda_price = nvda_fill.fill_price.to_f64().unwrap();
        assert!(
            (nvda_price - 205.0).abs() < 1.0,
            "NVDA 成交价应≈tick3 open 205, 实得 {nvda_price}"
        );
        // 组合估值: 预算 = min(E/5, cash/m) ≈ 每新进 20k (E/5 主导)。
        // TSLA 建仓 ~20k @100 → 期末 @205 ≈ 41k; NVDA 建仓 ~16k @205 → 期末
        // @210 ≈ 16.4k; 现金 ≈ 64k ⇒ 权益 ≈ 121k (价格故意大涨以验前视, 非泡沫)。
        let fe = report.final_equity.to_f64().unwrap();
        assert!(fe > 110_000.0 && fe < 130_000.0, "期末权益异常 (期望≈121k): {fe}");
        assert_eq!(report.fills[0].pair, "TSLABUSDT", "先建 TSLA 后建 NVDA (名单序)");
    }

    /// 拒单/撤单回传观测: 记录最近一次 on_order_update 状态。
    type RecorderFn = Box<dyn FnMut(&mut dyn Context, usize) -> Vec<OrderRequest> + Send + Sync>;
    struct UpdateRecorder {
        script: RecorderFn,
        tick: usize,
        seen: Option<String>,
        stats: Vec<(String, String)>,
    }
    impl Strategy for UpdateRecorder {
        fn on_init(&mut self, _ctx: &mut dyn Context) {}
        fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
            self.tick += 1;
            (self.script)(ctx, self.tick)
        }
        fn on_order_update(&mut self, _ctx: &mut dyn Context, upd: ricow_core::OrderUpdate) {
            self.seen = Some(upd.status.to_string());
        }
        fn state_snapshot(&self) -> Vec<(String, String)> {
            let mut v = self.stats.clone();
            if let Some(s) = &self.seen {
                v.push(("seen_status".into(), s.clone()));
            }
            v
        }
    }

    #[test]
    fn test_rejected_order_visible_to_strategy() {
        // 审计 #3: 拒单必须回传策略。一笔巨额买单 → 资金不足拒单 →
        // 引擎经 on_order_update 回传 Rejected。
        let mut s = UpdateRecorder {
            script: Box::new(|_ctx, _tick| {
                vec![OrderRequest::new_market("TSLABUSDT", OrderSide::Buy, Decimal::from(999_999))]
            }),
            tick: 0,
            seen: None,
            stats: Vec::new(),
        };
        let cfg = strategy_config();
        let initial = balance(1_000);
        let ticks = vec![vec![("TSLABUSDT".to_string(), kline(1, 100, 101))]];

        let report = run_portfolio_backtest(cfg, initial, &ticks, &mut s, HashMap::new());

        assert_eq!(report.rejected_count, 1, "巨额买单必被资金不足拒单");
        assert_eq!(s.seen.as_deref(), Some("rejected"), "拒单必须经 on_order_update 回传");
    }

    /// 期末强平 + state_snapshot 透传观测策略。
    struct OpenAndHold {
        bought: bool,
        stats: Vec<(String, String)>,
    }
    impl Strategy for OpenAndHold {
        fn on_init(&mut self, ctx: &mut dyn Context) {
            ctx.need_klines("primary", "1d", 1);
        }
        fn on_tick(&mut self, _ctx: &mut dyn Context) -> Vec<OrderRequest> {
            if !self.bought {
                self.bought = true;
                return vec![OrderRequest::new_market("TSLABUSDT", OrderSide::Buy, dec!(1))];
            }
            Vec::new()
        }
        fn on_stop(&mut self, _ctx: &mut dyn Context) {
            self.stats.push(("stat_hello".into(), "world".into()));
        }
        fn state_snapshot(&self) -> Vec<(String, String)> {
            self.stats.clone()
        }
    }
    impl OpenAndHold {
        fn new() -> Self {
            Self { bought: false, stats: Vec::new() }
        }
    }

    #[test]
    fn test_run_backtest_close_at_end_and_strategy_stats_passthrough() {
        // 032+ 可观测性: run_backtest(close_at_end=true) 收尾强平 + on_stop 的统计
        // 经 report.strategy_stats 透传 (引擎只搬运 key-value, 不解释键名)。
        let mut s = OpenAndHold::new();
        let mut cfg = strategy_config();
        cfg.params.insert("pair".into(), ricow_strategy::ConfigValue::String("TSLABUSDT".into()));
        let klines = vec![kline(1, 100, 101), kline(2, 101, 102)];
        let report = run_backtest(cfg, balance(100_000), &klines, &mut s, true);
        // 期末强平: 开多 1 手后收尾平掉 → 报告标注 applied, 且末尾多一笔平仓 fill。
        assert!(report.close_at_end_applied, "close_at_end=true 应触发期末强平标注");
        // 策略统计透传: on_stop 写入的键应出现在 strategy_stats。
        let hello =
            report.strategy_stats.iter().find(|(k, _)| k == "stat_hello").map(|(_, v)| v.clone());
        assert_eq!(hello.as_deref(), Some("world"), "strategy_stats 应透传 on_stop 写入的键");
    }

    #[test]
    fn test_cancelled_order_visible_to_strategy() {
        // 审计 #3 (撤单路径): 策略先挂限价买单(不成交), 下一 tick 撤单 → 引擎经
        // on_order_update 回传 Cancelled。
        let mut s = UpdateRecorder {
            script: Box::new(|_ctx, tick| match tick {
                1 => vec![OrderRequest::new_limit("TSLABUSDT", OrderSide::Buy, dec!(50), dec!(1))],
                2 => vec![OrderRequest {
                    pair: "TSLABUSDT".into(),
                    side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                    price: None,
                    size: Decimal::ZERO,
                    reduce_only: false,
                    position_side: None,
                    action: OrderAction::CancelPending,
                    time_in_force: None,
                    replace: None,
                    client_order_id: String::new(),
                }],
                _ => Vec::new(),
            }),
            tick: 0,
            seen: None,
            stats: Vec::new(),
        };
        let cfg = strategy_config();
        let initial = balance(1_000);
        // 两个 tick: 第一个挂限价买单(价 50 < 现价 100, 挂单不成交), 第二个撤单。
        let ticks = vec![
            vec![("TSLABUSDT".to_string(), kline(1, 100, 101))],
            vec![("TSLABUSDT".to_string(), kline(2, 100, 101))],
        ];

        let report = run_portfolio_backtest(cfg, initial, &ticks, &mut s, HashMap::new());

        assert_eq!(report.fills.len(), 0, "限价买单价 50 低于现价 100, 不应成交");
        assert_eq!(s.seen.as_deref(), Some("cancelled"), "撤单必须经 on_order_update 回传");
    }

    // ------------------------------------------------------------------
    // 034 事件驱动决策: on_fill 可返回订单, 引擎"成交→决策→挂单"零节流闭环
    // ------------------------------------------------------------------

    /// 工具: 单标的 Rust 回测 (3 根等价 bar, 现价恒 100)。
    fn run_strategy(mut s: impl Strategy) -> ricow_strategy::BacktestReport {
        let cfg = strategy_config();
        let klines: Vec<Kline> = (1..=3).map(|d| kline(d, 100, 100)).collect();
        run_backtest(cfg, balance(100_000), &klines, &mut s, false)
    }

    /// 034 R1/R2: on_fill 返回的订单立即下单, 新成交在同一 bar 内继续派发。
    /// 买 → on_fill 返还市价卖 → 同 bar 卖成交 → on_fill(卖) 不再返还 → 恰 2 笔。
    struct FillChain {
        flag: bool,
    }
    impl Strategy for FillChain {
        fn on_init(&mut self, _ctx: &mut dyn Context) {}
        fn on_tick(&mut self, _ctx: &mut dyn Context) -> Vec<OrderRequest> {
            if !self.flag {
                self.flag = true;
                return vec![OrderRequest::new_market("ETH", OrderSide::Buy, dec!(1))];
            }
            Vec::new()
        }
        fn on_fill(
            &mut self,
            _ctx: &mut dyn Context,
            f: ricow_core::OrderFill,
        ) -> Vec<OrderRequest> {
            if f.side == OrderSide::Buy {
                return vec![OrderRequest::new_market("ETH", OrderSide::Sell, f.fill_size)];
            }
            Vec::new()
        }
    }

    #[test]
    fn on_fill_orders_placed_and_chained_within_bar() {
        let report = run_strategy(FillChain { flag: false });
        assert_eq!(report.fills.len(), 2, "买+卖两笔, 卖单来自 on_fill 同 bar 返回");
        assert_eq!(report.fills[0].side, OrderSide::Buy);
        assert_eq!(report.fills[1].side, OrderSide::Sell);
        // 同 bar 闭环: 两笔成交时间戳都落在第 1 根 bar 内 (逐 bar 驱动下即同 bar)。
        let first_bar_open = chrono::DateTime::from_timestamp_millis(86_400_000).unwrap();
        assert!(
            report.fills.iter().all(|f| f.timestamp < first_bar_open + chrono::Duration::days(1)),
            "两笔成交都应发生在第 1 根 bar 内 (事件驱动, 不等下一根 bar)"
        );
        assert_eq!(report.final_pos_size, Decimal::ZERO, "卖单平掉了买单");
    }

    /// 034 R2 深度封顶: "成交即市价反手"的病态策略在 MAX_FILL_DECISION_DEPTH 处停止,
    /// 不死循环。首笔(on_tick)成交触发链: 深度 0..8 各派发一笔 = 恰 9 笔。
    struct AlwaysFlip {
        flag: bool,
    }
    impl Strategy for AlwaysFlip {
        fn on_init(&mut self, _ctx: &mut dyn Context) {}
        fn on_tick(&mut self, _ctx: &mut dyn Context) -> Vec<OrderRequest> {
            if self.flag {
                return Vec::new();
            }
            self.flag = true;
            vec![OrderRequest::new_market("ETH", OrderSide::Buy, dec!(0.001))]
        }
        fn on_fill(
            &mut self,
            _ctx: &mut dyn Context,
            _f: ricow_core::OrderFill,
        ) -> Vec<OrderRequest> {
            vec![OrderRequest::new_market("ETH", OrderSide::Buy, dec!(0.001))]
        }
    }

    #[test]
    fn on_fill_recursion_depth_is_capped() {
        let report = run_strategy(AlwaysFlip { flag: false });
        assert_eq!(
            report.fills.len() as u32,
            MAX_FILL_DECISION_DEPTH + 1,
            "病态递归应在深度上限处封顶 (0..MAX 各一笔), 之后停止派发"
        );
    }
}
