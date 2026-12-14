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
        let ids = ids();
        assert!(!ids.is_empty(), "注册表不应为空");
        assert!(ids.contains(&"lock_grid_futures"));
        assert!(ids.contains(&"neutral_grid_futures"));
        assert!(ids.contains(&"shannon_one_way_grid_futures"));
        assert!(ids.contains(&"shannon_two_way_grid_futures"));
    }
}
