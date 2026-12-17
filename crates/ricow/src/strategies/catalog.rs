//! 策略目录 (070 收敛): `ricow_strategies` 注册表的**薄视图**。
//!
//! 历史 (031–069): 本模块曾扫描 `strategies/` 目录 (内置 include_str! + 用户 .lua/.toml),
//! 做去重/审计/运行门禁。070 起策略由 Rust 编写、编译进 `ricow_strategies` crate,
//! 磁盘策略目录扫描整体下线 —— 这里只剩 id 清单, 供 CLI 报错文案与帮助展示。

/// 全部内置策略 id (注册表顺序)。
pub fn ids() -> Vec<&'static str> {
    ricow_strategies::ids()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_matches_registry() {
        // 目录视图与注册表同源 (ricow_strategies::ids)。
        // 2026-12-17: 新策略 `pmm_simple_futures` 注册 (081), 注册表恢复非空。
        let ids = ids();
        assert!(ids.contains(&"pmm_simple_futures"), "注册表应含 pmm_simple_futures: {ids:?}");
        assert_eq!(ids.len(), ricow_strategies::manifests().len(), "id 与清单数量一致");
    }
}
