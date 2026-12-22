//! ricow 本地网页界面: 仅绑 127.0.0.1 的极简 HTTP 服务, 零新增第三方依赖。
//!
//! 启动后打印带一次性 token 的完整链接; 页面所有接口都带该 token。
//! 数据一律来自本地 SQLite 与运行台账, 不连接交易所。

mod api;
mod assets;

use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Args {
    port: u16,
    root: Option<String>,
}

fn args() -> Args {
    let mut out = Args { port: 7788, root: None };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => {
                if let Some(v) = it.next().and_then(|x| x.parse::<u16>().ok()) {
                    out.port = v;
                }
            }
            "--root" => out.root = it.next(),
            _ => {}
        }
    }
    out
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a = args();
    if let Some(r) = &a.root {
        std::env::set_var("RICOW_ROOT", r);
    }
    let token = uuid::Uuid::new_v4().to_string();
    let listener = TcpListener::bind(("127.0.0.1", a.port)).await?;
    println!("ricow 本地界面: http://127.0.0.1:{}/?token={}", a.port, token);
    println!("数据根: {}", api::root().display());
    println!("数据库: {}", api::root().join("ricow.db").display());
    loop {
        let (stream, _) = listener.accept().await?;
        let t = token.clone();
        tokio::spawn(async move {
            let _ = serve(stream, &t).await;
        });
    }
}

fn json_resp(v: Value) -> (u16, &'static str, String) {
    (200, "application/json; charset=utf-8", v.to_string())
}

fn fail(msg: &str) -> (u16, &'static str, String) {
    json_resp(json!({ "ok": false, "error": msg }))
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for part in q.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if !k.is_empty() {
                out.insert(k.to_string(), v.to_string());
            }
        }
    }
    out
}

async fn route(
    method: &str,
    path: &str,
    q: &HashMap<String, String>,
    body: &[u8],
) -> (u16, &'static str, String) {
    if method == "GET" {
        if let Some((s, ct)) = assets::get(path) {
            return (200, ct, s.to_string());
        }
        match path {
            "/api/overview" => return json_resp(api::overview().await),
            "/api/instances" => {
                return json_resp(json!({ "instances": api::instance_names() }));
            }
            "/api/klines" => {
                let pair = q.get("pair").map(String::as_str).unwrap_or("BTCUSDT");
                let interval = q.get("interval").map(String::as_str).unwrap_or("1h");
                let limit = q
                    .get("limit")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(160)
                    .clamp(20, 500);
                return json_resp(json!({ "pair": pair, "interval": interval,
                    "klines": api::klines(pair, interval, limit).await }));
            }
            _ => {}
        }
    }
    if method == "POST" && path == "/api/create" {
        let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
        return json_resp(api::create_instance(&v).await);
    }
    if method == "POST" && path == "/api/control" {
        return control(body).await;
    }
    (404, "text/plain; charset=utf-8", "404 Not Found".to_string())
}

/// 启停控制: 只接受本地已有实例名; 实盘启动必须逐字确认短语。
async fn control(body: &[u8]) -> (u16, &'static str, String) {
    let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    let cmd = v.get("cmd").and_then(Value::as_str).unwrap_or("");
    let name = v.get("name").and_then(Value::as_str).unwrap_or("");
    if !api::valid_instance(name) {
        return fail("实例配置不存在或名字不合法");
    }
    let req = match cmd {
        "start" => {
            let mode = v.get("mode").and_then(Value::as_str).unwrap_or("dry_run");
            let live = mode == "live";
            if live {
                let phrase = v.get("phrase").and_then(Value::as_str).unwrap_or("");
                if phrase != format!("确认实盘 {name}") {
                    return fail("实盘启动需逐字输入确认短语");
                }
            }
            json!({
                "cmd": "start", "name": name,
                "live": live, "demo": mode == "demo", "confirmed": live,
            })
        }
        "stop" => json!({ "cmd": "stop", "name": name }),
        _ => return fail("不支持的控制指令"),
    };
    match api::daemon_request(req).await {
        Ok(data) => json_resp(json!({ "ok": true, "data": data })),
        Err(e) => fail(&e),
    }
}

async fn respond(mut s: TcpStream, status: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    s.flush().await
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn serve(mut s: TcpStream, token: &str) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let n = s.read(&mut tmp).await?;
    if n == 0 {
        return Ok(());
    }
    buf.extend_from_slice(&tmp[..n]);
    let he = loop {
        if let Some(p) = header_end(&buf) {
            break p;
        }
        let k = s.read(&mut tmp).await?;
        if k == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..k]);
        if buf.len() > 256 * 1024 {
            return respond(s, 401, "text/plain; charset=utf-8", "请求过大").await;
        }
    };
    let head = String::from_utf8_lossy(&buf[..he]);
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let full = parts.next().unwrap_or("/").to_string();
    let mut content_len = 0usize;
    let mut bearer: Option<String> = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                bearer = v.trim().strip_prefix("Bearer ").map(str::to_string);
            }
        }
    }
    let mut body = buf[he + 4..].to_vec();
    while body.len() < content_len {
        let k = s.read(&mut tmp).await?;
        if k == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..k]);
    }
    body.truncate(content_len);

    let (path, query) = full.split_once('?').unwrap_or((full.as_str(), ""));
    // 静态资产 (HTML/CSS/JS) 不含任何数据, 不要求 token; 所有 /api/* 仍必须带 token。
    if method == "GET" {
        if let Some((asset, ct)) = assets::get(path) {
            return respond(s, 200, ct, asset).await;
        }
    }
    let q = parse_query(query);
    let given = bearer.as_deref().or_else(|| q.get("token").map(String::as_str));
    if given != Some(token) {
        return respond(s, 401, "text/plain; charset=utf-8", "请用启动时打印的完整链接打开").await;
    }
    let (status, ctype, text) = route(&method, path, &q, &body).await;
    respond(s, status, ctype, &text).await
}
