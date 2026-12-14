//! 内置 Rust 策略工厂注册表 (070)。
//!
//! 新增策略 DoD: ① 本 crate 新模块(实现 `Strategy` + 声明 manifest) ② [`BUILTIN`] 加一行。
//! 引擎/CLI/守卫/界面适配层零改动。

use crate::manifest::StrategyManifest;
use ricow_core::{CoreError, CoreResult};
use ricow_strategy::{Strategy, StrategyConfig, StrategyResolver};

/// 一条注册项: manifest 构造器 + 策略工厂。
pub struct StrategyDef {
    pub manifest: fn() -> StrategyManifest,
    pub create: fn(&StrategyConfig) -> CoreResult<Box<dyn Strategy>>,
}

/// 内置策略表 (id 全局唯一, 升序无关)。
static BUILTIN: &[(&str, StrategyDef)] = &[
    (
        "lock_grid_futures",
        StrategyDef {
            manifest: crate::lock_grid_futures::manifest,
            create: crate::lock_grid_futures::create,
        },
    ),
    (
        "neutral_grid_futures",
        StrategyDef {
            manifest: crate::neutral_grid::manifest,
            create: crate::neutral_grid::create,
        },
    ),
    (
        "shannon_one_way_grid_futures",
        StrategyDef {
            manifest: crate::shannon_one_way_grid::manifest,
            create: crate::shannon_one_way_grid::create,
        },
    ),
    (
        "shannon_two_way_grid_futures",
        StrategyDef {
            manifest: crate::shannon_two_way_grid::manifest,
            create: crate::shannon_two_way_grid::create,
        },
    ),
];

/// 按 id 查注册项。
pub fn find(id: &str) -> Option<&'static StrategyDef> {
    BUILTIN.iter().find(|(bid, _)| *bid == id).map(|(_, def)| def)
}

/// 全部内置 id。
pub fn ids() -> Vec<&'static str> {
    BUILTIN.iter().map(|(id, _)| *id).collect()
}

/// 全部 manifest(注册顺序)。
pub fn manifests() -> Vec<StrategyManifest> {
    BUILTIN.iter().map(|(_, def)| (def.manifest)()).collect()
}

/// 注册表解析器: 交给 `ricow_strategy::set_resolver` 装配进引擎装载链路。
pub struct Registry;

impl StrategyResolver for Registry {
    fn create(&self, strategy_type: &str, config: &StrategyConfig) -> CoreResult<Box<dyn Strategy>> {
        match find(strategy_type) {
            Some(def) => (def.create)(config),
            None => Err(CoreError::InvalidArgument(format!(
                "未知策略: {strategy_type} (内置 Rust 策略: {})",
                ids().join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DoD 锚点: id 唯一 + manifest.id 与注册 id 一致 + market 合法。
    #[test]
    fn test_registry_manifest_consistency() {
        let mut seen = std::collections::HashSet::new();
        for (id, def) in BUILTIN {
            assert!(seen.insert(*id), "注册表 id 重复: {id}");
            let m = (def.manifest)();
            assert_eq!(m.id, *id, "manifest.id 与注册 id 不一致");
            assert!(m.market == "spot" || m.market == "futures", "{id} market 非法");
            assert!(m.params.iter().all(|p| !p.key.is_empty()), "{id} 有参数缺 key");
        }
    }
}
