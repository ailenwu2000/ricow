//! 策略工厂解析器 (070)。
//!
//! 引擎按 `strategy_type` 实例化策略时, Rust 内置策略经此 trait 路由——
//! 具体实现在 `ricow_strategies::Registry`(工厂注册表)。依赖方向:
//! `ricow_strategies → ricow_strategy ← ricow_engine`, 引擎不感知具体策略。
//!
//! 进程装配: bin 启动时调用 [`set_resolver`] 注入注册表 (OnceLock, 首次生效)。

use crate::{Strategy, StrategyConfig};
use ricow_core::CoreResult;
use std::sync::OnceLock;

/// 按 `strategy_type` 实例化 Rust 策略。
pub trait StrategyResolver: Send + Sync {
    /// 实例化; 不认识的 type 返回 `Err`(调用方 loader 决定回退文案)。
    fn create(&self, strategy_type: &str, config: &StrategyConfig) -> CoreResult<Box<dyn Strategy>>;
}

static RESOLVER: OnceLock<&'static dyn StrategyResolver> = OnceLock::new();

/// 注入进程级解析器(重复调用静默忽略首次值——多测试并行下不 panic)。
pub fn set_resolver(r: &'static dyn StrategyResolver) {
    let _ = RESOLVER.set(r);
}

/// 当前进程解析器, 未装配返回 `None`。
pub fn resolver() -> Option<&'static dyn StrategyResolver> {
    RESOLVER.get().copied()
}
