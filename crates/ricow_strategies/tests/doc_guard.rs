//! 策略说明文档守卫: `specs/strategies/<id>.md` 必须补齐该策略 manifest 的每个参数
//! (key 与中文界面名都要出现)。文档欠账 / 改名不同步 → 测试红。
//! 文档唯一树见 specs/constitution.md; 面向界面开发者与产品经理。

use std::path::Path;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[test]
fn every_strategy_has_doc_with_all_manifest_params() {
    let manifests = ricow_strategies::manifests();
    assert!(!manifests.is_empty(), "注册表为空, 守卫会空转假绿");
    for m in manifests {
        let path = format!("{ROOT}/specs/strategies/{}.md", m.id);
        let doc = std::fs::read_to_string(Path::new(&path))
            .unwrap_or_else(|e| panic!("缺少策略说明文档 {path}: {e}"));
        assert!(doc.contains(&m.name), "{} 文档缺策略中文名 `{}`", m.id, m.name);
        for p in &m.params {
            assert!(
                doc.contains(&format!("`{}`", p.key)) || doc.contains(&p.key),
                "{} 文档缺参数 key `{}`",
                m.id,
                p.key
            );
            assert!(
                doc.contains(&p.name),
                "{} 文档缺参数界面名 `{}` (key={})",
                m.id,
                p.name,
                p.key
            );
        }
    }
}

#[test]
fn strategies_index_lists_every_strategy() {
    let idx = std::fs::read_to_string(format!("{ROOT}/specs/strategies/README.md"))
        .expect("缺少 specs/strategies/README.md");
    for m in ricow_strategies::manifests() {
        assert!(idx.contains(&m.id), "索引 README.md 未列出策略 {}", m.id);
    }
}
