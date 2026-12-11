//! Binance USDT-M 合约 **WebSocket API 交易通道** (`wss://ws-fapi.binance.com/ws-fapi/v1`)。
//!
//! 实盘执行链路极速化 v4 (specs/plans 实盘提速): 下单/撤单从 REST 迁到 WS 长连接,
//! 省掉 TCP+TLS 握手与请求签名往返, 单笔提交延迟从 REST 的百毫秒级降到几十毫秒级。
//!
//! 协议要点 (asyncapi: binance-usdm-ws-api):
//! - 请求帧 `{"id":"..","method":"..","params":{..}}`; 响应帧 `{"id":"..","status":N,"result":{..},"error":{..}}`;
//! - 连接后必须先 `session.logon` (HMAC 签名, 参数字母序拼串, 与 REST 同算法);
//!   logon 成功后会话内请求**免逐笔签名** (免 timestamp/signature);
//! - 本模块只承载交易方法 (`order.place` / `order.cancel` / `order.modify` / `order.status`),
//!   行情流与 listenKey 用户流仍在 `futures_ws.rs`。
//!
//! 错误口径 (与引擎 OrderRegistry「结果未知」语义对齐, 单一出口在 `FuturesClient`):
//! - [`CoreError::Network`] = 请求**确定未发出** → REST 兜底安全 (下单幂等无虞);
//! - 其它变体 = 交易所权威拒绝 (Exchange) 或**已发出无响应** (结果未知) → 下单禁止 REST 重发。
//!
//! 三态映射照 `futures_ws.rs::ws_base()` 模式; **demo 无交易 WS API** (2026-12-11 实测:
//! demo-ws-fapi 302 重定向官网, demo-fapi REST 亦无 cancelReplace 路径 -5000) →
//! `ws_api_base_for` 对 demo 返回 None, auto 模式干净退化 REST。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::{SinkExt, StreamExt};
use ricow_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::client::{sign_hmac_sha256, sorted_query_string};
use crate::ws::backoff_delay;

/// 主网合约交易 WS API。
const FAPI_WS_API_MAINNET: &str = "wss://ws-fapi.binance.com/ws-fapi/v1";
/// 旧合约 testnet (stream.binancefuture.com) 同主机提供 ws-fapi 路径。
const FAPI_WS_API_TESTNET: &str = "wss://stream.binancefuture.com/ws-fapi/v1";

/// logon 完成等待上限 (超时/失败 → `connect` 报错, 调用方退化 REST)。
const LOGON_TIMEOUT: Duration = Duration::from_secs(10);
/// logon 前请求排队上限 (超限即拒, 防断线风暴积压)。
const PENDING_CAP: usize = 128;
/// 交易请求默认超时: 超时 = 已发出无响应 = 「结果未知」口径。
pub(crate) const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// 读空闲超时 (半开挂死兜底, 审计 F2/复审 #2): 口径对齐 `ws.rs::KLINE_READ_IDLE` ——
/// 币安 WS 服务器 Ping 最长 3 分钟一次 (ws.rs 实测口径), 而 ws-fapi 静默期没有连续数据帧,
/// 取 60s 会把健康空闲连接误杀成重连风暴; 300s 无任何帧 (含 Ping) 才必为死流。
/// 不兜底则 `read.next()` 永挂、logged_in 恒真、每笔请求 5s 超时误报「结果未知」且永不重连。
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 按 REST base_url 推导交易 WS API 端点; **None = 该环境无交易 WS API**。
///
/// 2026-12-11 实测 (计划第 1 节探针): 主网 `wss://ws-fapi.binance.com/ws-fapi/v1` 协议可达
/// (假 key logon → 401/-2014, 帧结构 `{id,status,error,rateLimits}` 与本实现一致);
/// **demo 无专用端点** (`wss://demo-ws-fapi.binance.com/ws-fapi/v1` 被 302 重定向到官网页面,
/// 非 WS 服务) → demo 直接 None, auto 模式干净退化 REST, 不浪费一次必然失败的 logon。
pub(crate) fn ws_api_base_for(rest_base: &str) -> Option<&'static str> {
    if rest_base.contains("demo") {
        return None;
    }
    if rest_base.contains("testnet") || rest_base.contains("binancefuture") {
        Some(FAPI_WS_API_TESTNET)
    } else {
        Some(FAPI_WS_API_MAINNET)
    }
}

/// 构造 `session.logon` 签名参数 (字母序拼串后 HMAC-SHA256, 与 REST/现货 WS-API 同一规则)。
pub(crate) fn build_logon_params(api_key: &str, secret: &str, now_ms: i64) -> Vec<(String, String)> {
    let base = vec![
        ("apiKey".to_string(), api_key.to_string()),
        ("timestamp".to_string(), now_ms.to_string()),
    ];
    let signature = sign_hmac_sha256(&sorted_query_string(&base), secret);
    let mut out = base;
    out.push(("signature".to_string(), signature));
    out
}

/// 请求帧序列化: `{"id":..,"method":..,"params":{k:v}}` (纯函数, 便于单测)。
///
/// 值原样放进 JSON (审核 F4): ws-fapi 的 params 是 JSON 值而非 URL query 分量,
/// 服务端不做 URL 解码 —— 百分号编码会把 `+`/空格发成字面 `%2B`/`%20` 破坏值,
/// JSON 序列化本身的转义已保证参数边界安全。
pub(crate) fn build_request_frame(id: &str, method: &str, params: &[(String, String)]) -> String {
    let map: serde_json::Map<String, Value> =
        params.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
    json!({"id": id, "method": method, "params": Value::Object(map)}).to_string()
}

/// 响应帧路由 (纯函数, 便于单测)。
#[derive(Debug, PartialEq)]
pub(crate) enum WsApiResponse {
    /// 带 id 的响应: status==200 → Ok(result); 否则 → Err (拒绝/结果未知口径由 message 区分)。
    Reply(CoreResult<Value>),
    /// 无 id 的无关帧 (pong / 通知)。
    Ignored,
}

pub(crate) fn route_response(v: &Value) -> WsApiResponse {
    let Some(id) = v.get("id").and_then(|i| i.as_str()) else { return WsApiResponse::Ignored };
    // 空 id 视同无关帧, 避免 pending 表键冲突。
    if id.is_empty() {
        return WsApiResponse::Ignored;
    }
    let Some(status) = v.get("status").and_then(|s| s.as_i64()) else {
        return WsApiResponse::Ignored;
    };
    if status == 200 {
        return WsApiResponse::Reply(Ok(v.get("result").cloned().unwrap_or(Value::Null)));
    }
    let message = v
        .get("error")
        .and_then(|e| e.get("msg"))
        .and_then(|m| m.as_str())
        .or_else(|| v.get("error").and_then(|e| e.as_str()))
        .unwrap_or("unknown")
        .to_string();
    WsApiResponse::Reply(Err(CoreError::Exchange(format!("ws-fapi 拒绝 (status={status}): {message}"))))
}

/// 一次交易调用: 请求 id + 帧文本 + 响应回传通道。
#[derive(Debug)]
struct WsCall {
    id: String,
    frame: String,
    resp: oneshot::Sender<CoreResult<Value>>,
}

/// ws-fapi 长连接句柄 (Clone 廉价; 内部守护任务负责 logon/路由/重连)。
#[derive(Clone, Debug)]
pub(crate) struct WsApiClient {
    tx: mpsc::Sender<WsCall>,
    logged_in: Arc<AtomicBool>,
}

impl WsApiClient {
    /// 建立连接并完成 `session.logon` 后才返回 (就绪语义与用户流订阅同口径)。
    ///
    /// 失败 (网络/DNS/logon 被拒/超时) 直接返回 Err, 不静默重连 —— 由 `FuturesClient`
    /// 决定退化 REST 与重试节奏。logon 成功后的断线重连由内部守护任务负责。
    pub(crate) async fn connect(url: &str, api_key: &str, secret: &str) -> CoreResult<Self> {
        let (tx, rx) = mpsc::channel::<WsCall>(PENDING_CAP);
        let logged_in = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = oneshot::channel::<CoreResult<()>>();
        let flag = logged_in.clone();
        let url = url.to_string();
        let api_key = api_key.to_string();
        let secret = secret.to_string();
        tokio::spawn(async move {
            run_supervisor(url, api_key, secret, rx, flag, ready_tx).await;
        });
        match tokio::time::timeout(LOGON_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(Self { tx, logged_in }),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(CoreError::Network("ws-fapi 守护任务提前退出 (未建立会话)".into())),
            Err(_) => Err(CoreError::Network(format!(
                "ws-fapi logon 超时 ({}s)",
                LOGON_TIMEOUT.as_secs()
            ))),
        }
    }

    /// 发送交易请求并等待响应。
    ///
    /// 错误分类 (调用方据此决定 REST 兜底, 见模块头「错误口径」):
    /// - `Network` = 确定未发出 (未登录 / 队列满 / 连接任务退出) → 兜底安全;
    /// - `Exchange` = 交易所拒绝, 或**已发出后断线/超时** → 结果未知, 下单禁止重发。
    pub(crate) async fn request(&self, method: &str, params: Vec<(String, String)>) -> CoreResult<Value> {
        self.request_timeout(method, params, DEFAULT_REQUEST_TIMEOUT).await
    }

    pub(crate) async fn request_timeout(
        &self,
        method: &str,
        params: Vec<(String, String)>,
        timeout: Duration,
    ) -> CoreResult<Value> {
        if !self.logged_in.load(Ordering::Acquire) {
            return Err(CoreError::Network(format!("ws-fapi 未登录, 请求未发出: {method}")));
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let frame = build_request_frame(&id, method, &params);
        let (resp_tx, resp_rx) = oneshot::channel();
        // try_send: 队列满 (断线积压) 视为未发出 → 可安全兜底。
        if self.tx.try_send(WsCall { id, frame, resp: resp_tx }).is_err() {
            return Err(CoreError::Network(format!("ws-fapi 通道不可用, 请求未发出: {method}")));
        }
        // 入队后可能已写出 → 超时/通道断裂一律按「结果未知」口径。
        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(CoreError::Exchange(format!(
                "ws-fapi {method} 结果未知: 守护任务退出, 响应通道断裂"
            ))),
            Err(_) => Err(CoreError::Exchange(format!(
                "ws-fapi {method} 结果未知: {}ms 内未收到响应",
                timeout.as_millis()
            ))),
        }
    }
}

/// 会话退出原因。
enum SessionEnd {
    /// 消费端 (句柄) 全部 drop → 守护终止。
    Shutdown,
}

/// 连接守护: 首连失败交给调用方; logon 就绪后断线 → 指数退避重连 + 重新 logon。
async fn run_supervisor(
    url: String,
    api_key: String,
    secret: String,
    mut rx: mpsc::Receiver<WsCall>,
    logged_in: Arc<AtomicBool>,
    ready: oneshot::Sender<CoreResult<()>>,
) {
    let mut ready = Some(ready);
    let mut retry = 0u32;
    loop {
        match session(&url, &api_key, &secret, &mut rx, &logged_in, &mut ready).await {
            Ok(SessionEnd::Shutdown) => {
                logged_in.store(false, Ordering::Release);
                return;
            }
            Err(e) => {
                logged_in.store(false, Ordering::Release);
                if let Some(r) = ready.take() {
                    // 首连失败 → 如实交给 connect 调用方 (不静默重连)
                    let _ = r.send(Err(e));
                    return;
                }
                retry += 1;
                let delay = backoff_delay(retry);
                tracing::warn!(target: "bn.ws", error = %e, retry, delay_ms = delay.as_millis(), "ws-fapi 断线, 重连中");
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// 单轮会话: 连接 → logon → 双向转发 (请求出 / 响应入) → 断线返回 Err。
///
/// 断线时: 未写出的排队请求回 `Network` (兜底安全); 已写出未响应的回 `Exchange` (结果未知)。
async fn session(
    url: &str,
    api_key: &str,
    secret: &str,
    rx: &mut mpsc::Receiver<WsCall>,
    logged_in: &AtomicBool,
    ready: &mut Option<oneshot::Sender<CoreResult<()>>>,
) -> CoreResult<SessionEnd> {
    let (ws_stream, _) = connect_async(url).await.map_err(|e| CoreError::Network(e.to_string()))?;
    let (mut write, mut read) = ws_stream.split();

    // logon (会话认证; 就绪前请求排队, 就绪后直发)
    let logon_params = build_logon_params(api_key, secret, Utc::now().timestamp_millis());
    let logon_frame = build_request_frame("ricow-logon", "session.logon", &logon_params);
    write.send(Message::Text(logon_frame.into())).await.map_err(|e| CoreError::Network(e.to_string()))?;

    let mut pending: HashMap<String, oneshot::Sender<CoreResult<Value>>> = HashMap::new();
    let mut queue: VecDeque<WsCall> = VecDeque::new();
    let mut logged = false;
    // 复审 #1: 空闲截止时间**只被收到的帧重置** —— select! 每轮重建分支 future, 若把
    // timeout 直接包在 read.next() 上, 每笔发送都会重置倒计时, 「活跃下单 + 半开」
    // 恰好永不触发兜底 (正是 F2 要修的状态)。sleep_until(deadline) 重建时期限不变,
    // 仅读分支完成时后移。
    let mut idle_deadline = tokio::time::Instant::now() + READ_IDLE_TIMEOUT;

    loop {
        tokio::select! {
            call = rx.recv() => {
                match call {
                    Some(call) => {
                        // 断线重连窗口内积压: 排队等 logon (超限由 try_send 直接拒, 口径=未发出)
                        if logged {
                            flush_call(&mut write, call, &mut pending, &mut queue).await?;
                        } else {
                            queue.push_back(call);
                        }
                    }
                    None => {
                        // 句柄全部 drop: 未写出的排队请求按「未发出」如实回错
                        fail_queue(&mut queue, "ws-fapi 会话关闭, 请求未发出");
                        return Ok(SessionEnd::Shutdown);
                    }
                }
            }
            // 半开挂死兜底 (审核 F2/复审 #1): 到截止仍无任何帧 (含 Ping) = 死流 → 清账重连。
            _ = tokio::time::sleep_until(idle_deadline) => {
                fail_pending_unknown(&mut pending, "ws-fapi 读空闲超时 (半开?)");
                fail_queue(&mut queue, "ws-fapi 读空闲超时");
                return Err(CoreError::Network(
                    "ws-fapi 读空闲超时 (半开连接?)".into(),
                ));
            }
            msg = read.next() => {
                // 收到任何帧 (响应/Ping) 即证明流活着: 后移空闲截止 (复审 #1)。
                idle_deadline = tokio::time::Instant::now() + READ_IDLE_TIMEOUT;
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                        // logon 确认 (id=ricow-logon)
                        if v.get("id").and_then(|i| i.as_str()) == Some("ricow-logon") {
                            match route_response(&v) {
                                WsApiResponse::Reply(Ok(_)) => {
                                    logged = true;
                                    logged_in.store(true, Ordering::Release);
                                    if let Some(r) = ready.take() {
                                        let _ = r.send(Ok(()));
                                    }
                                    tracing::info!(target: "bn.ws", "ws-fapi session.logon OK");
                                    while let Some(call) = queue.pop_front() {
                                        flush_call(&mut write, call, &mut pending, &mut queue).await?;
                                    }
                                }
                                WsApiResponse::Reply(Err(e)) => {
                                    return Err(CoreError::Auth(format!("ws-fapi logon 失败: {e}")));
                                }
                                WsApiResponse::Ignored => {}
                            }
                            continue;
                        }
                        match route_response(&v) {
                            WsApiResponse::Reply(r) => {
                                if let Some(id) = v.get("id").and_then(|i| i.as_str()) {
                                    if let Some(tx) = pending.remove(id) {
                                        let _ = tx.send(r);
                                    }
                                }
                            }
                            WsApiResponse::Ignored => {}
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let _ = write.send(Message::Pong(data)).await;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        fail_pending_unknown(&mut pending, "ws-fapi 连接断开");
                        fail_queue(&mut queue, "ws-fapi 连接断开, 请求未发出");
                        return Err(CoreError::Network("ws-fapi 连接断开".into()));
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// 写出请求; 失败时把**其余**在途/排队请求一并如实清账 (结果未知 / 未发出), 再上抛断线。
async fn flush_call(
    write: &mut (impl SinkExt<Message> + Unpin),
    call: WsCall,
    pending: &mut HashMap<String, oneshot::Sender<CoreResult<Value>>>,
    queue: &mut VecDeque<WsCall>,
) -> CoreResult<()> {
    match send_call(write, call, pending).await {
        Ok(()) => Ok(()),
        Err(e) => {
            fail_pending_unknown(pending, "ws-fapi 写出失败");
            fail_queue(queue, "ws-fapi 写出失败");
            Err(e)
        }
    }
}

/// 写出一个请求并登记响应路由; 写失败 = 可能已发出 → 按「结果未知」回错。
async fn send_call(
    write: &mut (impl SinkExt<Message> + Unpin),
    call: WsCall,
    pending: &mut HashMap<String, oneshot::Sender<CoreResult<Value>>>,
) -> CoreResult<()> {
    if write.send(Message::Text(call.frame.into())).await.is_err() {
        let _ = call.resp.send(Err(CoreError::Exchange("ws-fapi 写出失败, 结果未知".into())));
        return Err(CoreError::Network("ws-fapi 写出失败".into()));
    }
    if pending.insert(call.id, call.resp).is_some() {
        tracing::warn!(target: "bn.ws", "ws-fapi 请求 id 冲突 (uuid 碰撞, 不应发生)");
    }
    Ok(())
}

fn fail_queue(queue: &mut VecDeque<WsCall>, reason: &str) {
    while let Some(call) = queue.pop_front() {
        let _ = call.resp.send(Err(CoreError::Network(format!("{reason}, 请求未发出"))));
    }
}

fn fail_pending_unknown(pending: &mut HashMap<String, oneshot::Sender<CoreResult<Value>>>, reason: &str) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(CoreError::Exchange(format!("{reason}, 结果未知"))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ws_api_base_maps_hosts() {
        assert_eq!(ws_api_base_for("https://fapi.binance.com"), Some(FAPI_WS_API_MAINNET));
        // demo 无交易 WS API (2026-12-11 实测 302 重定向) → None, auto 退化 REST
        assert_eq!(ws_api_base_for("https://demo-fapi.binance.com"), None);
        assert_eq!(ws_api_base_for("https://stream.binancefuture.com"), Some(FAPI_WS_API_TESTNET));
        assert_eq!(ws_api_base_for("https://testnet.binancefuture.com"), Some(FAPI_WS_API_TESTNET));
    }

    #[test]
    fn test_build_logon_params_signed() {
        let p = build_logon_params("KEY123", "SECRET", 1700000000000);
        let sig = p.iter().find(|(k, _)| k == "signature").unwrap().1.clone();
        assert_eq!(sig.len(), 64);
        // 与手工对字母序串签名一致 (apiKey 在 timestamp 前)
        let expect = sign_hmac_sha256("apiKey=KEY123&timestamp=1700000000000", "SECRET");
        assert_eq!(sig, expect);
    }

    #[test]
    fn test_build_request_frame_keeps_values_verbatim() {
        // 审核 F4: JSON 值原样传输 (服务端不解 URL 编码), 特殊字符由 JSON 转义保证边界
        let frame = build_request_frame(
            "abc",
            "order.place",
            &[("symbol".into(), "BTCUSDT".into()), ("odd".into(), "a&b=c d+e".into())],
        );
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["id"], "abc");
        assert_eq!(v["method"], "order.place");
        assert_eq!(v["params"]["symbol"], "BTCUSDT");
        assert_eq!(v["params"]["odd"], "a&b=c d+e");
    }

    #[test]
    fn test_route_response_variants() {
        // 200 → result
        let ok: Value = serde_json::json!({"id":"1","status":200,"result":{"orderId":7}});
        assert!(matches!(route_response(&ok), WsApiResponse::Reply(Ok(v)) if v["orderId"] == 7));
        // 200 无 result → Null
        let nullr: Value = serde_json::json!({"id":"1","status":200});
        assert!(matches!(route_response(&nullr), WsApiResponse::Reply(Ok(Value::Null))));
        // 非 200 → Exchange (拒绝口径)
        let err: Value =
            serde_json::json!({"id":"1","status":-2019,"error":{"code":-2019,"msg":"Margin is insufficient."}});
        match route_response(&err) {
            WsApiResponse::Reply(Err(CoreError::Exchange(m))) => assert!(m.contains("Margin is insufficient")),
            other => panic!("unexpected {other:?}"),
        }
        // 无 id / 空 id / 无 status → Ignored
        assert_eq!(route_response(&json!({"event":{}})), WsApiResponse::Ignored);
        assert_eq!(route_response(&json!({"id":"","status":200})), WsApiResponse::Ignored);
        assert_eq!(route_response(&json!({"id":"x"})), WsApiResponse::Ignored);
    }

    #[tokio::test]
    async fn test_request_not_logged_in_is_network_err() {
        // 不经 connect, 手工构造未登录句柄 → 请求必须回 Network (兜底安全口径), 不触网。
        let (tx, _rx) = mpsc::channel(4);
        let c = WsApiClient { tx, logged_in: Arc::new(AtomicBool::new(false)) };
        let e = c.request("order.place", vec![]).await.unwrap_err();
        assert!(matches!(e, CoreError::Network(_)), "未登录必须按未发出口径: {e}");
    }

    #[tokio::test]
    async fn test_request_queue_full_is_network_err() {
        // 登录标志置真但通道满 → try_send 失败 → Network (未发出), 不触网。
        let (tx, _rx) = mpsc::channel(1);
        let c = WsApiClient { tx: tx.clone(), logged_in: Arc::new(AtomicBool::new(true)) };
        // 占满队列 (rx 不消费)
        let (r1, _k1) = oneshot::channel();
        tx.try_send(WsCall { id: "x".into(), frame: "{}".into(), resp: r1 }).unwrap();
        let e = c.request("order.cancel", vec![]).await.unwrap_err();
        assert!(matches!(e, CoreError::Network(_)), "队列满必须按未发出口径: {e}");
    }

    // ---- 回环 mock WS server (只绑 127.0.0.1, 审计 H-6 口径; 不触网) ----

    type MockStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn next_text(r: &mut futures::stream::SplitStream<MockStream>) -> Value {
        while let Some(Ok(Message::Text(t))) = r.next().await {
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                return v;
            }
        }
        panic!("mock ws-fapi 流提前结束");
    }

    async fn send_json(w: &mut futures::stream::SplitSink<MockStream, Message>, v: Value) {
        w.send(Message::Text(v.to_string().into())).await.expect("mock 发送失败");
    }

    /// 端到端 (本地): logon 就绪 → order.place 按 id 路由成功 → order.cancel 业务拒绝回 Exchange。
    #[tokio::test]
    async fn test_ws_api_logon_and_request_routing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream).await.expect("ws 握手");
            let (mut w, mut r) = ws.split();
            let logon = next_text(&mut r).await;
            assert_eq!(logon["method"], "session.logon");
            assert_eq!(
                logon["params"]["signature"].as_str().map(str::len),
                Some(64),
                "logon 必须带签名"
            );
            send_json(&mut w, json!({"id": logon["id"], "status": 200, "result": {"sessionConnected": true}})).await;
            let place = next_text(&mut r).await;
            assert_eq!(place["method"], "order.place");
            assert_eq!(place["params"]["symbol"], "BTCUSDT");
            send_json(&mut w, json!({"id": place["id"], "status": 200, "result": {"orderId": 42, "status": "NEW"}})).await;
            let cancel = next_text(&mut r).await;
            send_json(
                &mut w,
                json!({"id": cancel["id"], "status": -2011, "error": {"code": -2011, "msg": "Unknown order sent."}}),
            )
            .await;
            tokio::time::sleep(Duration::from_secs(2)).await; // 保持连接供断言
        });

        let c = WsApiClient::connect(&format!("ws://{addr}/ws-fapi/v1"), "K", "S")
            .await
            .expect("logon 就绪");
        let r = c
            .request("order.place", vec![("symbol".into(), "BTCUSDT".into()), ("side".into(), "BUY".into())])
            .await
            .expect("place 应成功");
        assert_eq!(r["orderId"], 42);
        let e = c.request("order.cancel", vec![("symbol".into(), "BTCUSDT".into())]).await.unwrap_err();
        assert!(matches!(&e, CoreError::Exchange(m) if m.contains("Unknown order")), "业务拒绝须 Exchange 口径: {e}");
        server.abort();
    }

    /// logon 被拒 → connect 如实报错 (Auth), 不静默重连、不挂死。
    #[tokio::test]
    async fn test_ws_api_logon_rejected_fails_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream).await.expect("ws 握手");
            let (mut w, mut r) = ws.split();
            let logon = next_text(&mut r).await;
            send_json(&mut w, json!({"id": logon["id"], "status": 401, "error": {"code": 2, "msg": "Invalid API-key."}})).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let e = WsApiClient::connect(&format!("ws://{addr}/ws-fapi/v1"), "BAD", "S").await.unwrap_err();
        assert!(matches!(&e, CoreError::Auth(m) if m.contains("Invalid API-key")), "logon 拒绝须 Auth 口径: {e}");
        server.abort();
    }

    /// 并发多路复用: 两笔在途请求乱序回帧, 按 id 各归各的响应。
    #[tokio::test]
    async fn test_ws_api_concurrent_requests_route_by_id() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("取本地地址");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream).await.expect("ws 握手");
            let (mut w, mut r) = ws.split();
            let logon = next_text(&mut r).await;
            send_json(&mut w, json!({"id": logon["id"], "status": 200, "result": {}})).await;
            let f1 = next_text(&mut r).await;
            let f2 = next_text(&mut r).await;
            // 故意乱序回 (第二笔先回)
            send_json(&mut w, json!({"id": f2["id"], "status": 200, "result": {"seq": 2}})).await;
            send_json(&mut w, json!({"id": f1["id"], "status": 200, "result": {"seq": 1}})).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let c = WsApiClient::connect(&format!("ws://{addr}/ws-fapi/v1"), "K", "S").await.expect("logon 就绪");
        let a = c.request("order.place", vec![("n".into(), "1".into())]);
        let b = c.request("order.status", vec![("n".into(), "2".into())]);
        let (ra, rb) = tokio::join!(a, b);
        assert_eq!(ra.expect("a 路由")["seq"], 1);
        assert_eq!(rb.expect("b 路由")["seq"], 2);
        server.abort();
    }
}
