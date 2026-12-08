//! 策略装载: 从配置实例化策略。
//!
//! 070 起策略由 Rust 编写: 按 `strategy_type` 经进程装配的工厂注册表
//! ([`ricow_strategy::StrategyResolver`], 具体实现 = `ricow_strategies::Registry`)
//! 路由到策略工厂。引擎不依赖 ricow_strategies, 由调用方在启动时注入。
//!
//! 历史注记 (2026-09-11 下线): 首个组合策略 bs_momentum 已删除 (真实成交轨期望 ≈0,
//! 每 bar spot −0.0198% / futures +0.0367%, 不合格)。组合回测入口与 signal_klines 装载
//! 机制保留在 ricow / ricow_strategy (通用能力, 暂无内置消费者)。

use ricow_core::{CoreError, CoreResult};
use ricow_strategy::{Strategy, StrategyConfig};

/// 根据配置实例化策略 (内置 Rust 策略经注册表路由)。
pub fn load_strategy(config: &StrategyConfig) -> CoreResult<Box<dyn Strategy>> {
    match ricow_strategy::resolver() {
        Some(r) => r.create(&config.strategy_type, config),
        None => Err(CoreError::InvalidArgument(format!(
            "unsupported strategy type: {}",
            config.strategy_type
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(t: &str) -> StrategyConfig {
        StrategyConfig {
            name: "t".into(),
            strategy_type: t.into(),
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

    /// 取错误文本 (Ok 分支 panic; dyn Strategy 无 Debug, 不能用 expect_err)。
    fn err_text(r: CoreResult<Box<dyn Strategy>>) -> String {
        match r {
            Err(e) => e.to_string(),
            Ok(_) => panic!("期望报错, 实际装配成功"),
        }
    }

    #[test]
    fn test_unsupported_type_still_rejected() {
        let err = err_text(load_strategy(&config("nonsense")));
        assert!(err.contains("unsupported strategy type") || err.contains("未知策略"), "{err}");
    }
}
