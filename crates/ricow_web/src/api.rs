//! 页面数据聚合、daemon 控制通道与实例创建。
//!
//! 完全本地: 只读本地 SQLite 与运行台账, **不主动连接交易所** (宪法「完全本地化」)。
//! K 线 / 成交 / 挂单 / 盈亏都是本地留档, 页面据此展示"已发生的事", 不冒充实时盘口。

use ricow_strategies::{ParamType, StrategyManifest};
use ricow_strategy::{
    ConfigValue, Database, FillWithMode, OrderRecord, PnlSnapshotRecord, PositionRecord,
    StrategyConfig,
};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

/// 数据根: `RICOW_ROOT` > 当前目录(含 ricow.db 或 strategies/) > 平台数据目录。
pub fn root() -> PathBuf {
    if let Ok(v) = std::env::var("RICOW_ROOT") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("ricow.db").exists() || cwd.join("strategies").is_dir() {
        return cwd;
    }
    #[cfg(windows)]
    if let Ok(v) = std::env::var("APPDATA") {
        return PathBuf::from(v).join("ricow");
    }
    if let Ok(v) = std::env::var("HOME") {
        return PathBuf::from(v).join(".ricow");
    }
    cwd
}

fn db_path() -> PathBuf {
    if let Ok(v) = std::env::var("RICOW_DB") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    root().join("ricow.db")
}

/// Decimal 一律以字符串出境, 前端按需 Number() —— 避免 f64 往返污染金额。
fn num(d: &Decimal) -> String {
    d.normalize().to_string()
}

fn ts(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn clock(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| d.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn fill_json(f: &FillWithMode) -> Value {
    json!({
        "strategy": f.strategy_id,
        "pair": f.pair,
        "side": f.side,
        "price": num(&f.fill_price),
        "size": num(&f.fill_size),
        "fee": num(&f.fee),
        "ts": f.timestamp,
        "time": clock(f.timestamp),
        "mode": f.mode,
    })
}

fn order_json(o: &OrderRecord) -> Value {
    json!({
        "strategy": o.strategy_id,
        "pair": o.pair,
        "side": o.side,
        "price": num(&o.price),
        "size": num(&o.size),
        "filled": num(&o.filled_size),
        "status": o.status,
        "mode": o.mode,
        "ts": o.updated_at,
        "time": clock(o.updated_at),
    })
}

fn position_json(p: &PositionRecord) -> Value {
    json!({
        "strategy": p.strategy_id,
        "pair": p.pair,
        "size": num(&p.size),
        "entry": num(&p.entry_price),
        "mode": p.mode,
        "time": ts(p.updated_at),
    })
}

fn pnl_json(p: &PnlSnapshotRecord) -> Value {
    json!({
        "strategy": p.strategy_id,
        "ts": p.timestamp,
        "time": clock(p.timestamp),
        "realized": num(&p.realized_pnl),
        "fees": num(&p.fees),
        "net": num(&p.net_pnl),
        "trades": p.trade_count,
    })
}

fn ty_name(t: ParamType) -> &'static str {
    match t {
        ParamType::Float => "f64",
        ParamType::Int => "i64",
        ParamType::Str => "string",
        ParamType::Bool => "bool",
        ParamType::Enum => "enum",
    }
}

/// 内置策略清单(表现层数据, 引擎不读)。表单由前端按参数 schema 动态渲染。
fn strategies() -> Value {
    let list: Vec<Value> = ricow_strategies::manifests()
        .iter()
        .map(|m| {
            let params: Vec<Value> = m
                .params
                .iter()
                .map(|p| {
                    let default = p
                        .default
                        .as_ref()
                        .and_then(|v| serde_json::to_value(v).ok())
                        .unwrap_or(Value::Null);
                    json!({
                        "key": p.key,
                        "name": p.name,
                        "type": ty_name(p.ty),
                        "default": default,
                        "desc": p.desc,
                        "required": p.required,
                        "options": p.options,
                        "group": p.group,
                    })
                })
                .collect();
            json!({
                "id": m.id,
                "name": m.name,
                "market": m.market,
                "summary": m.summary,
                "description": m.description,
                "position_mode": m.position_mode,
                "default_leverage": m.default_leverage,
                "params": params,
            })
        })
        .collect();
    Value::Array(list)
}

/// 本地库里可能出现的 K 线周期(按常用顺序探测)。
const KNOWN_INTERVALS: &[&str] = &["1m", "5m", "15m", "1h", "4h", "1d"];

/// 本地库里实际有 K 线的 (market, pair, 可用周期列表)。
async fn kline_index(db: &Database) -> Vec<(String, String, Vec<String>)> {
    // Database 未暴露 distinct 查询; 对从运行留档收集到的标的做只读探测,
    // 再补上两个最常见的默认标的 —— 不联网、不写库。
    let mut pairs: Vec<String> = vec!["BTCUSDT".to_string(), "ETHUSDT".to_string()];
    if let Ok(fills) = db.recent_fills_with_mode(None, 200).await {
        for f in fills {
            if !pairs.contains(&f.pair) {
                pairs.push(f.pair);
            }
        }
    }
    let mut seen: Vec<(String, String, Vec<String>)> = Vec::new();
    for market in ["spot", "futures"] {
        for pair in &pairs {
            let mut ivs: Vec<String> = Vec::new();
            for iv in KNOWN_INTERVALS {
                if db.kline_span(market, pair, iv).await.ok().flatten().is_some() {
                    ivs.push((*iv).to_string());
                }
            }
            if !ivs.is_empty() {
                seen.push((market.to_string(), pair.clone(), ivs));
            }
        }
    }
    seen
}

/// 单个标的的行情摘要: 最新价 / 涨跌 / 高低 / 量 (取最近 24 根)。
async fn pair_summary(db: &Database, market: &str, pair: &str, interval: &str) -> Option<Value> {
    let ks = db.get_klines(market, pair, interval, 24).await.ok()?;
    let last = ks.first()?;
    let first = ks.last()?;
    let change = if first.open.is_zero() {
        Decimal::ZERO
    } else {
        (last.close - first.open) / first.open * Decimal::from(100)
    };
    let high = ks.iter().map(|k| k.high).max().unwrap_or(last.high);
    let low = ks.iter().map(|k| k.low).min().unwrap_or(last.low);
    let volume: Decimal = ks.iter().map(|k| k.volume).sum();
    Some(json!({
        "pair": pair,
        "market": market,
        "interval": interval,
        "last": num(&last.close),
        "open": num(&first.open),
        "high": num(&high),
        "low": num(&low),
        "volume": num(&volume),
        "change": num(&change),
        "ts": last.open_time.timestamp_millis(),
        "time": ts(last.open_time.timestamp_millis()),
        "bars": ks.len(),
    }))
}

/// 台账目录 `run/*.json` 里的实例记录(daemon 不在时的回退; 不是权威的运行状态)。
fn ledger_records() -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root().join("run")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            if p.file_name().and_then(|x| x.to_str()) == Some("daemon.json") {
                continue;
            }
            if let Ok(t) = std::fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    out.push(v);
                }
            }
        }
    }
    out
}

/// 已部署的实例配置 `strategies/*.toml` → (文件名去扩展名, 配置)。
fn load_configs() -> Vec<(String, StrategyConfig)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root().join("strategies")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("toml") {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|x| x.to_str()).map(str::to_string) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            if let Ok(cfg) = StrategyConfig::from_toml(&text) {
                out.push((stem, cfg));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// daemon 视图 (或台账) → 统一的实例行。
fn row_from_view(v: &Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), json!(v.get("name").and_then(Value::as_str).unwrap_or("")));
    m.insert("running".into(), json!(v.get("running").and_then(Value::as_bool).unwrap_or(false)));
    for k in [
        "pid",
        "started_at",
        "uptime_secs",
        "mode",
        "pair",
        "market",
        "last_exit",
        "last_exit_at",
        "last_reason",
    ] {
        m.insert(k.into(), v.get(k).cloned().unwrap_or(Value::Null));
    }
    m.insert("type".into(), Value::Null);
    m.insert("has_config".into(), json!(false));
    m.insert("pnl".into(), Value::Null);
    m
}

fn is_null(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(x) => x.is_null(),
    }
}

/// 合并 daemon/台账 + 配置文件 + 最近盈亏, 得到页面用的实例列表。
/// 返回 (daemon 是否在线, 行数组)。
async fn instance_rows() -> (bool, Vec<Map<String, Value>>) {
    let daemon = daemon_request(json!({ "cmd": "list" })).await;
    let online = daemon.is_ok();
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    if let Ok(v) = &daemon {
        if let Some(arr) = v.get("instances").and_then(Value::as_array) {
            for it in arr {
                rows.push(row_from_view(it));
            }
        }
    } else {
        for rec in ledger_records() {
            rows.push(row_from_view(&rec));
        }
    }

    for (stem, cfg) in load_configs() {
        let pair = cfg.get_str("pair").map(str::to_string);
        let ty = cfg.strategy_type.clone();
        let market = cfg.market.clone();
        let hit =
            rows.iter_mut().find(|r| r.get("name").and_then(Value::as_str) == Some(stem.as_str()));
        match hit {
            Some(r) => {
                r.insert("has_config".into(), json!(true));
                r.insert("type".into(), json!(ty));
                if is_null(r.get("pair")) {
                    r.insert("pair".into(), json!(pair));
                }
                if is_null(r.get("market")) {
                    r.insert("market".into(), json!(market));
                }
            }
            None => {
                let mut r = Map::new();
                r.insert("name".into(), json!(stem));
                r.insert("running".into(), json!(false));
                for k in [
                    "pid",
                    "started_at",
                    "uptime_secs",
                    "mode",
                    "last_exit",
                    "last_exit_at",
                    "last_reason",
                ] {
                    r.insert(k.into(), Value::Null);
                }
                r.insert("pair".into(), json!(pair));
                r.insert("market".into(), json!(market));
                r.insert("type".into(), json!(ty));
                r.insert("has_config".into(), json!(true));
                r.insert("pnl".into(), Value::Null);
                rows.push(r);
            }
        }
    }

    // 每实例附最近一条盈亏快照(按 strategy_id 对齐; 无则 null)。
    if let Ok(db) = Database::open(&db_path()).await {
        if let Ok(pnl) = db.recent_pnl_snapshots(None, 400).await {
            let mut latest: HashMap<String, &PnlSnapshotRecord> = HashMap::new();
            for p in &pnl {
                latest.entry(p.strategy_id.clone()).or_insert(p);
            }
            for r in rows.iter_mut() {
                let name = r.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(p) = latest.get(&name) {
                    r.insert(
                        "pnl".into(),
                        json!({
                            "net": num(&p.net_pnl),
                            "realized": num(&p.realized_pnl),
                            "fees": num(&p.fees),
                            "trades": p.trade_count,
                            "ts": p.timestamp,
                            "time": ts(p.timestamp),
                        }),
                    );
                }
            }
        }
    }

    // 运行中在前, 其余按名字排序。
    rows.sort_by(|a, b| {
        let ra = a.get("running").and_then(Value::as_bool).unwrap_or(false);
        let rb = b.get("running").and_then(Value::as_bool).unwrap_or(false);
        rb.cmp(&ra).then_with(|| {
            let na = a.get("name").and_then(Value::as_str).unwrap_or("");
            let nb = b.get("name").and_then(Value::as_str).unwrap_or("");
            na.cmp(nb)
        })
    });
    (online, rows)
}

/// 一页所需全部数据(单次请求, 避免同源连接排队)。
pub async fn overview() -> Value {
    let mut out = json!({
        "root": root().to_string_lossy(),
        "db": db_path().to_string_lossy(),
        "strategies": strategies(),
        "instances": [],
        "daemon_online": false,
        "pairs": [],
        "account": {},
        "fills": [],
        "orders": [],
        "pnl": [],
        "positions": [],
        "exposure": [],
        "db_ok": false,
        "server_time": clock(chrono::Utc::now().timestamp_millis()),
    });

    let db = Database::open(&db_path()).await.ok();

    let (online, rows) = instance_rows().await;
    out["daemon_online"] = json!(online);
    out["instances"] = json!(rows);

    let Some(db) = db else {
        return out;
    };
    out["db_ok"] = json!(true);

    let fills = db.recent_fills_with_mode(None, 60).await.unwrap_or_default();
    let orders = db.recent_orders(None, 60).await.unwrap_or_default();
    let positions = db.current_positions(None).await.unwrap_or_default();
    let pnl = db.recent_pnl_snapshots(None, 40).await.unwrap_or_default();

    out["fills"] = json!(fills.iter().map(fill_json).collect::<Vec<_>>());
    out["orders"] = json!(orders.iter().map(order_json).collect::<Vec<_>>());
    out["positions"] = json!(positions.iter().map(position_json).collect::<Vec<_>>());
    out["pnl"] = json!(pnl.iter().map(pnl_json).collect::<Vec<_>>());

    let view = ricow_engine::exposure::aggregate_with(
        &positions,
        &orders,
        &ricow_engine::exposure::ExposureFilter::default(),
    );
    out["exposure"] = json!(view
        .pairs
        .iter()
        .map(|p| {
            json!({
                "pair": p.pair,
                "mode": p.mode,
                "net": num(&p.net_size),
                "long": num(&p.long_size),
                "short": num(&p.short_size),
                "notional": num(&p.gross_notional),
                "open_orders": p.open_orders,
                "strategies": p.strategies,
                "time": ts(p.updated_at),
            })
        })
        .collect::<Vec<_>>());

    let latest = pnl.first();
    out["account"] = json!({
        "net": latest.map(|p| num(&p.net_pnl)).unwrap_or_else(|| "—".to_string()),
        "realized": latest.map(|p| num(&p.realized_pnl)).unwrap_or_else(|| "—".to_string()),
        "fees": latest.map(|p| num(&p.fees)).unwrap_or_else(|| "—".to_string()),
        "trades": latest.map(|p| p.trade_count).unwrap_or_default(),
        "fills": fills.len(),
        "orders": orders.len(),
        "open_orders": view.open_orders_total,
        "positions": positions.len(),
        "strategies": view.active_rows(),
        "last_trade": fills.first().map(|f| ts(f.timestamp)).unwrap_or_else(|| "—".to_string()),
    });

    let mut summaries = Vec::new();
    for (market, pair, ivs) in kline_index(&db).await {
        let iv = if ivs.iter().any(|x| x == "1h") { "1h".to_string() } else { ivs[0].clone() };
        if let Some(mut s) = pair_summary(&db, &market, &pair, &iv).await {
            s["intervals"] = json!(ivs);
            summaries.push(s);
        }
    }
    out["pairs"] = json!(summaries);
    out
}

/// K 线序列(升序), 供工作台画蜡烛图。
pub async fn klines(pair: &str, interval: &str, limit: u32) -> Vec<Value> {
    let db = match Database::open(&db_path()).await {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    for market in ["spot", "futures"] {
        if let Ok(ks) = db.get_klines(market, pair, interval, limit).await {
            if !ks.is_empty() {
                return ks
                    .iter()
                    .rev()
                    .map(|k| {
                        json!({
                            "t": k.open_time.timestamp_millis(),
                            "o": num(&k.open),
                            "h": num(&k.high),
                            "l": num(&k.low),
                            "c": num(&k.close),
                            "v": num(&k.volume),
                        })
                    })
                    .collect();
            }
        }
    }
    Vec::new()
}

// ---- 创建实例: 按清单校验参数 → 写 strategies/<name>.toml → 可按 Dry Run / Demo 启动 ----

/// 实例名规则(与 `valid_instance` 同口径的子集): 小写字母/数字/`-`/`_`, 首字符非 `-`。
fn valid_new_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn name_taken(name: &str) -> bool {
    root().join("strategies").join(format!("{name}.toml")).exists()
        || root().join("run").join(format!("{name}.json")).exists()
}

/// 定实例名: 显式给出用显式; 空则按策略 id 前缀 + 交易对生成, 重名自动加序号。
fn resolve_name(
    given: Option<&str>,
    manifest: &StrategyManifest,
    params: &HashMap<String, ConfigValue>,
) -> Result<String, String> {
    let given = given.map(str::trim).unwrap_or("");
    if !given.is_empty() {
        if !valid_new_name(given) {
            return Err("实例名只能用 a-z 0-9 - _，且不超过 64 个字符".into());
        }
        if name_taken(given) {
            return Err(format!("已有同名实例配置: {given}"));
        }
        return Ok(given.to_string());
    }
    let pair: String = params
        .get("pair")
        .and_then(ConfigValue::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let prefix = manifest.id.split('_').next().unwrap_or("bot").replace('-', "");
    let base = if pair.is_empty() { prefix } else { format!("{prefix}-{pair}") };
    for n in 1..=9999 {
        let cand = if n == 1 { base.clone() } else { format!("{base}-{n}") };
        if !name_taken(&cand) {
            return Ok(cand);
        }
    }
    Err("实例名已用尽".into())
}

/// 把一个 JSON 值按清单参数类型解析; `null`/空串 = 未填(交回默认值/必填判定)。
fn parse_param(
    ty: ParamType,
    raw: Option<&Value>,
    options: Option<&[String]>,
) -> Result<Option<ConfigValue>, String> {
    let Some(v) = raw else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    match ty {
        ParamType::Float => match v {
            Value::Number(n) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| Some(ConfigValue::Float(f)))
                .ok_or_else(|| "应为数字".to_string()),
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    return Ok(None);
                }
                t.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite())
                    .map(|f| Some(ConfigValue::Float(f)))
                    .ok_or_else(|| "应为数字".to_string())
            }
            _ => Err("应为数字".to_string()),
        },
        ParamType::Int => {
            let n = match v {
                Value::Number(n) => {
                    n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
                }
                Value::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        return Ok(None);
                    }
                    t.parse::<i64>().ok()
                }
                _ => None,
            };
            n.map(|x| Some(ConfigValue::Integer(x))).ok_or_else(|| "应为整数".to_string())
        }
        ParamType::Str => match v {
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ConfigValue::String(t.to_string())))
                }
            }
            _ => Err("应为文本".to_string()),
        },
        ParamType::Bool => match v.as_bool() {
            Some(b) => Ok(Some(ConfigValue::Boolean(b))),
            None => Err("应为布尔值".to_string()),
        },
        ParamType::Enum => match v.as_str() {
            Some(s) => {
                let ok = match options {
                    Some(opts) => opts.iter().any(|x| x == s),
                    None => true,
                };
                if ok {
                    Ok(Some(ConfigValue::String(s.to_string())))
                } else {
                    Err(format!("不在可选值中: {s}"))
                }
            }
            None => Err("应为文本".to_string()),
        },
    }
}

/// 创建实例配置并按需启动 (只支持 Dry Run / Demo; 实盘仍走 CLI 门禁)。
///
/// 请求体: `{ "type": "<策略 id>", "name"?: "<实例名>", "mode"?: "dry_run"|"demo",
/// "start"?: true, "params": { "<key>": <值> ... } }`
pub async fn create_instance(body: &Value) -> Value {
    let type_id = body.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(def) = ricow_strategies::find(type_id) else {
        return json!({ "ok": false, "error": format!("未知策略类型: {type_id}") });
    };
    let manifest = (def.manifest)();
    let Some(raw) = body.get("params").and_then(Value::as_object) else {
        return json!({ "ok": false, "error": "缺少参数对象 params" });
    };
    for k in raw.keys() {
        if !manifest.params.iter().any(|p| &p.key == k) {
            return json!({ "ok": false, "error": format!("未知参数: {k}") });
        }
    }
    let mode = body.get("mode").and_then(Value::as_str).unwrap_or("dry_run");
    let demo = match mode {
        "dry_run" => false,
        "demo" => true,
        other => return json!({ "ok": false, "error": format!("不支持的运行模式: {other}") }),
    };

    let mut params: HashMap<String, ConfigValue> = HashMap::new();
    for mp in &manifest.params {
        let parsed = match parse_param(mp.ty, raw.get(&mp.key), mp.options.as_deref()) {
            Ok(v) => v,
            Err(e) => return json!({ "ok": false, "error": format!("{}: {e}", mp.name) }),
        };
        let Some(value) = parsed.or_else(|| mp.default.clone()) else {
            if mp.required {
                return json!({ "ok": false, "error": format!("缺少必填参数: {}", mp.name) });
            }
            continue;
        };
        params.insert(mp.key.clone(), value);
    }

    let name = match resolve_name(body.get("name").and_then(Value::as_str), &manifest, &params) {
        Ok(n) => n,
        Err(e) => return json!({ "ok": false, "error": e }),
    };

    let cfg = StrategyConfig {
        name: name.clone(),
        strategy_type: manifest.id.clone(),
        enabled: true,
        exchange: "binance".into(),
        params,
        dry_run_started_at: None,
        live_enabled: false,
        market: manifest.market.clone(),
        position_mode: manifest.position_mode.clone().unwrap_or_else(|| "one-way".into()),
        backtest: manifest.backtest.clone(),
    };
    let text = match cfg.to_toml() {
        Ok(t) => t,
        Err(e) => return json!({ "ok": false, "error": format!("配置序列化失败: {e}") }),
    };
    let dir = root().join("strategies");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return json!({ "ok": false, "error": format!("创建配置目录失败: {e}") });
    }
    if let Err(e) = std::fs::write(dir.join(format!("{name}.toml")), text) {
        return json!({ "ok": false, "error": format!("写入配置失败: {e}") });
    }

    let mut out =
        json!({ "ok": true, "name": name, "saved": true, "started": false, "mode": mode });
    let want_start = body.get("start").and_then(Value::as_bool).unwrap_or(true);
    if want_start {
        let req = json!({
            "cmd": "start", "name": name, "live": false, "demo": demo, "confirmed": false,
        });
        match daemon_request(req).await {
            Ok(_) => out["started"] = json!(true),
            Err(e) => out["start_error"] = json!(e),
        }
    }
    out
}

// ---- daemon 控制通道 (与 supervisor/proto.rs 相同的单行 JSON 协议) ----

#[derive(serde::Deserialize)]
struct DaemonInfo {
    port: u16,
    token: String,
}

/// 向本机 daemon 发一条控制指令; 连不上/超时/令牌拒绝都如实返回错误。
/// `req` 为不含 token 的请求体(内部标签 `cmd`), token 由台账补齐。
pub async fn daemon_request(mut req: Value) -> Result<Value, String> {
    let path = root().join("run").join("daemon.json");
    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|_| "本机 daemon 未启动 (没有 run/daemon.json)".to_string())?;
    let info: DaemonInfo =
        serde_json::from_str(&text).map_err(|e| format!("运行台账读取失败: {e}"))?;
    req["token"] = json!(info.token);
    let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    line.push('\n');

    let fut = async {
        let stream = TcpStream::connect(("127.0.0.1", info.port))
            .await
            .map_err(|e| format!("连接 daemon 失败: {e}"))?;
        let (r, mut w) = stream.into_split();
        w.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(r);
        let mut resp = String::new();
        reader.read_line(&mut resp).await.map_err(|e| e.to_string())?;
        Ok::<String, String>(resp)
    };
    let resp =
        timeout(Duration::from_secs(3), fut).await.map_err(|_| "daemon 响应超时".to_string())??;
    let v: Value = serde_json::from_str(resp.trim()).map_err(|e| format!("响应解析失败: {e}"))?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("daemon 拒绝请求")
            .to_string());
    }
    Ok(v.get("data").cloned().unwrap_or_else(|| json!({})))
}

/// 实例名白名单: 只允许本地已有配置的名字, 且不含路径分隔符。
pub fn valid_instance(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && root().join("strategies").join(format!("{name}.toml")).is_file()
}

/// 列出本地实例配置名(供页面下拉)。
pub fn instance_names() -> Vec<String> {
    let dir: &Path = &root().join("strategies");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("toml") {
                if let Some(n) = p.file_stem().and_then(|x| x.to_str()) {
                    out.push(n.to_string());
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_new_name_accepts_expected_charset() {
        assert!(valid_new_name("pmm-btcusdt"));
        assert!(valid_new_name("pmm_eth-2"));
        assert!(!valid_new_name(""));
        assert!(!valid_new_name("-pmm"));
        assert!(!valid_new_name("PMM-BTC"));
        assert!(!valid_new_name("a/b"));
        assert!(!valid_new_name(&"a".repeat(65)));
        assert!(valid_new_name(&"a".repeat(64)));
    }

    #[test]
    fn parse_param_coerces_by_manifest_type() {
        // 字符串数字按清单类型转换(前端表单统一送字符串)
        assert!(matches!(
            parse_param(ParamType::Float, Some(&json!("0.02")), None),
            Ok(Some(ConfigValue::Float(f))) if (f - 0.02).abs() < 1e-12
        ));
        assert!(matches!(
            parse_param(ParamType::Int, Some(&json!("300")), None),
            Ok(Some(ConfigValue::Integer(300)))
        ));
        assert!(matches!(
            parse_param(ParamType::Bool, Some(&json!(true)), None),
            Ok(Some(ConfigValue::Boolean(true)))
        ));
        assert!(matches!(
            parse_param(ParamType::Str, Some(&json!(" 0.01,0.02 ")), None),
            Ok(Some(ConfigValue::String(s))) if s == "0.01,0.02"
        ));
        assert!(parse_param(ParamType::Float, Some(&json!("abc")), None).is_err());
        assert!(parse_param(ParamType::Int, Some(&json!("1.5")), None).is_err());
    }

    #[test]
    fn parse_param_treats_blank_as_missing() {
        assert!(matches!(parse_param(ParamType::Float, Some(&json!("")), None), Ok(None)));
        assert!(matches!(parse_param(ParamType::Float, Some(&Value::Null), None), Ok(None)));
        assert!(matches!(parse_param(ParamType::Str, Some(&json!("  ")), None), Ok(None)));
        assert!(matches!(parse_param(ParamType::Enum, None, None), Ok(None)));
    }

    #[test]
    fn parse_param_enum_checks_options() {
        let opts = vec!["LIMIT".to_string(), "MARKET".to_string()];
        assert!(matches!(
            parse_param(ParamType::Enum, Some(&json!("LIMIT")), Some(&opts)),
            Ok(Some(ConfigValue::String(s))) if s == "LIMIT"
        ));
        assert!(parse_param(ParamType::Enum, Some(&json!("STOP")), Some(&opts)).is_err());
    }
}
