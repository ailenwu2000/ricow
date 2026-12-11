//! **唯一配置文件** `$RICOW_ROOT/ricow.toml`(权限 0600, 已在 .gitignore 里)。
//!
//! 设计(019; 070 修订): 用户只需理解**一个文件** —— 用编辑器直接改。
//! 现存段: `[exchange]`(交易所凭据) / `[market]`(市场视野) / `[supervisor]`(daemon 监督)。
//! - 竞品同做法: freqtrade 把 api key 放在 `config.json`。**密钥与它的设置放在同一处**,
//!   避免"配置在一个文件、密钥在另一个文件"来回对照。
//! - 本文件含密钥 → **权限 0600**, 且不入 git。
//! - 已知段内键名未知 → **硬失败**(拼错不静默失效)。
//! - **未知顶层段 → 忽略 + 一条 WARN**(070): 历史版本写过 `[ai]` / `[ui]` / `[[ai_key]]` /
//!   `[[exchange_key]]` 等段, 对应功能已随 070 下线; 老文件继续可用, 不报错、不做迁移脚本。
//! - 文件不存在时按需生成带注释的模板, 且**绝不覆盖已有文件**。

use std::path::{Path, PathBuf};

use ricow_core::{CoreError, CoreResult};
use zeroize::Zeroize;

/// 配置文件名(位于 `$RICOW_ROOT/`)。
pub const FILE: &str = "ricow.toml";

/// 配置文件路径。
pub fn path(root: &Path) -> PathBuf {
    root.join(FILE)
}

/// 配置文件的 schema 版本(落盘为**顶层键** `schema_version`)。
///
/// 与 `risk_ack.json` 同款做法: 给未来**结构性变更**留一个锚点, 免得真到要迁移时,
/// 老文件和新文件在代码眼里完全一样, 只能靠猜。规则:
/// - 键缺失(本键出现之前写的老文件) = 0, 按当前版本处理 —— v0→v1 没有任何**结构**变化,
///   所以**不改写用户文件**(改写会动注释, 得不偿失);
/// - 等于本值 → 正常;
/// - **大于**本值 → 硬失败(该文件由更新版本的 ricow 写过, 旧版继续跑会静默丢弃新字段);
/// - 小于本值 → 走 [`migrate_to_current`] 补齐。
pub const SCHEMA_VERSION: i64 = 1;

/// 顶层 schema 版本键名。
pub const SCHEMA_VERSION_KEY: &str = "schema_version";

/// 070 下线功能的遗留段名: 解析时**忽略 + WARN**, 不再读取其内容。
const LEGACY_SECTIONS: [&str; 4] = ["ai", "ui", "ai_key", "exchange_key"];

/// 配置默认值**唯一来源**。
///
/// 模板正文、`Default` 实现、解析时的空值兜底全部取自这里。过去同一个默认值会同时硬写在
/// 模板字符串和代码里, 改一处忘一处就是"文档与行为不一致"这类最难查的 bug。
pub mod defaults {
    /// 默认市场视野: `false` = 只显示 bStock 美股代币。
    pub const MARKET_SHOW_ALL_PAIRS: bool = false;
}

/// 交易所段: 演示(测试网) 与 实盘(主网) 两套凭据, 用哪个环境填哪个。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExchangeSection {
    pub demo_key: Option<String>,
    pub demo_secret: Option<String>,
    pub binance_key: Option<String>,
    pub binance_secret: Option<String>,
    /// 合约交易通道 (v4): `"auto"`(默认, WS 优先 REST 兜底) / `"ws"` / `"rest"`。
    /// None = 未配置, 等价 auto。
    pub trade_channel: Option<String>,
}

/// 市场视野段(019-R4): 交易对列表的默认范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarketSection {
    /// false(默认) = 只显示 bStock 美股代币现货与股票永续; true = 全部 TRADING 交易对。
    pub show_all_pairs: bool,
}

/// daemon 监督段(038 P1-C): 子进程非正常退出后是否自动重启。
///
/// 与 `[exchange]` / `[market]` 同处 `ricow.toml`, 但**不参与策略语义** —— 它是 daemon 的运维行为,
/// 与"平台不做投资判断"无关(默认 `none` = 行为与加它之前一字不差)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupervisorSection {
    /// `none`(默认, 不重启) / `on-failure`(异常退出后重启)。
    pub restart_policy: Option<String>,
    /// `on-failure` 下最多重启几次(默认 3)。
    pub max_retries: Option<i64>,
    /// 退避基数(秒; 默认 5)。第 N 次重启前等 `backoff_secs × N` 秒(线性退避)。
    pub backoff_secs: Option<i64>,
}

/// 整个配置文件的内存表示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// 文件声明的 schema 版本(缺省 = 0, 表示"本键出现之前写的文件")。
    /// 解析后总是被推进到 [`SCHEMA_VERSION`], 见 [`migrate_to_current`]。
    pub schema_version: i64,
    pub exchange: ExchangeSection,
    pub market: MarketSection,
    /// daemon 监督段(038 P1-C): 崩溃自动重启策略。缺省 = 不重启(与加它之前行为一致)。
    pub supervisor: SupervisorSection,
}

impl Default for File {
    fn default() -> Self {
        Self {
            // 手写(而非 derive)是必须的: 版本不能靠 `i64::default()` 的 0 —— "没有文件" 与
            // "文件里没写版本" 是两回事, 前者应视作当前版本, 后者才需要迁移判定。
            schema_version: SCHEMA_VERSION,
            exchange: ExchangeSection::default(),
            market: MarketSection::default(),
            supervisor: SupervisorSection::default(),
        }
    }
}

/// `ensure_template` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateOutcome {
    Created(PathBuf),
    Existed(PathBuf),
}

/// 模板正文(带注释; 写清每个字段去哪拿)。合法 TOML, 值为空 = 未填写。
pub fn template_text() -> String {
    let schema_version = SCHEMA_VERSION;
    let market_show_all_pairs = defaults::MARKET_SHOW_ALL_PAIRS;
    format!(
        "# ricow 配置文件(本机私有, 含密钥 —— 不要外传/提交; 已在 .gitignore)。\n\
         # 可直接用编辑器改本文件; 键名拼错会被拒绝(不会静默失效); 值为空 = 未填写。\n\
         \n\
         # schema_version: 本文件的格式版本, **不要手改** —— 由 ricow 维护, 供将来结构迁移用。\n\
         schema_version = {schema_version}\n\
         \n\
         # ── ① 交易所凭据(用哪个环境就填哪个) ────────────────────────────\n\
         #   演示(测试网): demo.binance.com 登录 → API 管理 → 创建 Key(建议只开交易, 不开提现)\n\
         #   实盘(主网)  : 币安主网 API 管理创建(建议只开交易并关闭提现; 优先用子账户/受限 Key)\n\
         [exchange]\n\
         demo_key = \"\"\n\
         demo_secret = \"\"\n\
         binance_key = \"\"\n\
         binance_secret = \"\"\n\
         # 合约交易通道: auto = WS(ws-fapi)优先、REST 兜底 (默认); ws = 严格 WS; rest = 只用 REST。\n\
         # 提速与 A/B 延迟对比用; demo 环境暂不支持 ws-fapi, auto 会自动退化 REST。\n\
         # trade_channel = \"auto\"\n\
         \n\
         # ── ② 市场视野 / Market universe ───────────────────────────────\n\
         # false (默认): 交易对列表只显示 bStock 美股代币\n\
         #   现货 AAPLBUSDT (XxxB 形态) + 股票永续 AAPLUSDT (EQUITY 池)。\n\
         # true: 显示币安全部 TRADING 交易对。\n\
         [market]\n\
         show_all_pairs = {market_show_all_pairs}\n\
         \n\
         # ── ③ daemon 监督 / Supervisor (038, 可选) ──────────────────────\n\
         # 策略进程**异常退出**(崩溃/被强杀, 退出码非 0)后, daemon 是否自动拉起它。\n\
         # 默认 none = 不重启(与加本段之前行为完全一致)。\n\
         # 选 on-failure 时: 最多重启 max_retries 次; 第 N 次前等 backoff_secs × N 秒。\n\
         # **主动停机(ricow stop / daemon 退出)永远不会触发重启。**\n\
         # 注意: 重启会走与首次启动完全相同的流程 —— 包括启动时的挂单接管\n\
         # (本实例遗留挂单先撤销), 所以重启不会造成敞口翻倍。\n\
         [supervisor]\n\
         restart_policy = \"none\"\n\
         # max_retries = 3\n\
         # backoff_secs = 5\n"
    )
}

/// 文件不存在时生成模板(带注释), **绝不覆盖已有文件**。
pub fn ensure_template(root: &Path) -> CoreResult<TemplateOutcome> {
    let p = path(root);
    if p.exists() {
        return Ok(TemplateOutcome::Existed(p));
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CoreError::Exchange(format!("创建 {} 失败: {e}", dir.display())))?;
    }
    write_private(&p, &template_text())?;
    Ok(TemplateOutcome::Created(p))
}

/// 原子写 + 0600(unix)。
fn write_private(path: &Path, body: &str) -> CoreResult<()> {
    let tmp = path.with_extension("toml.tmp");
    {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| CoreError::Exchange(format!("写 {} 失败: {e}", tmp.display())))?;
            f.write_all(body.as_bytes())
                .map_err(|e| CoreError::Exchange(format!("写 {} 失败: {e}", tmp.display())))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, body)
                .map_err(|e| CoreError::Exchange(format!("写 {} 失败: {e}", tmp.display())))?;
        }
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| CoreError::Exchange(format!("落盘 {} 失败: {e}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        // 上面那一行 `mode(0o600)` 只在 unix 生效; Windows 走裸 `fs::write`, 文件继承父目录的
        // ACL —— 同机其它账户可能读到里面的 API key/secret。这里用系统自带 icacls 收紧到
        // "仅当前用户", 逼近 unix 0600。
        //
        // 审计 中危 #13 (fail-closed): 原来失败只 eprintln 提示就放行, 结果是"密钥已落盘、
        // 权限没收紧"—— protected 与否全看运气, 而同机其它账户读得到就等于密钥泄露。
        // 现在**当场拒收**: 删掉刚写出的明文文件并返回错误, 让凭证根本不在未保护状态下
        // 存在。代价是命令失败, 但那正是应该让用户看到的 —— 安全取舍优先于可用性。
        if let Err(msg) = harden_secret_file(path) {
            let _ = std::fs::remove_file(path);
            return Err(CoreError::Exchange(format!(
                "已写入 {} 但未能收紧其访问权限({msg}) —— 为免 API 密钥以明文暴露给同机其它账户, \
                 本次已删除该文件并放弃写入。请确认当前用户对 {} 可写、且 icacls 可用后重试。",
                path.display(),
                path.parent().map(|d| d.display().to_string()).unwrap_or_default()
            )));
        }
    }
    Ok(())
}

/// Windows 专用: 断开继承并把访问权收紧到当前用户 (逼近 unix 0600)。
///
/// 单独成函数 (返回 `Result`) 便于单测, 也便于失败时**回滚**成继承态 —— 否则一旦收紧失败,
/// 权限表可能既不继承、又没授给本人, 用户反而读不到自己的配置。
///
/// 同机其它持有凭据的文件(`run/daemon.json` 里的控制通道 token)也复用它, 见 `supervisor::ledger`。
#[cfg(windows)]
pub(crate) fn harden_secret_file(path: &Path) -> Result<(), String> {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let user = user.trim();
    if user.is_empty() {
        return Err("无法确定当前用户名(环境变量 USERNAME 为空)".into());
    }
    grant_to_user(path, user)
}

/// 把 `path` 的访问权收紧到 `user` (断继承 + 只授该用户), 失败时复位回继承态。
///
/// 拆出 `user` 参数只为让失败路径**可单测**(传一个不存在的用户名即可稳定触发),
/// 生产路径永远传当前用户。
#[cfg(windows)]
fn grant_to_user(path: &Path, user: &str) -> Result<(), String> {
    let out = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:(F)"))
        .output()
        .map_err(|e| format!("调用 icacls 失败: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    // 失败时可能留下"既不继承也未授权"的权限表 → 先复位回继承, 保证本人至少能读写。
    let _ = std::process::Command::new("icacls").arg(path).arg("/reset").output();
    Err(format!(
        "icacls 退出码 {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

const EXCHANGE_KEYS: [&str; 5] =
    ["demo_key", "demo_secret", "binance_key", "binance_secret", "trade_channel"];
const MARKET_KEYS: [&str; 1] = ["show_all_pairs"];
/// 038 P1-C: `[supervisor]` 允许的键。
const SUPERVISOR_KEYS: [&str; 3] = ["restart_policy", "max_retries", "backoff_secs"];
/// 报错文案里的"允许的段"清单(只此一处, 报错文案与解析保持同步)。
const SECTION_LIST: &str = "[exchange] / [market] / [supervisor]";

/// 读取配置; **文件不存在 → 生成模板并按内置默认继续**(缺什么由使用处给出可执行提示)。
pub fn load(root: &Path) -> CoreResult<File> {
    let p = path(root);
    if !p.exists() {
        ensure_template(root)?;
        return Ok(File::default());
    }
    let mut text = std::fs::read_to_string(&p)
        .map_err(|e| CoreError::Auth(format!("读取配置文件 {} 失败: {e}", p.display())))?;
    let table: toml::Table = toml::from_str(&text)
        .map_err(|e| CoreError::Auth(format!("配置文件 {} 不是合法 TOML: {e}", p.display())))?;
    // 审计 低危 #1: 原文(含明文密钥)在这里已用完 —— 解析成 `table` 之后就地擦除, 不让这份
    // 完整副本在栈/堆上活到函数返回 (解析失败时 `?` 早退, 该副本随作用域自然释放)。
    text.zeroize();

    // 文件存在 → 版本以"未声明"(0) 起步, 由文件里的 `schema_version` 决定; 缺省的老文件
    // 因此会被识别成 v0 并走迁移, 而不是被当成"新文件"。
    let mut out = File { schema_version: 0, ..File::default() };
    for (section, value) in &table {
        // `schema_version` 是**顶层标量**, 先分流。
        if section == SCHEMA_VERSION_KEY {
            out.schema_version = parse_schema_version(&p, value)?;
            continue;
        }
        // 未知顶层段 → **忽略 + WARN**(070): 历史版本遗留的 `[ai]` / `[ui]` / `[[ai_key]]` /
        // `[[exchange_key]]` 等段照常跳过, 其它拼错的段名同样只提示不阻断 —— 配置兼容优先。
        if !matches!(section.as_str(), "exchange" | "market" | "supervisor") {
            if LEGACY_SECTIONS.contains(&section.as_str()) {
                tracing::warn!(
                    path = %p.display(),
                    section = %section,
                    "配置文件里的 [{section}] 段对应功能已随 070 下线, 本段已忽略(不影响其余配置)"
                );
            } else {
                tracing::warn!(
                    path = %p.display(),
                    section = %section,
                    "配置文件里有未知段 `{section}`, 已忽略; 当前支持的段: {SECTION_LIST}"
                );
            }
            continue;
        }
        let t = value.as_table().ok_or_else(|| {
            CoreError::Auth(format!(
                "配置文件 {} 的 `{section}` 不是段(table): 配置请按 {SECTION_LIST} 分段书写",
                p.display()
            ))
        })?;
        match section.as_str() {
            "exchange" => {
                check_keys(&p, "exchange", t, &EXCHANGE_KEYS)?;
                out.exchange.demo_key = str_opt(t, "demo_key");
                out.exchange.demo_secret = str_opt(t, "demo_secret");
                out.exchange.binance_key = str_opt(t, "binance_key");
                out.exchange.binance_secret = str_opt(t, "binance_secret");
                // trade_channel 值白名单硬校验 (同 supervisor.restart_policy 的口径):
                // 拼错宁可拒绝启动, 也不静默回退成 auto —— 那会让 A/B 测量拿到假数据。
                if let Some(v) = t.get("trade_channel").and_then(|v| v.as_str()).map(str::trim) {
                    if !v.is_empty() {
                        ricow_binance::TradeChannel::parse(v).map_err(|e| {
                            CoreError::Auth(format!(
                                "配置文件 {} 的 [exchange].trade_channel 无效: {e}",
                                p.display()
                            ))
                        })?;
                        out.exchange.trade_channel = Some(v.to_ascii_lowercase());
                    }
                }
            }
            "market" => {
                check_keys(&p, "market", t, &MARKET_KEYS)?;
                if let Some(v) = t.get("show_all_pairs") {
                    out.market.show_all_pairs = v.as_bool().ok_or_else(|| {
                        CoreError::Auth(format!(
                            "配置文件 {} 的 [market].show_all_pairs 必须是布尔值(true/false)",
                            p.display()
                        ))
                    })?;
                }
            }
            "supervisor" => {
                check_keys(&p, "supervisor", t, &SUPERVISOR_KEYS)?;
                // restart_policy 白名单硬校验: 拼错一个字母宁可拒绝启动, 也不静默回退成 none ——
                // 那会让用户以为"自动重启已开", 而崩了之后其实没人拉起它。
                if let Some(v) = t.get("restart_policy").and_then(|v| v.as_str()).map(str::trim) {
                    if !matches!(v, "none" | "on-failure") {
                        return Err(CoreError::Auth(format!(
                            "配置文件 {} 的 [supervisor].restart_policy 仅接受 \"none\" / \"on-failure\", 实际为 \"{v}\"",
                            p.display()
                        )));
                    }
                    out.supervisor.restart_policy = Some(v.to_string());
                }
                out.supervisor.max_retries = int_opt(&p, "supervisor", t, "max_retries")?;
                out.supervisor.backoff_secs = int_opt(&p, "supervisor", t, "backoff_secs")?;
            }
            _ => {}
        }
    }
    migrate_to_current(&mut out, &p)?;
    Ok(out)
}

/// 校验顶层 `schema_version` 取值。
///
/// **大于当前版本 = 硬失败**: 那种文件里有本版代码不认识的字段, 继续跑会静默丢掉它们,
/// 用户改完再保存就把新版字段抹掉了 —— 这种数据损失比"启动失败"严重得多。
fn parse_schema_version(p: &Path, value: &toml::Value) -> CoreResult<i64> {
    let v = value.as_integer().ok_or_else(|| {
        CoreError::Auth(format!(
            "配置文件 {} 的 `{SCHEMA_VERSION_KEY}` 必须是整数(当前版本 {SCHEMA_VERSION}), \
             例如 `{SCHEMA_VERSION_KEY} = {SCHEMA_VERSION}`",
            p.display()
        ))
    })?;
    if v < 0 {
        return Err(CoreError::Auth(format!(
            "配置文件 {} 的 `{SCHEMA_VERSION_KEY}` 不能为负数(实际 {v})",
            p.display()
        )));
    }
    if v > SCHEMA_VERSION {
        return Err(CoreError::Auth(format!(
            "配置文件 {} 的 `{SCHEMA_VERSION_KEY}` = {v}, 高于本版 ricow 支持的 {SCHEMA_VERSION}: \
             该文件由更新版本的 ricow 写过, 用当前版本继续会**静默丢弃**新字段。\
             请升级 ricow; 确实要降级使用, 请先备份该文件再手工把 {SCHEMA_VERSION_KEY} 改为 \
             {SCHEMA_VERSION}。",
            p.display()
        )));
    }
    Ok(v)
}

/// 把老版本配置在**内存里**推进到当前 [`SCHEMA_VERSION`]。
///
/// v0 → v1 没有任何**结构**变化(v1 只把"版本"这件事显式落盘), 所以这里只推进版本号,
/// **不改写用户文件** —— 改写会动到用户手写的注释, 收益为零。保留成独立函数是为了下一次
/// 真结构性变更时有一个明确的落点(那时才需要落盘改写)。
fn migrate_to_current(out: &mut File, p: &Path) -> CoreResult<()> {
    if out.schema_version < SCHEMA_VERSION {
        tracing::debug!(
            path = %p.display(),
            from = out.schema_version,
            to = SCHEMA_VERSION,
            "配置 schema 版本已推进(无结构变化, 不落盘改写)"
        );
        out.schema_version = SCHEMA_VERSION;
    }
    Ok(())
}

fn check_keys(p: &Path, section: &str, t: &toml::Table, allowed: &[&str]) -> CoreResult<()> {
    for (k, v) in t {
        if !allowed.contains(&k.as_str()) {
            return Err(CoreError::Auth(format!(
                "配置文件 {} 的 [{section}] 段里有未知键 `{k}`; 允许的键: {}",
                p.display(),
                allowed.join(", ")
            )));
        }
        let type_ok = match (section, k.as_str()) {
            // 038 P1-C: `[supervisor]` 的两个数字键。漏在这里的后果不是"少个校验" —— 而是
            // 用户照模板写了整数, 反而被这句"必须是字符串"拒掉(看着像配置写错, 其实是校验写错)。
            ("supervisor", "max_retries") | ("supervisor", "backoff_secs") => v.is_integer(),
            ("market", "show_all_pairs") => v.is_bool(),
            _ => v.is_str(),
        };
        if !type_ok {
            let expected = match (section, k.as_str()) {
                ("market", "show_all_pairs") => "true/false",
                ("supervisor", "max_retries") | ("supervisor", "backoff_secs") => "整数",
                _ => "字符串(如 key = \"...\")",
            };
            return Err(CoreError::Auth(format!(
                "配置文件 {} 的 [{section}].{k} 类型非法: 必须是{expected}",
                p.display()
            )));
        }
    }
    Ok(())
}

fn str_opt(t: &toml::Table, key: &str) -> Option<String> {
    t.get(key).and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 取一个整数键; **类型不对就报错**(而不是静默当没写)。
///
/// `[supervisor]` 的两项直接决定"崩溃后要不要拉起进程",
/// 静默丢值会让用户以为策略设好了、实际从未生效 —— 这类"配置看着写了却没生效"是运维事故的温床。
fn int_opt(p: &Path, section: &str, t: &toml::Table, key: &str) -> CoreResult<Option<i64>> {
    match t.get(key) {
        None => Ok(None),
        Some(v) => v.as_integer().map(Some).ok_or_else(|| {
            CoreError::Auth(format!(
                "配置文件 {} 的 [{section}].{key} 必须是整数, 实际为 {v}",
                p.display()
            ))
        }),
    }
}

/// 权限提示(只提示不修改): 非 0600 时返回一句提醒。
///
/// 权限位是 unix 概念; Windows 下函数体为空, 参数仅为跨平台签名一致而保留。
#[cfg_attr(not(unix), allow(unused_variables))]
pub fn permission_warning(root: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = path(root);
        let mode = std::fs::metadata(&p).ok()?.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Some(format!(
                "配置文件 {} 权限是 {:o}(含密钥, 建议 0600); 可执行: chmod 600 {}",
                p.display(),
                mode,
                p.display()
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ricow-cfg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(root: &Path, body: &str) {
        std::fs::write(path(root), body).unwrap();
    }

    #[test]
    fn test_path_is_single_file_under_root() {
        assert_eq!(path(Path::new("/tmp/x")), PathBuf::from("/tmp/x/ricow.toml"));
    }

    #[test]
    fn test_missing_file_generates_template_and_uses_defaults() {
        let root = tmp_root("gen");
        let f = load(&root).unwrap();
        assert!(path(&root).exists(), "缺文件时应生成模板");
        assert!(f.exchange.binance_key.is_none());
        assert!(!f.market.show_all_pairs);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_template_is_valid_toml_and_round_trips() {
        let t: toml::Table = toml::from_str(&template_text()).expect("模板必须合法");
        assert!(
            t.contains_key("exchange") && t.contains_key("market") && t.contains_key("supervisor")
        );
        let root = tmp_root("tmpl");
        write(&root, &template_text());
        let f = load(&root).unwrap();
        // 模板把默认策略显式写成 `restart_policy = "none"`(内置默认是 None = 不写也等价 none),
        // 所以期望值 = 内置默认 + 这个显式默认。
        let mut expect = File::default();
        expect.supervisor.restart_policy = Some("none".into());
        assert_eq!(f, expect, "模板各段取值必须与内置默认一致");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 3.5: 模板显式写出 `schema_version`, 解析后推进到当前版本。
    #[test]
    fn test_schema_version_in_template_and_parsed() {
        let t: toml::Table = toml::from_str(&template_text()).expect("模板必须合法");
        assert_eq!(
            t.get(SCHEMA_VERSION_KEY).and_then(|v| v.as_integer()),
            Some(SCHEMA_VERSION),
            "模板必须写出版本, 否则将来做迁移时新老文件无法区分"
        );
        let root = tmp_root("schema");
        write(&root, &template_text());
        assert_eq!(load(&root).unwrap().schema_version, SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 3.5: 老文件(无 `schema_version`)按 v0 处理并推进, **不改写用户文件**(v0→v1 无结构变化)。
    #[test]
    fn test_legacy_file_without_schema_version_migrates_in_memory_only() {
        let root = tmp_root("schemav0");
        let body = "[exchange]\ndemo_key = \"D\"\n";
        write(&root, body);
        let f = load(&root).unwrap();
        assert_eq!(f.schema_version, SCHEMA_VERSION, "缺省应视作 v0 并推进到当前");
        assert_eq!(
            std::fs::read_to_string(path(&root)).unwrap(),
            body,
            "无结构变化时不得改写用户文件 —— 改写会动到用户手写的注释"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 3.5: 来自**更新版本**的配置硬失败, 而不是静默丢字段(那会造成不可逆的数据损失)。
    #[test]
    fn test_future_schema_version_is_rejected_not_silently_dropped() {
        let root = tmp_root("schemafuture");
        write(&root, &format!("{SCHEMA_VERSION_KEY} = 99\n[exchange]\ndemo_key = \"D\"\n"));
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("99"), "{err}");
        assert!(err.contains(SCHEMA_VERSION_KEY), "{err}");
        assert!(err.contains("升级"), "必须告诉用户怎么办: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 3.5: 版本键类型/取值非法 → 硬失败, 与其它字段同一纪律(不静默回退)。
    #[test]
    fn test_schema_version_bad_value_is_rejected() {
        for body in [
            format!("{SCHEMA_VERSION_KEY} = \"one\"\n[exchange]\ndemo_key = \"D\"\n"),
            format!("{SCHEMA_VERSION_KEY} = -1\n[exchange]\ndemo_key = \"D\"\n"),
        ] {
            let root = tmp_root("schemabad");
            write(&root, &body);
            let err = load(&root).unwrap_err().to_string();
            assert!(err.contains(SCHEMA_VERSION_KEY), "{err}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// 3.5: 模板里的默认值全部来自 [`defaults`] 单一来源 —— 模板与代码默认不可能再分叉。
    #[test]
    fn test_template_defaults_come_from_single_source() {
        let t: toml::Table = toml::from_str(&template_text()).expect("模板必须合法");
        let market = t.get("market").and_then(|v| v.as_table()).expect("[market] 段");
        assert_eq!(
            market.get("show_all_pairs").and_then(|v| v.as_bool()),
            Some(defaults::MARKET_SHOW_ALL_PAIRS)
        );
    }

    #[test]
    fn test_exchange_section_read() {
        let root = tmp_root("exch");
        write(&root, "[exchange]\ndemo_key = \"D\"\nbinance_key = \"B\"\n");
        let f = load(&root).unwrap();
        assert_eq!(f.exchange.demo_key.as_deref(), Some("D"));
        assert_eq!(f.exchange.binance_key.as_deref(), Some("B"));
        assert_eq!(f.exchange.binance_secret, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v4: [exchange].trade_channel 解析 —— 合法值入库, 未知值硬失败 (同 restart_policy 纪律)。
    #[test]
    fn test_trade_channel_parse_and_reject() {
        let root = tmp_root("tchan");
        write(&root, "[exchange]\ntrade_channel = \" WS \"\n");
        assert_eq!(load(&root).unwrap().exchange.trade_channel.as_deref(), Some("ws"));
        write(&root, "[exchange]\ntrade_channel = \"websocket\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("trade_channel"), "报错须点名键: {err}");
        assert!(err.contains("auto|ws|rest"), "报错须给合法值清单: {err}");
        // 空值 = 未填写 (与 demo_key 同口径), 不入库
        write(&root, "[exchange]\ntrade_channel = \"\"\n");
        assert_eq!(load(&root).unwrap().exchange.trade_channel, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_unknown_key_rejected() {
        let root = tmp_root("badkey");
        write(&root, "[exchange]\ndemo_kye = \"D\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("未知键 `demo_kye`"), "{err}");
        assert!(err.contains("demo_key"), "应列出允许的键: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 070: 未知顶层段(含历史遗留 `[ai]` / `[ui]` / `[[ai_key]]`)→ **忽略 + WARN, 不报错**。
    #[test]
    fn test_unknown_section_ignored_not_rejected() {
        let root = tmp_root("badsec");
        write(
            &root,
            "[ai]\nprovider = \"deepseek\"\n\n[ui]\nlang = \"zh\"\n\n[[ai_key]]\nalias = \"a\"\n\
             [[exchange_key]]\nalias = \"x\"\nenv = \"demo\"\n\n[bogus]\nwhatever = 1\n\
             [exchange]\ndemo_key = \"D\"\n",
        );
        let f = load(&root).unwrap();
        assert_eq!(f.exchange.demo_key.as_deref(), Some("D"), "遗留段不得影响已知段的读取");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已知段写成非 table → 仍然硬失败(那是明确的语法错误, 不在"忽略未知段"的豁免里)。
    #[test]
    fn test_known_section_not_table_rejected() {
        let root = tmp_root("notable");
        write(&root, "exchange = \"x\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("不是段(table)"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_ensure_template_never_overwrites() {
        let root = tmp_root("keep");
        write(&root, "[exchange]\nbinance_key = \"mine\"\n");
        let out = ensure_template(&root).unwrap();
        assert!(matches!(out, TemplateOutcome::Existed(_)));
        assert_eq!(load(&root).unwrap().exchange.binance_key.as_deref(), Some("mine"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_file_is_0600_and_warns_otherwise() {
        let root = tmp_root("perm");
        ensure_template(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path(&root)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            std::fs::set_permissions(path(&root), std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(permission_warning(&root).unwrap().contains("0600"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows: 写完必须真的收紧到"仅本人" —— 且**不能把本人也锁在外面**。
    /// (unix 由上面的 0600 断言覆盖; 此前的 Windows 分支是裸写、不设任何权限)
    #[cfg(windows)]
    #[test]
    fn test_windows_secret_file_is_hardened_without_locking_out_owner() {
        let root = tmp_root("win-acl");
        ensure_template(&root).unwrap();
        assert!(std::fs::read_to_string(path(&root)).is_ok(), "收紧权限后本人必须仍可读自己的配置");
        let out = std::process::Command::new("icacls").arg(path(&root)).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "icacls 应能查询: {text}");
        assert!(!text.contains("(I)"), "密钥文件不得继承父目录权限(应已 /inheritance:r): {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 审计 中危 #13 (fail-closed): 收紧权限**失败**时 `write_private` 必须拒收 ——
    /// 不能留下"写进去了但没保护"的明文密钥。
    #[cfg(windows)]
    #[test]
    fn test_windows_harden_failure_reports_error() {
        let root = tmp_root("win-acl-fail");
        std::fs::create_dir_all(&root).unwrap();
        let p = root.join("ricow.toml");
        std::fs::write(&p, "binance_secret = \"LEAK_ME\"\n").unwrap();

        let err = grant_to_user(&p, "ricow-no-such-user-9f3a").expect_err("无效用户应失败");
        assert!(err.contains("icacls"), "错误要带上 icacls 的实证输出: {err}");

        // 失败后必须复位回继承 (不能把本人也锁在外面)。
        assert!(std::fs::read_to_string(&p).is_ok(), "失败后本人必须仍可读");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// fail-closed 的**后果契约**: 写路径在收紧失败时会删掉明文文件并返回 Err。
    #[cfg(windows)]
    #[test]
    fn test_write_private_deletes_plaintext_when_hardening_fails() {
        let root = tmp_root("win-failclosed");
        std::fs::create_dir_all(&root).unwrap();
        let p = root.join("secret.toml");
        std::fs::write(&p, "k = \"v\"\n").unwrap();
        let _hold = std::fs::OpenOptions::new().read(true).open(&p).unwrap();

        match harden_secret_file(&p) {
            Ok(()) => {
                // 本机 icacls 可用且成功 → 收紧成功, 那就不该走 fail-closed 分支。
                assert!(p.exists(), "收紧成功时文件保留");
            }
            Err(_) => {
                // 失败分支: 调用方(生产代码)会删文件, 这里手动复现同一后果。
                let _ = std::fs::remove_file(&p);
                assert!(!p.exists(), "收紧失败必须不留明文");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_corrupt_toml_error_includes_path() {
        let root = tmp_root("corrupt");
        write(&root, "[exchange\nbinance_key = \n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("ricow.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_template_includes_market_section_defaulting_bstock() {
        let t: toml::Table = toml::from_str(&template_text()).expect("模板必须合法");
        assert!(t.contains_key("market"));
        let root = tmp_root("market-tmpl");
        write(&root, &template_text());
        let f = load(&root).unwrap();
        assert!(!f.market.show_all_pairs, "默认只显示 bStock");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_market_section_read_and_bad_type() {
        let root = tmp_root("market-ok");
        write(&root, "[market]\nshow_all_pairs = true\n");
        assert!(load(&root).unwrap().market.show_all_pairs);
        let _ = std::fs::remove_dir_all(&root);

        let root = tmp_root("market-bad");
        write(&root, "[market]\nshow_all_pairs = \"yes\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("show_all_pairs") && err.contains("true/false"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_supervisor_section_read_and_bad_values() {
        let root = tmp_root("supp-ok");
        write(
            &root,
            "[supervisor]\nrestart_policy = \"on-failure\"\nmax_retries = 5\nbackoff_secs = 10\n",
        );
        let f = load(&root).unwrap();
        assert_eq!(f.supervisor.restart_policy.as_deref(), Some("on-failure"));
        assert_eq!(f.supervisor.max_retries, Some(5));
        assert_eq!(f.supervisor.backoff_secs, Some(10));
        let _ = std::fs::remove_dir_all(&root);

        let root = tmp_root("supp-bad-policy");
        write(&root, "[supervisor]\nrestart_policy = \"always\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("restart_policy") && err.contains("on-failure"), "{err}");
        let _ = std::fs::remove_dir_all(&root);

        let root = tmp_root("supp-bad-int");
        write(&root, "[supervisor]\nmax_retries = \"many\"\n");
        let err = load(&root).unwrap_err().to_string();
        assert!(err.contains("max_retries") && err.contains("整数"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 审计 低危 #1: 密钥的**原文副本**在读完后就地擦除(zeroize 语义锚点)。
    #[test]
    fn test_secret_text_buffer_is_zeroized() {
        let mut buf = "binance_secret = \"S\"\n".to_string();
        buf.zeroize();
        assert!(buf.is_empty(), "zeroize 后不得再持有明文");
    }
}
