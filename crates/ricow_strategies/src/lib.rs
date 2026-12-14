//! ricow Rust 内置策略库 (070)。
//!
//! 三层职责:
//! - [`manifest`]: 策略清单类型 (表现层元数据, 从 bin crate 下沉至此, 供 CLI/界面链接);
//! - [`registry`]: 工厂注册表 (id → manifest + 构造器), 实现 `ricow_strategy::StrategyResolver`;
//! - 各策略模块: 纯 Rust 的 `Strategy` 实现。
//!
//! 新增策略 DoD = 新模块 + 注册表一行, 引擎/CLI/守卫零改动。

pub mod lock_grid_futures;
pub mod manifest;
pub mod neutral_grid;
pub mod registry;
pub mod shannon_one_way_grid;
pub mod shannon_two_way_grid;

pub use manifest::{ManifestParam, ParamType, StrategyManifest};
pub use registry::{Registry, StrategyDef, find, ids, manifests};
