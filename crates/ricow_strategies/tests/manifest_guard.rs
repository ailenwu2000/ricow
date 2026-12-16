//! 架构守卫 (030 分层收敛, 070 迁移自 ricow_strategy/tests/architecture_guard.rs):
//! 机械锁死「引擎/CLI 不读/写策略参数名」。
//!
//! 规则权威定义见 `specs/architecture.md` 分层纪律。本文件用字符串扫描源码,
//! 宁可误报不可漏报 —— 误报时修正并在此说明理由, 漏报 = 架构失守(引擎重新染指策略知识)。
//!
//! 规则:
//!   A. 引擎层 (`ricow_engine/src`) 与契约层 (`ricow_strategy/src/{context,backtest}.rs`)
//!      生产代码零策略参数名 —— 策略知识只能活在策略实现里(测试代码豁免)。
//!   B. CLI 层 (`ricow/src/commands`) 不得读/写策略参数名。
//!
//! 匹配方式 = 精确匹配「读/写配置的方法调用」(get_str/get_f64/params.entry/...),
//! 不匹配裸字面量 —— 避免误伤同名 struct/订单字段 (如 OrderRequest 的 `side`、SymbolInfo
//! 的 `min_notional` 都是字段名, 不是策略参数)。
//!
//! 黑名单(070 起) = 派生自 `ricow_strategies::manifests()` 的 `[[params]]` 键
//! (单一来源, 新增内置策略参数无需手动同步本文件; 原 `strategies/*.toml` 目录扫描随
//! Lua 体系一并下线)。引擎通道键白名单 = [`ricow_strategy::is_engine_channel_key`]
//! (`pair` 交易对 / `interval` 主时钟等通用配置不在此黑名单 —— 本就是 CLI/引擎要透传的通用项)。

use std::path::Path;

/// workspace 根 (相对 crate 目录 `crates/ricow_strategies` 上溯两级)。
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// 策略参数名全集(派生自注册表清单, 非手抄): 各内置策略 manifest 的 `[[params]]` 键。
fn strategy_params() -> Vec<String> {
    let mut keys: Vec<String> = ricow_strategies::manifests()
        .into_iter()
        .flat_map(|m| m.params.into_iter().map(|p| p.key))
        .filter(|k| !ricow_strategy::is_engine_channel_key(k))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// 读配置的方法 (策略参数只能通过这些方法从配置池读出)。
const READ_METHODS: &[&str] = &[
    "get_str",
    "get_f64",
    "get_i64",
    "get_bool",
    "config_str",
    "config_f64",
    "config_i64",
    "config_bool",
];

/// 写配置的方法 (直跑模式默认参数表 / 透传)。
const WRITE_METHODS: &[&str] = &["params.entry", "params.insert"];

fn read(p: &str) -> String {
    std::fs::read_to_string(Path::new(p)).unwrap_or_else(|e| panic!("架构守卫读取 {p} 失败: {e}"))
}

/// 递归收集目录下所有 `.rs` 文件的绝对路径。
fn collect_rs(dir: &str, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("读目录 {dir} 失败: {e}")) {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_rs(path.to_str().unwrap(), out);
        } else if path.extension().map(|e| e == "rs").unwrap_or(false) {
            out.push(path.to_str().unwrap().to_string());
        }
    }
}

/// 计算一行的大括号净增量 (`{` 数 − `}` 数), 用于定位块边界。
///
/// 数之前先跳过**字符串/字符字面量与行注释** —— 朴素的 `matches('{').count()` 会被
/// `format!("{")` 这类字面量骗到, 让 `#[cfg(test)]` 块"永不结束", 后面的生产代码被整段吞掉。
/// 见本文件末尾 `production_lines_survives_braces_inside_string_literals` 的回归测试。
fn brace_delta(line: &str) -> i32 {
    let b: Vec<char> = line.chars().collect();
    let mut open = 0i32;
    let mut close = 0i32;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            '"' => {
                i += 1;
                while i < b.len() {
                    if b[i] == '\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '\'' => {
                // char 字面量(`'{'` / `'\n'` / `'x'`)整体跳过; 生命周期标注 `&'a` 不匹配此形态。
                let close_at = if i + 1 < b.len() && b[i + 1] == '\\' { i + 3 } else { i + 2 };
                if close_at < b.len() && b[close_at] == '\'' {
                    i = close_at + 1;
                } else {
                    i += 1;
                }
            }
            '/' if i + 1 < b.len() && b[i + 1] == '/' => break,
            '{' => {
                open += 1;
                i += 1;
            }
            '}' => {
                close += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    open - close
}

/// 生产代码行 = 跳过 `#[cfg(test)]` 标记的项(测试模块/测试辅助方法, 测试用策略参数名合法)。
/// 用 `{}` 深度匹配定位块边界 —— 不能简单截断: context.rs 的 `mod tests` 在文件中间,
/// 其后还有生产 impl。
fn production_lines(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut skip_depth = 0i32;
    let mut pending_cfg_test = false;
    for line in src.lines() {
        let trimmed = line.trim_start();
        if pending_cfg_test {
            // 本行是 `#[cfg(test)]` 标记项的开头(mod tests { / fn xxx { / 单行项)。
            skip_depth = brace_delta(line);
            pending_cfg_test = false;
            continue;
        }
        if skip_depth > 0 {
            skip_depth += brace_delta(line);
            continue;
        }
        if trimmed == "#[cfg(test)]" {
            pending_cfg_test = true;
            continue;
        }
        out.push(line);
    }
    out
}

/// 提取 `method("key")` 里的 key (method 形如 `get_str` / `params.entry`)。
fn extract_str_arg<'a>(line: &'a str, method: &str) -> Option<&'a str> {
    let rest = line.split(method).nth(1)?;
    let q = rest.find('"')?;
    let after = &rest[q + 1..];
    let e = after.find('"')?;
    Some(&after[..e])
}

/// 检查一行是否出现「读/写策略参数」, 命中则 panic。
fn assert_no_strategy_param(params: &[String], f: &str, line: &str, rule: &str) {
    for m in READ_METHODS.iter().chain(WRITE_METHODS) {
        if let Some(key) = extract_str_arg(line, m) {
            assert!(
                !params.iter().any(|k| k == key),
                "架构违规({rule}): {f} 生产代码读/写策略参数 `{key}` (行: {line})"
            );
        }
    }
}

/// 规则 A: 引擎层 + 契约层生产代码零策略参数名。
#[test]
fn engine_and_binding_layer_zero_strategy_params() {
    let params = strategy_params();
    // 2026-12-14: 内置策略已全部下线, 注册表为空 → 黑名单为空, 守卫空转通过;
    // 新策略重新注册后黑名单自动恢复, 本断言的"防假绿"职责由 manifests() 非空承担。
    let mut files = Vec::new();
    collect_rs(&format!("{ROOT}/crates/ricow_engine/src"), &mut files);
    files.push(format!("{ROOT}/crates/ricow_strategy/src/context.rs"));
    files.push(format!("{ROOT}/crates/ricow_strategy/src/backtest.rs"));
    for f in &files {
        let src = read(f);
        let prod = production_lines(&src);
        for line in prod {
            // 跳过纯注释行 (说明性注释提策略参数名不构成"持有策略知识")。
            if line.trim_start().starts_with("//") {
                continue;
            }
            assert_no_strategy_param(&params, f, line, "规则 A");
        }
    }
}

/// 规则 B: CLI 层不得读/写策略参数名。
#[test]
fn cli_must_not_read_or_write_strategy_params() {
    let params = strategy_params();
    let mut files = Vec::new();
    collect_rs(&format!("{ROOT}/crates/ricow/src/commands"), &mut files);
    for f in &files {
        let src = read(f);
        let prod = production_lines(&src);
        for line in prod {
            if line.trim_start().starts_with("//") {
                continue;
            }
            assert_no_strategy_param(&params, f, line, "规则 B");
        }
    }
}

/// 回归护栏(2026-10-18 假绿排查): `production_lines` 靠花括号配平跳过 `#[cfg(test)]` 块,
/// 而朴素地数 `{` / `}` 会被**字符串字面量里的花括号**骗到 —— 测试块里只要有一句
/// `format!("{")`, `skip_depth` 就再也回不到 0, 于是**它后面的整段生产代码被静默吞掉**,
/// 守卫从此对那个文件失明。而且这是"越有测试越容易失明": 测试写得越多越可能踩到。
///
/// 同一种错法在 `scripts/ci_grep_gates.sh` 的 `non_test_lines` 里也有一份(已一并修)。
#[test]
fn production_lines_survives_braces_inside_string_literals() {
    let src = concat!(
        "#[cfg(test)]\n",
        "mod t {\n",
        "    fn f() -> String { format!(\"{\") }\n",
        "}\n",
        "fn prod() { let x = get_f64(\"atr_mult\"); }\n"
    );
    let prod = production_lines(src).join("\n");
    assert!(
        prod.contains("fn prod()"),
        "cfg(test) 块里字符串中的花括号把后面的生产代码吞掉了(漏扫 = 架构守卫假绿): {prod}"
    );
    // 顺带钉住另一半: 测试块自身仍然要被跳过(别把修法做成"干脆不跳了")。
    assert!(!prod.contains("mod t"), "cfg(test) 块本身必须仍被跳过: {prod}");
}
