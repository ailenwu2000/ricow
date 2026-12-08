//! 070 DoD: 「新增 Rust 策略 = 新模块 + 注册表一行, 引擎/CLI 零改动」的可执行证明。
//!
//! Dummy 策略**全部定义在本测试文件内**: 实现 `Strategy` + 手写 manifest + 本地
//! `StrategyResolver` 实现, 不触碰引擎/CLI 任何生产代码 —— 装载与回测链路只依赖
//! trait 契约:
//! - [`resolver_create_instantiates_new_strategy_without_engine_changes`][]: 本地
//!   resolver 按契约实例化新类型, 未知类型如实报错;
//! - [`engine_load_strategy_routes_probe_resolver_and_backtest_completes`][]: 经
//!   `ricow_strategy::set_resolver` 装配后, `ricow_engine::load_strategy` 直接路由
//!   新策略, 并用 `run_backtest` 跑 20 根合成 K 线出报告 (不 panic、成交与统计透传)。
//!
//! 另含 `test_registry_manifest_engine_channel_disjoint`: 钉死新策略检查清单第 7 条
//! (参数键不得撞引擎保留键, 见 `specs/strategy-api.md`)。

use std::collections::HashMap;

use ricow_core::{Balance, CoreError, CoreResult, Kline, OrderFill, OrderRequest, OrderSide};
use ricow_strategies::manifest::{ManifestParam, ParamType, StrategyManifest};
use ricow_strategy::{
    is_engine_channel_key, set_resolver, ConfigValue, Context, Strategy, StrategyConfig,
    StrategyResolver,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const DUMMY_TYPE: &str = "dummy_extensibility_probe";
const DUMMY_PAIR: &str = "DUMMYUSDT";

/// Dummy 策略: 首根有价 bar 市价买 1 单位, 之后持有; 只计数成交。
struct Dummy {
    bought: bool,
    fills: u32,
}

impl Strategy for Dummy {
    fn on_init(&mut self, ctx: &mut dyn Context) {
        ctx.need_klines("primary", "1h", 1);
    }
    fn on_tick(&mut self, ctx: &mut dyn Context) -> Vec<OrderRequest> {
        if self.bought {
            return Vec::new();
        }
        if ctx.price(DUMMY_PAIR).is_none() {
            return Vec::new();
        }
        self.bought = true;
        vec![OrderRequest::new_market(DUMMY_PAIR, OrderSide::Buy, dec!(1))]
    }
    fn on_fill(&mut self, _ctx: &mut dyn Context, _fill: OrderFill) -> Vec<OrderRequest> {
        self.fills += 1;
        Vec::new()
    }
    fn state_snapshot(&self) -> Vec<(String, String)> {
        vec![("stat_fills".into(), self.fills.to_string())]
    }
}

/// 手写清单: 参数键全部是纯策略参数, 与引擎保留键零交集 (检查清单第 7 条的示范)。
fn dummy_manifest() -> StrategyManifest {
    StrategyManifest {
        id: DUMMY_TYPE.into(),
        name: "扩展性探针".into(),
        name_en: Some("Extensibility Probe".into()),
        market: "spot".into(),
        summary: "DoD 探针策略: 首根 bar 市价买 1 单位后持有, 仅用于证明新策略零改动扩展".into(),
        summary_en: None,
        description: None,
        description_en: None,
        suitable: None,
        unsuitable: None,
        params: vec![ManifestParam {
            key: "probe_size".into(),
            name: "探针数量".into(),
            name_en: Some("Probe Size".into()),
            ty: ParamType::Float,
            desc: "买入数量 (探针字段, 策略不读取)".into(),
            desc_en: None,
            default: Some(ConfigValue::Float(1.0)),
            required: false,
            options: None,
            group: Some("基础配置".into()),
        }],
        position_mode: None,
        default_leverage: None,
        backtest: None,
    }
}

/// 本地解析器: 与 `ricow_strategies::Registry` 同一契约, 在测试内实现即可被引擎路由。
struct DummyProbeResolver;

impl StrategyResolver for DummyProbeResolver {
    fn create(
        &self,
        strategy_type: &str,
        _config: &StrategyConfig,
    ) -> CoreResult<Box<dyn Strategy>> {
        if strategy_type == DUMMY_TYPE {
            Ok(Box::new(Dummy { bought: false, fills: 0 }))
        } else {
            Err(CoreError::InvalidArgument(format!("未知策略: {strategy_type}")))
        }
    }
}

static PROBE_RESOLVER: DummyProbeResolver = DummyProbeResolver;

fn dummy_config() -> StrategyConfig {
    let mut params = HashMap::new();
    params.insert("pair".into(), ConfigValue::String(DUMMY_PAIR.into()));
    StrategyConfig {
        name: "dummy-probe".into(),
        strategy_type: DUMMY_TYPE.into(),
        enabled: true,
        exchange: "binance".into(),
        params,
        dry_run_started_at: None,
        live_enabled: false,
        market: "spot".into(),
        position_mode: "one-way".into(),
        backtest: None,
    }
}

/// 20 根 1h 合成 K 线 (单调上行, 确定性)。
fn synthetic_klines(n: i64) -> Vec<Kline> {
    const HOUR_MS: i64 = 3_600_000;
    (0..n)
        .map(|i| {
            let base = 100 + i;
            let open_ms = 1_700_000_000_000 + i * HOUR_MS;
            Kline {
                open_time: chrono::DateTime::from_timestamp_millis(open_ms).unwrap(),
                open: Decimal::from(base),
                high: Decimal::from(base + 1),
                low: Decimal::from(base),
                close: Decimal::from(base + 1),
                volume: dec!(1000),
                close_time: chrono::DateTime::from_timestamp_millis(open_ms + HOUR_MS - 1).unwrap(),
            }
        })
        .collect()
}

#[test]
fn resolver_create_instantiates_new_strategy_without_engine_changes() {
    // dyn Strategy 无 Debug, 不能用 expect_err。
    let cfg = dummy_config();
    let _strategy =
        PROBE_RESOLVER.create(DUMMY_TYPE, &cfg).expect("本地 resolver 必须能实例化新策略");
    let err = match PROBE_RESOLVER.create("no_such_strategy", &cfg) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("未知类型应报错"),
    };
    assert!(err.contains("未知策略"), "{err}");
}

#[test]
fn engine_load_strategy_routes_probe_resolver_and_backtest_completes() {
    // 进程级装配 (OnceLock, 首次生效): 注入本地 resolver 后, 引擎装载链路
    // (`ricow_engine::load_strategy` → `ricow_strategy::resolver()`) 直接认识新类型。
    set_resolver(&PROBE_RESOLVER);
    let cfg = dummy_config();
    let mut strategy =
        ricow_engine::load_strategy(&cfg).expect("引擎必须经 trait 契约路由到本地 resolver");

    let balance =
        Balance { asset: "USDT".into(), free: Decimal::from(10_000), locked: Decimal::ZERO };
    let klines = synthetic_klines(20);
    let report = ricow_engine::run_backtest(cfg, balance, &klines, strategy.as_mut(), false);

    assert_eq!(report.total_bars, 20, "报告必须覆盖全部合成 bar");
    assert!(report.total_trades >= 1, "Dummy 首根市价买单应成交");
    assert_eq!(
        report.strategy_stats.iter().find(|(k, _)| k == "stat_fills").map(|(_, v)| v.as_str()),
        Some("1"),
        "state_snapshot 统计必须原样透传进报告"
    );
}

#[test]
fn test_registry_manifest_engine_channel_disjoint() {
    // 新策略检查清单第 7 条: 策略参数键不得撞引擎保留键
    // (`ricow_strategy::is_engine_channel_key` = architecture_guard 保留名单)。
    // `pair` / `interval` 是仅有的两个为 UI 全量可见而声明的展示直通键
    // (默认值回填引擎通道, 见 commands/mod.rs::resolve_builtin); 其余保留键
    // 由引擎经 config 字段 / [backtest] 段注入, 出现在 [[params]] 即是撞车。
    const DISPLAY_PASSTHROUGH: [&str; 2] = ["pair", "interval"];
    let mut manifests = ricow_strategies::manifests();
    manifests.push(dummy_manifest());
    assert!(!manifests.is_empty(), "注册表不应为空");
    for m in &manifests {
        for p in &m.params {
            assert!(
                !is_engine_channel_key(&p.key) || DISPLAY_PASSTHROUGH.contains(&p.key.as_str()),
                "清单 {} 的参数键 `{}` 撞了引擎保留键",
                m.id,
                p.key
            );
        }
    }
}
