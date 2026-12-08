#!/usr/bin/env bash
# ricow 安全 / 架构红线门禁 (grep 级, 零依赖, 三平台一致)
#
# 为什么用 grep 而不是单测?
#   这些红线是"结构性"的: 违反它们**不会**让任何单测变红 —— 功能照常工作, 却让安全模型
#   或架构铁律静默失守 (写操作绕过确认门、密钥进日志、引擎里长出策略参数…)。
#   单测覆盖"行为", 本脚本覆盖"形状"。成本趋近于零, 防回归极强。
#
# 用法:
#   bash scripts/ci_grep_gates.sh          # 退出码 0 = 全绿
#
# 070 注: 原红线「AI 工具层零落盘」与「execute_strategy 落盘入口唯一」已随 AI/Web
# 体系整体下线而移除; 策略守卫(参数名不撞引擎保留键)迁移到
# `cargo test -p ricow_strategies --test manifest_guard`。
#
# 新增红线时: 先想清楚"违反它的代价"与"误报概率"。宁可少一条, 不要留一条天天误报的。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 2

FAILED=0
RED=$'\033[31m'
GREEN=$'\033[32m'
DIM=$'\033[2m'
RESET=$'\033[0m'
if [ ! -t 1 ]; then RED=''; GREEN=''; DIM=''; RESET=''; fi

# ---------------------------------------------------------------------------
# 工具: 只取"生产代码"行 (格式 `<文件>\t<行号>\t<内容>`)。
#
# 测试代码用 `#[cfg(test)]` 标注 (块级 `mod tests {}` 或单项 `fn helper()`), 这里按
# 花括号配平整块跳过 —— 红线只约束生产路径, 单测里写临时文件/打日志是正常操作。
# ---------------------------------------------------------------------------
non_test_lines() {
    awk '
        # 数花括号之前先剥掉**字符串字面量与行注释**。
        #
        # 2026-10-18 变异验证抓到的真缺陷: 测试块里只要有一句 `format!("{")`
        # (字符串里的单个 `{`), 朴素的 gsub 计数就会 depth >= 1 且永不回落 ->
        # 该块"永不结束" -> **它后面的整段生产代码被静默吞掉**, 红线全绿。
        # 方向性: 吞掉 = 漏扫 = 假绿, 比"多扫测试代码(误报)"危险得多。
        function strip_noise(s,   out, i, n, ch, ins) {
            out = ""; ins = 0; n = length(s)
            for (i = 1; i <= n; i++) {
                ch = substr(s, i, 1)
                if (ins) {
                    if (ch == "\\") { i++; continue }
                    if (ch == "\"") { ins = 0 }
                    continue
                }
                if (ch == "\"") { ins = 1; continue }
                out = out ch
            }
            sub(/\/\/.*$/, "", out)
            return out
        }
        FNR == 1 { intest = 0; depth = 0; started = 0 }
        {
            if (intest == 0) {
                if ($0 ~ /^[[:space:]]*#\[cfg\(test\)\]/) {
                    intest = 1; depth = 0; started = 0
                    next
                }
                print FILENAME "\t" FNR "\t" $0
                next
            }
            # intest == 1: 整块跳过, 直到花括号配平 (或单个以 ; 结尾的属性项)
            clean = strip_noise($0)
            o = gsub(/\{/, "{", clean)
            c = gsub(/\}/, "}", clean)
            depth += o - c
            if (o > 0) started = 1
            if (started == 1 && depth <= 0) intest = 0
            else if (started == 0 && o == 0 && $0 ~ /;/) intest = 0
        }
    ' "$@"
}

fail() {
    FAILED=1
    printf '%s\n' ""
    printf '%s[红线] %s%s\n' "$RED" "$1" "$RESET"
    printf '  %s\n' "$2"
    printf '%s\n' "$3" | sed 's/^/    /'
    printf '  %s\n' "修: 让生产路径回到红线内, 而不是改本脚本。"
}

pass() { printf '%s[ok]%s %s%s\n' "$GREEN" "$RESET" "$1" "$DIM$2$RESET"; }

ALL_SRC=$(find crates -type f -name '*.rs' -path '*/src/*' | sort)

if [ -z "$ALL_SRC" ]; then
    printf '找不到任何源码 (crates/**/src/**/*.rs) —— 是否在仓库根运行?\n' >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 红线 1: 明文密钥不进日志 / 对话 sink。
#
# 密钥一旦进了 stdout / stderr / tracing, 就会落进日志文件、终端回滚缓冲、Web SSE 流。
# 打印"是否已配置"要用布尔量, 不要打印值本身 (哪怕只打印前几位)。
# ---------------------------------------------------------------------------
hits=$(non_test_lines $ALL_SRC \
    | grep -E '(println!|eprintln!|print!|writeln!|write!|(^|[^a-zA-Z_!])(trace|debug|info|warn|error)![[:space:]]*\(|tracing::(trace|debug|info|warn|error)!)' \
    | grep -iE 'api_?key|apikey|secret|password|private_?key' \
    || true)
if [ -n "$hits" ]; then
    fail "明文密钥不得进入日志 / 输出" \
        "打印是否已配置请用布尔量, 不要拼接密钥值 (api_key / secret / password …)。" \
        "$hits"
else
    pass "日志零密钥引用" "(全仓 src, 排除 #[cfg(test)])"
fi

# ---------------------------------------------------------------------------
# 红线 2: 主干不留调试残留。
# ---------------------------------------------------------------------------
hits=$(non_test_lines $ALL_SRC | grep -E '\bdbg!\(|\btodo!\(|\bunimplemented!\(' || true)
if [ -n "$hits" ]; then
    fail "主干不得残留 dbg! / todo!() / unimplemented!()" \
        "未实现的路径要么返回可读错误, 要么根本不该合入。" \
        "$hits"
else
    pass "无调试残留" "(dbg! / todo! / unimplemented!)"
fi

# ---------------------------------------------------------------------------
# 红线 3: 生产代码不得对 `Instant` 做裸减法 (`instant - duration`)。
#
# `Instant` 的零点 = 平台单调时钟起点 (Windows 锚在系统启动时刻)。任何 `instant - d`
# 在"当前时刻距零点不足 d"时都会 **panic**: `overflow when subtracting duration from
# instant`(std time.rs)。2026-10-06 windows-latest 的 CI 就是这么红的 —— runner 刚开机
# 几分钟, `Instant::now() - 15min` 直接下溢。
# 正确写法: `checked_sub` / `checked_duration_since` / `saturating_duration_since`,
# 或改用 `Option<Instant>` 表达"还没到点"。
# ---------------------------------------------------------------------------
hits=$(non_test_lines $ALL_SRC \
    | awk -F'\t' '{ code=$3; sub(/^[[:space:]]*/, "", code); if (substr(code,1,2) != "//") print }' \
    | grep -E 'Instant::now\(\)[[:space:]]*-' \
    || true)
if [ -n "$hits" ]; then
    fail "生产代码不得对 Instant 做裸减法 (会下溢 panic)" \
        "改用 checked_sub / checked_duration_since / saturating_duration_since, 或用 Option<Instant> 表达'未到点'。" \
        "$hits"
else
    pass "Instant 无裸减法" "(全仓 src, 排除 #[cfg(test)])"
fi

printf '%s\n' ""
if [ "$FAILED" -eq 0 ]; then
    printf '%s安全红线门禁: 全绿%s\n' "$GREEN" "$RESET"
    exit 0
fi
printf '%s安全红线门禁: 未通过 (见上)%s\n' "$RED" "$RESET"
exit 1
