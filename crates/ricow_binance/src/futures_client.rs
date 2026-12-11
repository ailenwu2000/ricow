//! Binance USDT-M 合约 (fapi) 签名交易客户端。
//!
//! 与现货 `client::BinanceClient` 平行: HMAC-SHA256 签名 REST 客户端, 但面向 fapi
//! (`/fapi/v1/order` `/fapi/v2/account` 等), 覆盖下单/撤单/账户/持仓/杠杆/保证金模式/双向持仓。
//! 仅公共行情数据源见 `futures_data` (K 线/MMR, 无密钥)。
//!
//! - 域名: `fapi.binance.com`; `RICOW_FAPI_BASE_URL` 环境变量可覆盖 → demo 平台 `https://demo-fapi.binance.com`
//!   (2026-09-04 实测 demo key 与旧 testnet.binance.vision 不互通, 勿混用, 见 specs/testnet.md)。
//! - 错误体与现货同构 `{-code, -msg}`, 复用 `check_bn_response` 解析。
//! - 2026-09-04 建 (testnet 联调计划 T4, specs/plans/2026-09-04_213220-bn-demo-live-test)。

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ricow_core::{
    Balance, CoreError, CoreResult, FundingIncome, Kline, Market, OrderBook, OrderInfo, TimeInForce,
    TradeFee,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::client::{
    build_query_string, check_bn_response, dec_fee_rate, parse_levels, sign_hmac_sha256,
    validate_base_url, warn_base_url_override,
};
use crate::retry::{send_with_retry, status_error, RequestKind, RetryPolicy};
use crate::ws_api::{ws_api_base_for, WsApiClient};

/// USDT-M 合约主网 REST。
const FAPI_MAINNET_REST: &str = "https://fapi.binance.com";

/// ws-fapi 连接失败后的重试间隔 (期间交易请求直接走 REST 兜底, 不逐笔试连)。
const WS_CONNECT_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// 交易通道选择 (`[exchange] trade_channel`; 兼作 WS/REST 延迟 A/B 测量开关)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TradeChannel {
    /// WS 优先, 未发出类失败自动退化 REST (默认)。
    #[default]
    Auto,
    /// 严格 WS: WS 不可用/失败不回退 (暴露 WS 真实往返)。
    Ws,
    /// 严格 REST: 完全不建 WS 交易连接 (改造前行为基线)。
    Rest,
}

impl TradeChannel {
    /// 解析配置值 (未知值 → InvalidArgument, 配置层硬失败不静默)。
    pub fn parse(s: &str) -> CoreResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ws" => Ok(Self::Ws),
            "rest" => Ok(Self::Rest),
            other => Err(CoreError::InvalidArgument(format!(
                "trade_channel 未知值: {other} (合法: auto|ws|rest)"
            ))),
        }
    }
}

/// 构建带超时的 reqwest 客户端。
///
/// `redirect::Policy::none()` (审计 H-6): 默认重定向策略会把签名与 `X-MBX-APIKEY`
/// 自定义头带到跳转目标主机, API 客户端一律不跟随重定向。
fn build_http() -> CoreResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| CoreError::Network(e.to_string()))
}

/// Binance USDT-M 合约签名交易客户端。
///
/// `Clone` 仅为 WebSocket 侧需要(keepalive 任务持有独立副本发签名 PUT), 不涉及任何共享可变状态。
/// `ws` 槽位用 `Arc` 包裹 —— 克隆体共享同一条 ws-fapi 交易连接 (懒建, 见 `ws_trade`)。
#[derive(Clone)]
pub struct FuturesClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    secret_key: Option<String>,
    trade_channel: TradeChannel,
    ws: std::sync::Arc<tokio::sync::Mutex<WsTradeSlot>>,
    /// 签名时间戳偏移 (ms, 本地→交易所方向): 本机 NTP 失准或 demo 服务器集群时钟互差时,
    /// 用负偏移让 timestamp 保守落后, 避免间歇 `-1021 ... ahead of the server's time`
    /// (2026-12-11 demo 实测)。默认 0 = 行为与旧版一致。克隆体共享 (Arc), 一次设置全局生效。
    clock_offset_ms: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

/// ws-fapi 交易连接槽位: 懒建句柄 + 失败退避水位。
#[derive(Default)]
struct WsTradeSlot {
    client: Option<WsApiClient>,
    next_attempt: Option<tokio::time::Instant>,
}

impl fmt::Debug for FuturesClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FuturesClient")
            .field("base_url", &self.base_url)
            .field("has_key", &self.api_key.is_some())
            .field("trade_channel", &self.trade_channel)
            .finish()
    }
}

impl FuturesClient {
    /// 主网无凭据客户端 (只读账户类端点不可用; 主要用于对称测试/未来扩展)。
    ///
    /// 审计 低危 #5: **故意不实现 `Default`**。构造要过 base_url 白名单 (`validate_base_url`),
    /// 有真实失败面; 早先的 `impl Default { Self::new().expect(...) }` 把这条失败路径藏进
    /// `expect` —— 一旦 `RICOW_FAPI_BASE_URL` 被设成白名单外的主机, **任何**触发 `Default`
    /// 的泛型代码 (含 `unwrap_or_default()` / `#[derive(Default)]` 的字段) 都会直接 panic,
    /// 绕过调用方本该处理的 `CoreResult`。需要默认实例请显式调 [`Self::new`] 并处理错误。
    pub fn new() -> CoreResult<Self> {
        let http = crate::client::shared_http().map_or_else(build_http, Ok)?;
        // 域名可配置 (代理/测试环境): RICOW_FAPI_BASE_URL 覆盖, 缺省主网。
        let env = std::env::var("RICOW_FAPI_BASE_URL").ok();
        let base_url = env.clone().unwrap_or_else(|| FAPI_MAINNET_REST.to_string());
        validate_base_url(&base_url)?;
        if env.is_some() {
            warn_base_url_override("RICOW_FAPI_BASE_URL", &base_url);
        }
        Ok(Self {
            http,
            base_url,
            api_key: None,
            secret_key: None,
            trade_channel: TradeChannel::default(),
            ws: std::sync::Arc::new(tokio::sync::Mutex::new(WsTradeSlot::default())),
            clock_offset_ms: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        })
    }

    /// 带凭据构造 (测试网联调/实盘共用)。base_url 可显式传, None 时读 `RICOW_FAPI_BASE_URL` env。
    pub fn with_credentials(
        api_key: String,
        secret_key: String,
        base_url: Option<String>,
    ) -> CoreResult<Self> {
        let http = crate::client::shared_http().map_or_else(build_http, Ok)?;
        let base_url = match base_url {
            Some(u) => u,
            None => {
                let env = std::env::var("RICOW_FAPI_BASE_URL").ok();
                let u = env.clone().unwrap_or_else(|| FAPI_MAINNET_REST.to_string());
                if env.is_some() {
                    warn_base_url_override("RICOW_FAPI_BASE_URL", &u);
                }
                u
            }
        };
        validate_base_url(&base_url)?;
        Ok(Self {
            http,
            base_url,
            api_key: Some(api_key),
            secret_key: Some(secret_key),
            trade_channel: TradeChannel::default(),
            ws: std::sync::Arc::new(tokio::sync::Mutex::new(WsTradeSlot::default())),
            clock_offset_ms: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        })
    }

    /// 设置签名时间戳偏移 (ms)。见 `clock_offset_ms` 字段注释。
    pub fn set_clock_offset_ms(&self, offset_ms: i64) {
        self.clock_offset_ms.store(offset_ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 设置交易通道策略 (默认 `Auto` = WS 优先 REST 兜底)。
    pub fn with_trade_channel(mut self, ch: TradeChannel) -> Self {
        self.trade_channel = ch;
        if ch == TradeChannel::Rest {
            // 显式 REST: 释放已建的 WS 句柄 (若有), 守护任务随句柄 drop 退出。
            if let Ok(mut slot) = self.ws.try_lock() {
                slot.client = None;
            }
        }
        self
    }

    pub fn trade_channel(&self) -> TradeChannel {
        self.trade_channel
    }

    /// 懒建/复用 ws-fapi 交易连接; `Rest` 模式或建连失败 (含退避窗口内) 返回 None。
    ///
    /// `try_lock` 抢不到 (另一任务正在建连) 直接返回 None → 调用方走 REST, 不排队等锁 ——
    /// 建连最坏耗时 LOGON_TIMEOUT, 绝不能把下单主路径卡在锁上。
    async fn ws_trade(&self) -> Option<WsApiClient> {
        if self.trade_channel == TradeChannel::Rest {
            return None;
        }
        let (api_key, secret_key) = self.ensure_credentials().ok()?;
        let mut slot = self.ws.try_lock().ok()?;
        if let Some(c) = slot.client.as_ref() {
            return Some(c.clone());
        }
        if let Some(at) = slot.next_attempt {
            if tokio::time::Instant::now() < at {
                return None;
            }
        }
        let Some(url) = ws_api_base_for(&self.base_url) else {
            // 该环境无交易 WS API (demo): 不试连, 直接 REST
            return None;
        };
        match WsApiClient::connect(url, api_key, secret_key).await {
            Ok(c) => {
                tracing::info!(target: "bn.ws", url, "ws-fapi 交易通道就绪");
                slot.client = Some(c.clone());
                Some(c)
            }
            Err(e) => {
                slot.next_attempt =
                    Some(tokio::time::Instant::now() + WS_CONNECT_RETRY_INTERVAL);
                tracing::warn!(target: "bn.ws", error = %e, "ws-fapi 建连失败, 退化 REST");
                None
            }
        }
    }

    /// 显式指定 REST 域名 (覆盖 `RICOW_FAPI_BASE_URL`; demo/测试网用)。
    ///
    /// 主机必须在白名单内 (审计 H-6), 否则返回错误。
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> CoreResult<Self> {
        let base_url = base_url.into();
        validate_base_url(&base_url)?;
        self.base_url = base_url;
        Ok(self)
    }

    fn ensure_credentials(&self) -> CoreResult<(&str, &str)> {
        let api_key = self
            .api_key
            .as_deref()
            .ok_or_else(|| CoreError::Auth("fapi api key not configured".into()))?;
        let secret_key = self
            .secret_key
            .as_deref()
            .ok_or_else(|| CoreError::Auth("fapi secret key not configured".into()))?;
        Ok((api_key, secret_key))
    }

    // ---- 公开数据 (免 key, 对称 futures_data) ----

    /// 最新标记价格与资金费率 (premiumIndex)。
    pub async fn get_premium_index(&self, symbol: &str) -> CoreResult<Value> {
        let symbol = crate::client::encode_query_component(symbol);
        let url = format!("{}/fapi/v1/premiumIndex?symbol={symbol}", self.base_url);
        self.get_json(&url).await
    }

    /// 合约交易对列表 (fapi exchangeInfo): 过滤 TRADING + PERPETUAL ∪ TRADIFI_PERPETUAL,
    /// 解析 LOT_SIZE/PRICE_FILTER/MIN_NOTIONAL。
    ///
    /// v4: TradFi 股票/商品永续 (contractType=TRADIFI_PERPETUAL, 2026-12-11 demo 实测 30 个)
    /// 必须放行 —— 否则实盘启动在过滤器解析处就被挡 ("交易所列表未含交易对 TSLAUSDT")。
    pub async fn get_exchange_info(&self) -> CoreResult<Vec<Market>> {
        let url = format!("{}/fapi/v1/exchangeInfo", self.base_url);
        let raw: Value = self.get_json(&url).await?;
        let symbols =
            raw["symbols"].as_array().ok_or_else(|| CoreError::Parse("missing symbols".into()))?;

        let markets: Vec<Market> = symbols
            .iter()
            .filter_map(|s| parse_perp_symbol(s, &["PERPETUAL", "TRADIFI_PERPETUAL"]))
            .collect();

        Ok(markets)
    }

    /// 交易所服务器时间 (`GET /fapi/v1/time`) —— 合约实盘时钟预检的数据源。
    ///
    /// 必须用**合约自己的**时间: 实测现货/合约 demo 服务器时间相差 1.5~1.9s, 用现货口径校合约会白做。
    pub async fn server_time(&self) -> CoreResult<DateTime<Utc>> {
        let url = format!("{}/fapi/v1/time", self.base_url);
        let v: Value = self.get_json(&url).await?;
        let ms = v["serverTime"]
            .as_i64()
            .ok_or_else(|| CoreError::Parse("missing serverTime".into()))?;
        DateTime::from_timestamp_millis(ms)
            .ok_or_else(|| CoreError::Parse(format!("invalid serverTime: {ms}")))
    }

    /// 合约 K 线 (`GET /fapi/v1/klines`): 与现货同构解析, 复用通用分页实现。
    pub async fn get_klines(
        &self,
        symbol: &str,
        interval: &str,
        limit: u32,
    ) -> CoreResult<Vec<Kline>> {
        crate::client::fetch_klines_paged(
            &self.http,
            &self.base_url,
            "/fapi/v1/klines",
            symbol,
            interval,
            limit,
            None,
        )
        .await
    }

    /// 合约盘口快照 (`GET /fapi/v1/depth`)。
    /// 截止到 `end_ms` 的 K 线 (回测按自然年月分段用)。
    pub async fn get_klines_ending_at(
        &self,
        symbol: &str,
        interval: &str,
        limit: u32,
        end_ms: i64,
    ) -> CoreResult<Vec<Kline>> {
        crate::client::fetch_klines_paged(
            &self.http,
            &self.base_url,
            "/fapi/v1/klines",
            symbol,
            interval,
            limit,
            Some(end_ms),
        )
        .await
    }

    pub async fn get_depth(&self, symbol: &str, limit: u32) -> CoreResult<OrderBook> {
        let url = format!(
            "{}/fapi/v1/depth?symbol={}&limit={limit}",
            self.base_url,
            crate::client::encode_query_component(&symbol.to_uppercase())
        );
        let v: Value = self.get_json(&url).await?;
        Ok(OrderBook {
            bids: parse_levels(v["bids"].as_array()),
            asks: parse_levels(v["asks"].as_array()),
            timestamp: Utc::now(),
        })
    }

    /// 拉取盘口快照 (含 `lastUpdateId`) —— WS 盘口重连后重建累计盘口用 (审计 H-4)。
    pub(crate) async fn depth_snapshot(
        &self,
        symbol: &str,
        limit: u32,
    ) -> CoreResult<(u64, OrderBook)> {
        let url = format!(
            "{}/fapi/v1/depth?symbol={}&limit={limit}",
            self.base_url,
            crate::client::encode_query_component(&symbol.to_uppercase())
        );
        let v: Value = self.get_json(&url).await?;
        let last_update_id = v["lastUpdateId"].as_u64().unwrap_or(0);
        Ok((
            last_update_id,
            OrderBook {
                bids: parse_levels(v["bids"].as_array()),
                asks: parse_levels(v["asks"].as_array()),
                timestamp: Utc::now(),
            },
        ))
    }

    /// listenKey 生命周期 (`POST/PUT/DELETE /fapi/v1/listenKey`) —— 合约用户数据流入口。
    ///
    /// 现货的 legacy listenKey 已于 2026-02-20 被币安下线(改走 WS-API), 但**合约 listenKey 仍在服务**
    /// (2026-09-13 实测 200); 有效期 60 分钟, 30 分钟续期一次。
    pub async fn create_listen_key(&self) -> CoreResult<String> {
        let v = self.signed_post("/fapi/v1/listenKey", &[]).await?;
        v["listenKey"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| CoreError::Parse("missing listenKey".into()))
    }

    /// 续期 listenKey (建议每 30 分钟)。
    pub async fn keepalive_listen_key(&self, listen_key: &str) -> CoreResult<()> {
        let params = vec![("listenKey".to_string(), listen_key.to_string())];
        self.signed_put("/fapi/v1/listenKey", &params).await?;
        Ok(())
    }

    /// 关闭 listenKey (停机清理, 失败不影响主流程)。
    pub async fn close_listen_key(&self, listen_key: &str) -> CoreResult<()> {
        let params = vec![("listenKey".to_string(), listen_key.to_string())];
        self.signed_delete("/fapi/v1/listenKey", &params).await?;
        Ok(())
    }

    /// 按资产查余额 (`GET /fapi/v2/balance`): 缺失资产返回 0 (不报错)。
    pub async fn balance_of(&self, asset: &str) -> CoreResult<Balance> {
        let v = self.signed_get("/fapi/v2/balance", &[]).await?;
        let target = asset.to_uppercase();
        let found = v.as_array().and_then(|arr| {
            arr.iter().find(|b| {
                b["asset"].as_str().map(|a| a.eq_ignore_ascii_case(&target)).unwrap_or(false)
            })
        });
        match found {
            Some(b) => Ok(Balance {
                asset: target,
                free: Decimal::from_str(b["availableBalance"].as_str().unwrap_or("0"))
                    .unwrap_or_default(),
                locked: Decimal::from_str(b["balance"].as_str().unwrap_or("0")).unwrap_or_default(),
            }),
            None => Ok(Balance { asset: target, free: Decimal::ZERO, locked: Decimal::ZERO }),
        }
    }

    /// 资金费/收益流水 (`GET /fapi/v1/income`): 014 FR-001 —— 实盘资金费以**交易所账单**为准(不自算)。
    ///
    /// `income_type` 常用 `FUNDING_FEE`; `start_ms` = 增量拉取水位(毫秒); `limit` 上限 1000。
    pub async fn income(
        &self,
        income_type: &str,
        start_ms: i64,
        limit: u32,
    ) -> CoreResult<Vec<FundingIncome>> {
        let params = vec![
            ("incomeType".to_string(), income_type.to_string()),
            ("startTime".to_string(), start_ms.to_string()),
            ("limit".to_string(), limit.to_string()),
        ];
        let v = self.signed_get("/fapi/v1/income", &params).await?;
        Ok(parse_income(&v))
    }

    // ---- 账户 / 持仓 (签名 GET) ----

    /// 合约账户 (fapi/v2/account): 返回 JSON, 含 availableBalance/positions 等原始结构。
    pub async fn get_account(&self) -> CoreResult<Value> {
        self.signed_get("/fapi/v2/account", &[]).await
    }

    /// 可用余额 (availableBalance, USDT 计价口径; 从 account JSON 提取, 便于调用方断言)。
    pub async fn available_balance(&self) -> CoreResult<Decimal> {
        let v = self.get_account().await?;
        v["availableBalance"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .ok_or_else(|| CoreError::Parse("missing availableBalance".into()))
    }

    /// 某 symbol 持仓 (positionRisk): 返回该 symbol 全部 positionSide 条目 (含空仓 amount=0)。
    pub async fn get_positions(&self, symbol: &str) -> CoreResult<Value> {
        let params = vec![("symbol".to_string(), symbol.to_uppercase())];
        self.signed_get("/fapi/v2/positionRisk", &params).await
    }

    /// `GET /fapi/v1/commissionRate?symbol=X` → 合约交易对单边 maker/taker 费率。
    ///
    /// 2026-12-11 demo 实测: **TradFi symbol 响应字段是 `makerCommissionRate`/`takerCommissionRate`**
    /// (加密永续是 `makerCommission`/`takerCommission`), 两种字段名都取。
    pub async fn commission_rate(&self, symbol: &str) -> CoreResult<TradeFee> {
        let params = vec![("symbol".to_string(), symbol.to_uppercase())];
        let v = self.signed_get("/fapi/v1/commissionRate", &params).await?;
        parse_commission_rate(&v)
            .ok_or_else(|| CoreError::Parse(format!("commissionRate 解析失败: {v}")))
    }

    /// 提取 positionRisk 数组中 amount 非零的首条持仓 (无则 None)。
    pub fn extract_position(
        &self,
        raw: &Value,
        position_side: &str,
    ) -> Option<serde_json::Map<String, Value>> {
        raw.as_array()?.iter().find_map(|p| {
            let amt = p["positionAmt"].as_str().unwrap_or("0");
            let amt: f64 = amt.parse().ok()?;
            if amt.abs() > 1e-12 && p["positionSide"].as_str() == Some(position_side) {
                p.as_object().cloned()
            } else {
                None
            }
        })
    }

    // ---- 写操作 (签名 POST/DELETE) ----

    /// 下单。position_side: Some("LONG"/"SHORT") = 双向持仓模式; None = one-way (BOTH)。
    /// reduce_only=true 时平仓单。price=None = 市价单 (无 timeInForce)。
    /// client_order_id: 调用方指定的订单号 (幂等键 + 停机撤单归属判定); None/空串时用 `ricow-f-{毫秒}` 兜底。
    ///
    /// 通道 (v4): WS 优先 (免逐笔签名, 省握手往返), 单一出口对调用方透明。
    /// **兜底纪律**: 只有「确定未发出」(Network 口径) 才允许 REST 重发 ——
    /// 已发出无响应 = 结果未知, REST 重发会双下单, 必须原样上抛交给 OrderRegistry。
    #[allow(clippy::too_many_arguments)]
    pub async fn place_order(
        &self,
        symbol: &str,
        side: &str,
        order_type: &str,
        quantity: &str,
        price: Option<&str>,
        position_side: Option<&str>,
        reduce_only: bool,
        client_order_id: Option<&str>,
        time_in_force: Option<TimeInForce>,
    ) -> CoreResult<Value> {
        let params = build_order_params(
            symbol,
            side,
            order_type,
            quantity,
            price,
            position_side,
            reduce_only,
            client_order_id,
            time_in_force,
            Utc::now().timestamp_millis(),
        );
        if let Some(ws) = self.ws_trade().await {
            match ws.request("order.place", params.clone()).await {
                Ok(v) => return Ok(v),
                Err(e) if self.trade_channel == TradeChannel::Ws => return Err(e),
                Err(e) if matches!(e, CoreError::Network(_)) => {
                    tracing::warn!(target: "bn.ws", error = %e, "ws-fapi 下单未发出, 退化 REST");
                }
                Err(e) => return Err(e), // 交易所拒绝 / 结果未知: 不重发
            }
        } else if self.trade_channel == TradeChannel::Ws {
            return Err(CoreError::Network("trade_channel=ws 但 ws-fapi 交易通道不可用".into()));
        }
        self.signed_post("/fapi/v1/order", &params).await
    }

    /// 撤单 (按 clientOrderId; 返回被撤订单 JSON)。
    ///
    /// 撤单幂等 (重复撤只会被拒 "Unknown order"), 不存在双撤风险 → WS 任何失败都可安全退化 REST。
    pub async fn cancel_order(&self, symbol: &str, client_order_id: &str) -> CoreResult<Value> {
        let params = vec![
            ("symbol".into(), symbol.to_uppercase()),
            ("origClientOrderId".into(), client_order_id.to_string()),
        ];
        if let Some(ws) = self.ws_trade().await {
            match ws.request("order.cancel", params.clone()).await {
                Ok(v) => return Ok(v),
                Err(e) if self.trade_channel == TradeChannel::Ws => return Err(e),
                Err(e) => {
                    tracing::warn!(target: "bn.ws", error = %e, cid = client_order_id, "ws-fapi 撤单失败, 退化 REST");
                }
            }
        } else if self.trade_channel == TradeChannel::Ws {
            return Err(CoreError::Network("trade_channel=ws 但 ws-fapi 交易通道不可用".into()));
        }
        self.signed_delete("/fapi/v1/order", &params).await
    }

    /// 原子换单 (撤旧单 + 下新单, WS `order.modify` cancelReplace 模式)。
    ///
    /// **仅 WS 通道** (`trade_channel = auto|ws`): demo 无交易 WS API、REST 无原子
    /// cancelReplace 端点 (2026-12-11 demo 实测 -5000; 主网被 WAF 挡无法判定, 维持 WS-only 决策)
    /// —— WS 不可用即拒绝换单, **绝不拆"撤+下"两步** (v4 拍板)。
    /// `cancelReplaceMode = STOP_ON_FAILURE`: 旧单撤不掉则新单不下 (宁可没换不可双挂)。
    #[allow(clippy::too_many_arguments)]
    pub async fn replace_order(
        &self,
        symbol: &str,
        side: &str,
        order_type: &str,
        quantity: &str,
        price: Option<&str>,
        position_side: Option<&str>,
        reduce_only: bool,
        client_order_id: Option<&str>,
        time_in_force: Option<TimeInForce>,
        cancel_client_order_id: &str,
    ) -> CoreResult<Value> {
        if self.trade_channel == TradeChannel::Rest {
            return Err(CoreError::InvalidArgument(
                "trade_channel=rest 不支持原子换单 (REST 无原子 cancelReplace 端点: demo 实测 -5000, 主网被 WAF 挡不可判定)"
                    .into(),
            ));
        }
        let mut params = build_order_params(
            symbol,
            side,
            order_type,
            quantity,
            price,
            position_side,
            reduce_only,
            client_order_id,
            time_in_force,
            Utc::now().timestamp_millis(),
        );
        params.push(("cancelReplaceMode".into(), "STOP_ON_FAILURE".into()));
        params.push(("origClientOrderId".into(), cancel_client_order_id.to_string()));
        match self.ws_trade().await {
            Some(ws) => ws.request("order.modify", params).await,
            // 审核 F6: 通道不可用时请求**确定未发出** (旧单未被撤、新单未下) ——
            // 按本地拒绝口径 (InvalidArgument) 上抛, 引擎据此不记「结果未知」。
            None => Err(CoreError::InvalidArgument(
                "ws-fapi 交易通道不可用, 拒绝换单 (未发出; 不拆撤+下两步)".into(),
            )),
        }
    }

    /// 查询未成交挂单 (`GET /fapi/v1/openOrders`, 按 symbol)。
    /// 响应结构与现货同构, 复用 `spot::parse_open_orders`。
    pub async fn get_open_orders(&self, symbol: &str) -> CoreResult<Vec<OrderInfo>> {
        let params = vec![("symbol".into(), symbol.to_uppercase())];
        let resp = self.signed_get("/fapi/v1/openOrders", &params).await?;
        Ok(crate::spot::parse_open_orders(&resp, symbol))
    }

    /// 签署 TradFi-Perps 协议 (`POST /fapi/v1/stock/contract`, 账户级一次性, 幂等)。
    ///
    /// 2026-12-11 demo 实测: 未签署账户下 TradFi 单 → `-4411 Please sign TradFi-Perps agreement`;
    /// 本端点返回 200 SUCCESS。非 TradFi 用途账户调用无副作用 (失败仅记日志, 见 `prepare`)。
    pub async fn sign_tradfi_perps_agreement(&self) -> CoreResult<()> {
        self.signed_post("/fapi/v1/stock/contract", &[]).await?;
        Ok(())
    }

    /// 设置杠杆 (1-125, 按 symbol; 返回 {"leverage": N})。
    pub async fn set_leverage(&self, symbol: &str, leverage: u32) -> CoreResult<Value> {
        let params = vec![
            ("symbol".into(), symbol.to_uppercase()),
            ("leverage".into(), leverage.to_string()),
        ];
        self.signed_post("/fapi/v1/leverage", &params).await
    }

    /// 查询 symbol 的最大可用杠杆 (`GET /fapi/v1/leverageBracket`, 签名)。
    ///
    /// TradFi 合约上限与普通合约不同 (75/100x), 启动预配置须先校验 —— 超限**报错**,
    /// 绝不静默降到上限 (v4 拍板: 策略的仓位/爆仓距离估算全按配置杠杆算)。
    /// 返回 None = 响应无该 symbol / 无 brackets (环境不支持, 调用方降级为交易所判定)。
    pub async fn get_max_leverage(&self, symbol: &str) -> CoreResult<Option<u32>> {
        let params = vec![("symbol".into(), symbol.to_uppercase())];
        let v = self.signed_get("/fapi/v1/leverageBracket", &params).await?;
        Ok(parse_max_leverage(&v))
    }

    /// 设置保证金模式: is_isolated=true → ISOLATED (逐仓), false → CROSSED (全仓)。
    pub async fn set_margin_type(&self, symbol: &str, is_isolated: bool) -> CoreResult<Value> {
        let params = vec![
            ("symbol".into(), symbol.to_uppercase()),
            (
                "marginType".into(),
                if is_isolated { "ISOLATED".to_string() } else { "CROSSED".to_string() },
            ),
        ];
        self.signed_post("/fapi/v1/marginType", &params).await
    }

    /// 双向持仓模式: dual=true → 同对可同时 LONG+SHORT; false → one-way (BOTH)。
    /// 账户级设置, 需先无持仓/无挂单。
    pub async fn set_position_side_dual(&self, dual: bool) -> CoreResult<Value> {
        let params = vec![(
            "dualSidePosition".into(),
            if dual { "true".to_string() } else { "false".to_string() },
        )];
        self.signed_post("/fapi/v1/positionSide/dual", &params).await
    }

    /// 调整逐仓保证金 (POST /fapi/v1/positionMargin)。
    /// `amount`: 正数增加; `reduce=true` 时 amount 为要从仓位移出的金额 (type=2 减少)。
    /// 减少保证金会拉高强平价; 减到低于维持保证金时交易所拒绝或触发强平。
    pub async fn adjust_position_margin(
        &self,
        symbol: &str,
        amount: &str,
        reduce: bool,
        position_side: Option<&str>,
    ) -> CoreResult<Value> {
        let mut params: Vec<(String, String)> = vec![
            ("symbol".into(), symbol.to_uppercase()),
            ("amount".into(), amount.to_string()),
            ("type".into(), if reduce { "2".into() } else { "1".into() }),
        ];
        if let Some(ps) = position_side {
            params.push(("positionSide".into(), ps.to_uppercase()));
        }
        self.signed_post("/fapi/v1/positionMargin", &params).await
    }

    /// 查询当前持仓模式: true = 双向 (hedge), false = one-way。
    pub async fn position_side_dual(&self) -> CoreResult<bool> {
        let v = self.signed_get("/fapi/v1/positionSide/dual", &[]).await?;
        v["dualSidePosition"]
            .as_bool()
            .ok_or_else(|| CoreError::Parse("missing dualSidePosition".into()))
    }

    // ---- HTTP helpers (签名) ----

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> CoreResult<T> {
        let resp =
            send_with_retry(|| self.http.get(url), RequestKind::Read, RetryPolicy::default())
                .await?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| CoreError::Network(e.to_string()))?;
        if !status.is_success() {
            return Err(status_error(status, &text));
        }
        serde_json::from_str(&text).map_err(|e| CoreError::Parse(format!("{e}: {text}")))
    }

    async fn signed_get(&self, path: &str, extra: &[(String, String)]) -> CoreResult<Value> {
        let mut params = extra.to_vec();
        self.add_timestamp_and_sign(&mut params)?;
        let qs = build_query_string(&params);
        let url = format!("{}{}?{}", self.base_url, path, qs);
        let (api_key, _) = self.ensure_credentials()?;
        let resp = send_with_retry(
            || self.http.get(&url).header("X-MBX-APIKEY", api_key),
            RequestKind::Read,
            RetryPolicy::default(),
        )
        .await?;
        check_bn_response(resp).await
    }

    async fn signed_post(&self, path: &str, params: &[(String, String)]) -> CoreResult<Value> {
        let mut p = params.to_vec();
        self.add_timestamp_and_sign(&mut p)?;
        let qs = build_query_string(&p);
        let url = format!("{}{}?{}", self.base_url, path, qs);
        let (api_key, _) = self.ensure_credentials()?;
        let resp = send_with_retry(
            || self.http.post(&url).header("X-MBX-APIKEY", api_key),
            RequestKind::Write,
            RetryPolicy::default(),
        )
        .await?;
        check_bn_response(resp).await
    }

    async fn signed_put(&self, path: &str, params: &[(String, String)]) -> CoreResult<Value> {
        let mut p = params.to_vec();
        self.add_timestamp_and_sign(&mut p)?;
        let qs = build_query_string(&p);
        let url = format!("{}{}?{}", self.base_url, path, qs);
        let (api_key, _) = self.ensure_credentials()?;
        let resp = send_with_retry(
            || self.http.put(&url).header("X-MBX-APIKEY", api_key),
            RequestKind::Write,
            RetryPolicy::default(),
        )
        .await?;
        check_bn_response(resp).await
    }

    async fn signed_delete(&self, path: &str, params: &[(String, String)]) -> CoreResult<Value> {
        let mut p = params.to_vec();
        self.add_timestamp_and_sign(&mut p)?;
        let qs = build_query_string(&p);
        let url = format!("{}{}?{}", self.base_url, path, qs);
        let (api_key, _) = self.ensure_credentials()?;
        let resp = send_with_retry(
            || self.http.delete(&url).header("X-MBX-APIKEY", api_key),
            RequestKind::Write,
            RetryPolicy::default(),
        )
        .await?;
        check_bn_response(resp).await
    }

    fn add_timestamp_and_sign(&self, params: &mut Vec<(String, String)>) -> CoreResult<()> {
        let timestamp = (Utc::now().timestamp_millis()
            + self.clock_offset_ms.load(std::sync::atomic::Ordering::Relaxed))
            .to_string();
        params.push(("timestamp".into(), timestamp));
        let qs = build_query_string(params);
        let (_, secret_key) = self.ensure_credentials()?;
        let signature = sign_hmac_sha256(&qs, secret_key);
        params.push(("signature".into(), signature));
        Ok(())
    }
}

/// `GET /fapi/v1/income` 响应 → 资金费记录 (纯函数, 便于单测)。
///
/// 账目字段(`tranId` / `income` / `time`)缺失或格式异常的行**整行跳过** —— 不伪造 0 值。
pub fn parse_income(v: &Value) -> Vec<FundingIncome> {
    let arr = match v.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    arr.iter()
        .filter_map(|row| {
            let tran_id = row["tranId"].as_i64()?.to_string();
            let income = Decimal::from_str(row["income"].as_str()?).ok()?;
            Some(FundingIncome {
                symbol: row["symbol"].as_str().unwrap_or("").to_string(),
                income,
                asset: row["asset"].as_str().unwrap_or("").to_string(),
                time_ms: row["time"].as_i64()?,
                tran_id,
            })
        })
        .collect()
}

/// 合约市场解析, `contract_types` 为放行的 `contractType` 白名单。
///
/// 单独开这个入口是因为**美股代币永续**的 contractType 是 `TRADIFI_PERPETUAL`,
/// 只放行 `["PERPETUAL"]` 会把它过滤掉(specs/backtest.md §十一)。
/// 需要枚举"全永续"(交易对视野)时用 `&["PERPETUAL", "TRADIFI_PERPETUAL"]`。
/// 过滤器: LOT_SIZE(minQty/stepSize) / PRICE_FILTER(tickSize) / MIN_NOTIONAL(minNotional)。
pub fn parse_perp_symbol(s: &Value, contract_types: &[&str]) -> Option<Market> {
    if s["status"].as_str()? != "TRADING" {
        return None;
    }
    if !contract_types.contains(&s["contractType"].as_str()?) {
        return None;
    }
    let symbol = s["symbol"].as_str()?;
    let base = s["baseAsset"].as_str()?;
    let quote = s["quoteAsset"].as_str()?;
    let min_size = crate::client::find_filter_value(s, "LOT_SIZE", "minQty")
        .and_then(|v| Decimal::from_str(v).ok())
        .unwrap_or(Decimal::ONE);
    let tick_size = crate::client::find_filter_value(s, "PRICE_FILTER", "tickSize")
        .and_then(|v| Decimal::from_str(v).ok())
        .unwrap_or(Decimal::ONE);
    let step_size = crate::client::find_filter_value(s, "LOT_SIZE", "stepSize")
        .and_then(|v| Decimal::from_str(v).ok());
    // fapi 的 MIN_NOTIONAL 过滤器字段名为 notional (现货是 minNotional); 两者都试, 兼容不同环境。
    let min_notional = crate::client::find_filter_value(s, "MIN_NOTIONAL", "notional")
        .or_else(|| crate::client::find_filter_value(s, "MIN_NOTIONAL", "minNotional"))
        .and_then(|v| Decimal::from_str(v).ok())
        .filter(|d| !d.is_zero());

    Some(Market {
        symbol: symbol.to_string(),
        base_asset: base.to_string(),
        quote_asset: quote.to_string(),
        is_perpetual: true,
        min_size,
        tick_size,
        step_size,
        min_notional,
        margin_mode: None,
        is_delisted: false,
        // TradFi 合约可能在 symbol 元数据带 maxLeverage (字段名待探针确认; 缺失 → None,
        // 上限判定由 leverageBracket / 交易所拒绝兜底)。
        max_leverage: s["maxLeverage"].as_u64().map(|v| v as u32),
    })
}

/// leverageBracket 响应 → 最大 initialLeverage (纯函数, 便于单测)。
///
/// 口径: 顶层对象或单元素数组, `brackets[].initialLeverage` 取最大值
/// (币安 brackets 按名义价值升序, 首档杠杆最高, 取 max 更稳)。
pub fn parse_max_leverage(v: &Value) -> Option<u32> {
    let root = v.as_array().and_then(|a| a.first()).unwrap_or(v);
    root["brackets"]
        .as_array()?
        .iter()
        .filter_map(|b| b["initialLeverage"].as_u64().map(|x| x as u32))
        .max()
}

/// commissionRate 响应 → `TradeFee` (纯函数, 便于单测; 两种字段名口径见 `commission_rate`)。
fn parse_commission_rate(v: &Value) -> Option<TradeFee> {
    let pick = |legacy: &str, rate: &str| v.get(legacy).or_else(|| v.get(rate)).and_then(dec_fee_rate);
    Some(TradeFee {
        maker: pick("makerCommission", "makerCommissionRate")?,
        taker: pick("takerCommission", "takerCommissionRate")?,
    })
}

/// 构造 fapi 下单参数 (纯函数, 便于单测)。
///
/// `client_order_id` 非空 → 原样使用 (幂等键 + 停机撤单归属判定依赖它);
/// None/空串 → 用 `ricow-f-{now_ms}` 兜底 (与旧行为一致, 仍有框架前缀可识别)。
#[allow(clippy::too_many_arguments)]
pub fn build_order_params(
    symbol: &str,
    side: &str,
    order_type: &str,
    quantity: &str,
    price: Option<&str>,
    position_side: Option<&str>,
    reduce_only: bool,
    client_order_id: Option<&str>,
    time_in_force: Option<TimeInForce>,
    now_ms: i64,
) -> Vec<(String, String)> {
    let cid = match client_order_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => format!("ricow-f-{now_ms}"),
    };
    let mut params: Vec<(String, String)> = vec![
        ("symbol".into(), symbol.to_uppercase()),
        ("side".into(), side.to_uppercase()),
        ("type".into(), order_type.to_uppercase()),
        ("quantity".into(), quantity.to_string()),
        ("newClientOrderId".into(), cid),
    ];
    if let Some(p) = price {
        params.push(("price".into(), p.to_string()));
        // v4: TIF 由请求携带 (None = GTC, 与旧硬编码行为一致)
        params.push(("timeInForce".into(), time_in_force.unwrap_or_default().as_str().into()));
    }
    if let Some(ps) = position_side {
        params.push(("positionSide".into(), ps.to_uppercase()));
    }
    if reduce_only {
        params.push(("reduceOnly".into(), "true".into()));
    }
    params
}

/// 解析 fapi 错误体 `{"code": -2019, "msg": "..."}` (check_bn_response 已处理 HTTP 层,
/// 此函数供需要 code 级判断的调用方使用; 保持与现货一致的错误传播即可)。
#[allow(dead_code)]
pub(crate) fn fapi_error_code(v: &Value) -> Option<i64> {
    v.get("code").and_then(|c| c.as_i64())
}

/// 从 account JSON 提取 USDT 计价可用余额 (多个口径: availableBalance 为可开仓余额)。
pub fn parse_available_balance(account: &Value) -> Option<Decimal> {
    account["availableBalance"].as_str().and_then(|s| Decimal::from_str(s).ok())
}

/// 从 positionRisk JSON 数组提取某侧持仓量 (positionAmt, 空仓=0)。
/// 注意: one-way 模式 positionSide=BOTH (实测 demo-fapi 2026-09-04); 双向模式才是 LONG/SHORT。
pub fn position_amount(raw: &Value, position_side: &str) -> Decimal {
    raw.as_array()
        .and_then(|arr| arr.iter().find(|p| p["positionSide"].as_str() == Some(position_side)))
        .and_then(|p| p["positionAmt"].as_str())
        .and_then(|s| Decimal::from_str(s).ok())
        .unwrap_or(Decimal::ZERO)
}

/// 从 positionRisk JSON 数组提取某侧强平价 (liquidationPrice, 无仓/无值时 None)。
pub fn position_liquidation_price(raw: &Value, position_side: &str) -> Option<Decimal> {
    raw.as_array()
        .and_then(|arr| arr.iter().find(|p| p["positionSide"].as_str() == Some(position_side)))?
        .get("liquidationPrice")?
        .as_str()
        .and_then(|s| Decimal::from_str(s).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn client_with_fake_keys() -> FuturesClient {
        // 仅拼装/解析测试, 不发网络请求; base_url 用不存在的域。
        FuturesClient::with_credentials(
            "fake-api-key".into(),
            "fake-secret".into(),
            Some("https://127.0.0.1:1".into()),
        )
        .unwrap()
    }

    #[test]
    fn test_trade_channel_parse() {
        assert_eq!(TradeChannel::parse("auto").unwrap(), TradeChannel::Auto);
        assert_eq!(TradeChannel::parse(" WS ").unwrap(), TradeChannel::Ws);
        assert_eq!(TradeChannel::parse("Rest").unwrap(), TradeChannel::Rest);
        assert!(TradeChannel::parse("websocket").is_err(), "未知值必须硬失败");
        assert_eq!(TradeChannel::default(), TradeChannel::Auto);
    }

    #[tokio::test]
    async fn test_rest_channel_never_touches_ws() {
        // rest 模式: ws_trade 直接 None, 不建连不排队 (place 走 signed_post → 假地址网络错, 证明没走 WS 分支)
        let c = client_with_fake_keys().with_trade_channel(TradeChannel::Rest);
        assert_eq!(c.trade_channel(), TradeChannel::Rest);
        assert!(c.ws_trade().await.is_none());
    }

    #[test]
    fn test_build_order_params_carries_cid_for_ws_too() {
        // WS order.place 与 REST 共用同一份参数表 (单一出口的前提)
        let p = build_order_params("btcusdt", "buy", "LIMIT", "0.01", Some("100.5"), None, false, Some("ricow-f-1"), None, 999);
        let get = |k: &str| p.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("symbol").as_deref(), Some("BTCUSDT"));
        assert_eq!(get("newClientOrderId").as_deref(), Some("ricow-f-1"));
        assert_eq!(get("price").as_deref(), Some("100.5"));
        assert_eq!(get("timeInForce").as_deref(), Some("GTC"));
    }

    #[test]
    fn test_extract_position_finds_nonzero_side() {
        let raw: Value = serde_json::json!([
            { "symbol": "BTCUSDT", "positionSide": "LONG", "positionAmt": "0.000", "entryPrice": "0.0" },
            { "symbol": "BTCUSDT", "positionSide": "SHORT", "positionAmt": "0.001", "entryPrice": "80000.0", "liquidationPrice": "80500.0" }
        ]);
        let c = client_with_fake_keys();
        let p = c.extract_position(&raw, "SHORT").expect("SHORT 仓应存在");
        assert_eq!(p["positionAmt"].as_str(), Some("0.001"));
        // LONG 空仓不应命中
        assert!(c.extract_position(&raw, "LONG").is_none());
    }

    #[test]
    fn test_parse_available_balance_ok() {
        let v: Value = serde_json::json!({ "availableBalance": "123.45" });
        assert_eq!(parse_available_balance(&v).unwrap(), Decimal::from_str("123.45").unwrap());
        let empty: Value = serde_json::json!({});
        assert!(parse_available_balance(&empty).is_none());
    }

    #[test]
    fn test_position_amount_and_liq_price() {
        let raw: Value = serde_json::json!([
            { "positionSide": "LONG", "positionAmt": "0.000", "liquidationPrice": "0" },
            { "positionSide": "SHORT", "positionAmt": "-0.002", "liquidationPrice": "82000.5" }
        ]);
        assert_eq!(position_amount(&raw, "LONG"), Decimal::ZERO);
        assert_eq!(position_amount(&raw, "SHORT"), Decimal::from_str("-0.002").unwrap());
        assert_eq!(
            position_liquidation_price(&raw, "SHORT"),
            Some(Decimal::from_str("82000.5").unwrap())
        );
        assert_eq!(position_liquidation_price(&raw, "LONG"), Some(Decimal::ZERO));
    }

    #[test]
    fn test_place_order_params_shape_via_signed_path_offline() {
        // 无法离线断言签名 URL (timestamp 动态), 此测试仅确保构造不 panic + 参数 helper 存在;
        // 真实参数正确性由 T5 demo 联调覆盖。
        let c = client_with_fake_keys();
        assert!(c.api_key.is_some());
        assert!(c.secret_key.is_some());
        assert_eq!(c.base_url(), "https://127.0.0.1:1");
    }

    #[test]
    fn test_new_reads_env_base_url() {
        std::env::set_var("RICOW_FAPI_BASE_URL", "https://demo-fapi.binance.com");
        let c = FuturesClient::new().unwrap();
        assert_eq!(c.base_url(), "https://demo-fapi.binance.com");
        std::env::remove_var("RICOW_FAPI_BASE_URL");
        let c2 = FuturesClient::new().unwrap();
        assert_eq!(c2.base_url(), "https://fapi.binance.com");
    }

    #[test]
    fn test_parse_income_rows_and_skips_bad() {
        let v = serde_json::json!([
            {"symbol": "ETHUSDT", "incomeType": "FUNDING_FEE", "income": "-0.12345678",
             "asset": "USDT", "time": 1789290000000i64, "tranId": 303904994i64},
            {"symbol": "ETHUSDT", "incomeType": "FUNDING_FEE", "income": "0.05",
             "asset": "USDT", "time": 1789318800000i64, "tranId": 303904995i64},
            {"symbol": "ETHUSDT", "income": "not-a-number", "time": 1, "tranId": 1},
            {"symbol": "ETHUSDT", "income": "0.01", "time": 1},
        ]);
        let got = parse_income(&v);
        assert_eq!(got.len(), 2, "格式异常/缺 tranId 的行整行跳过");
        assert_eq!(got[0].tran_id, "303904994");
        assert_eq!(got[0].income, dec!(-0.12345678), "精确小数不丢精度");
        assert_eq!(got[0].asset, "USDT");
        assert_eq!(got[1].income, dec!(0.05));
        // 空数组与非数组响应 → 空 (不 panic)
        assert!(parse_income(&serde_json::json!([])).is_empty());
        assert!(parse_income(&serde_json::json!({"code": -1021})).is_empty());
    }

    #[test]
    fn test_parse_futures_symbol_filters() {
        // 样例取自 fapi exchangeInfo 结构 (2026-09 实测: MIN_NOTIONAL 字段名为 notional)。
        let s = serde_json::json!({
            "symbol": "ETHUSDT",
            "status": "TRADING",
            "contractType": "PERPETUAL",
            "baseAsset": "ETH",
            "quoteAsset": "USDT",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.01000000"},
                {"filterType": "LOT_SIZE", "minQty": "0.00100000", "stepSize": "0.00100000"},
                {"filterType": "MIN_NOTIONAL", "notional": "50"}
            ]
        });
        let m = parse_perp_symbol(&s, &["PERPETUAL"]).expect("应解析出 Market");
        assert_eq!(m.symbol, "ETHUSDT");
        assert!(m.is_perpetual);
        assert_eq!(m.min_size, Decimal::from_str("0.001").unwrap());
        assert_eq!(m.tick_size, Decimal::from_str("0.01").unwrap());
        assert_eq!(m.step_size, Some(Decimal::from_str("0.001").unwrap()));
        assert_eq!(m.min_notional, Some(Decimal::from(50)));

        // 非 PERPETUAL / 非 TRADING → None
        let delivery = serde_json::json!({
            "symbol": "X", "status": "TRADING", "contractType": "CURRENT_QUARTER",
            "baseAsset": "X", "quoteAsset": "USDT", "filters": []
        });
        assert!(parse_perp_symbol(&delivery, &["PERPETUAL"]).is_none());
        let halted = serde_json::json!({
            "symbol": "X", "status": "SETTLING", "contractType": "PERPETUAL",
            "baseAsset": "X", "quoteAsset": "USDT", "filters": []
        });
        assert!(parse_perp_symbol(&halted, &["PERPETUAL"]).is_none());
    }

    #[test]
    fn test_parse_futures_symbol_min_notional_fallback_field() {
        // 兼容字段名 minNotional 的环境; 缺过滤器 → None (不拦截)。
        let with_min_notional = serde_json::json!({
            "symbol": "BTCUSDT", "status": "TRADING", "contractType": "PERPETUAL",
            "baseAsset": "BTC", "quoteAsset": "USDT",
            "filters": [
                {"filterType": "MIN_NOTIONAL", "minNotional": "100"}
            ]
        });
        assert_eq!(
            parse_perp_symbol(&with_min_notional, &["PERPETUAL"]).unwrap().min_notional,
            Some(Decimal::from(100))
        );

        let none = serde_json::json!({
            "symbol": "BTCUSDT", "status": "TRADING", "contractType": "PERPETUAL",
            "baseAsset": "BTC", "quoteAsset": "USDT", "filters": []
        });
        assert_eq!(parse_perp_symbol(&none, &["PERPETUAL"]).unwrap().min_notional, None);
    }

    #[test]
    fn test_parse_perp_symbol_contract_type_whitelist() {
        use crate::futures_data::PERP_CONTRACT_TYPES;
        // 美股代币永续 (TRADIFI_PERPETUAL): 默认口径过滤掉, 全永续口径放行。
        let tradifi = serde_json::json!({
            "symbol": "TSLAUSDT", "status": "TRADING", "contractType": "TRADIFI_PERPETUAL",
            "baseAsset": "TSLA", "quoteAsset": "USDT", "filters": []
        });
        assert!(parse_perp_symbol(&tradifi, &["PERPETUAL"]).is_none(), "旧口径不含 TRADIFI_PERPETUAL");
        let m = parse_perp_symbol(&tradifi, &PERP_CONTRACT_TYPES).expect("全永续口径应放行");
        assert_eq!(m.symbol, "TSLAUSDT");
        assert_eq!(m.base_asset, "TSLA");
        assert!(m.is_perpetual);

        // 普通加密永续在全永续口径下同样放行。
        let perp = serde_json::json!({
            "symbol": "BTCUSDT", "status": "TRADING", "contractType": "PERPETUAL",
            "baseAsset": "BTC", "quoteAsset": "USDT", "filters": []
        });
        assert!(parse_perp_symbol(&perp, &PERP_CONTRACT_TYPES).is_some());

        // 交割合约两个口径都不放行。
        let delivery = serde_json::json!({
            "symbol": "X", "status": "TRADING", "contractType": "CURRENT_QUARTER",
            "baseAsset": "X", "quoteAsset": "USDT", "filters": []
        });
        assert!(parse_perp_symbol(&delivery, &PERP_CONTRACT_TYPES).is_none());
    }

    #[test]
    fn test_build_order_params_uses_caller_client_order_id() {
        // F1 修复判据: 传入的 client_order_id 必须出现在 newClientOrderId (旧版硬编码丢弃)。
        let params = build_order_params(
            "ethusdt",
            "buy",
            "limit",
            "0.05",
            Some("3000.1"),
            Some("long"),
            true,
            Some("grid-eth-0001"),
            None,
            1_700_000_000_000,
        );
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("newClientOrderId").as_deref(), Some("grid-eth-0001"));
        assert_eq!(get("symbol").as_deref(), Some("ETHUSDT"), "symbol 应大写");
        assert_eq!(get("side").as_deref(), Some("BUY"));
        assert_eq!(get("type").as_deref(), Some("LIMIT"));
        assert_eq!(get("price").as_deref(), Some("3000.1"));
        assert_eq!(get("timeInForce").as_deref(), Some("GTC"));
        assert_eq!(get("positionSide").as_deref(), Some("LONG"));
        assert_eq!(get("reduceOnly").as_deref(), Some("true"));
    }

    #[test]
    fn test_parse_commission_rate_both_field_names() {
        // 加密永续口径 (2026-09 实测): makerCommission/takerCommission
        let legacy = serde_json::json!({"symbol":"BTCUSDT","makerCommission":"0.00020","takerCommission":"0.00050"});
        let f = parse_commission_rate(&legacy).expect("legacy 字段应可解析");
        assert_eq!(f.maker.to_string(), "0.00020");
        // TradFi 口径 (2026-12-11 demo 实测): makerCommissionRate/takerCommissionRate, maker 可为 0
        let tradifi = serde_json::json!({"makerCommissionRate":"0","takerCommissionRate":"0.000400","symbol":"TSLAUSDT","rpiCommissionRate":"0"});
        let f2 = parse_commission_rate(&tradifi).expect("TradFi 字段应可解析");
        assert_eq!(f2.maker.to_string(), "0");
        assert_eq!(f2.taker.to_string(), "0.000400");
        // 两种都没有 → None
        assert!(parse_commission_rate(&serde_json::json!({"symbol":"X"})).is_none());
    }

    #[test]
    fn test_parse_max_leverage() {        // 实测口径: 单 symbol 查询返回对象 (或单元素数组), brackets 按名义价值升序
        let obj = serde_json::json!({
            "symbol": "TSLAUSDT",
            "brackets": [
                {"notional": "0", "initialLeverage": 75, "maxQty": "1000"},
                {"notional": "50000", "initialLeverage": 20, "maxQty": "500"}
            ]
        });
        assert_eq!(parse_max_leverage(&obj), Some(75));
        let arr = serde_json::json!([{"symbol": "X", "brackets": [{"initialLeverage": 100}]}]);
        assert_eq!(parse_max_leverage(&arr), Some(100));
        // 无 brackets / 空数组 → None (环境不支持, 降级交交易所判定)
        assert_eq!(parse_max_leverage(&serde_json::json!({"symbol": "X"})), None);
        assert_eq!(parse_max_leverage(&serde_json::json!([])), None);
    }

    #[test]
    fn test_parse_futures_symbol_max_leverage_optional() {
        // 普通 fapi exchangeInfo 无 maxLeverage 字段 → None (旧行为); TradFi 若带 → 透传
        let base = serde_json::json!({
            "symbol": "TSLAUSDT", "status": "TRADING", "contractType": "TRADIFI_PERPETUAL",
            "baseAsset": "TSLA", "quoteAsset": "USDT",
            "filters": [{"filterType": "PRICE_FILTER", "tickSize": "0.01"},
                        {"filterType": "LOT_SIZE", "minQty": "0.00001"}]
        });
        let m = parse_perp_symbol(&base, &["TRADIFI_PERPETUAL"]).expect("TradFi 应放行");
        assert_eq!(m.max_leverage, None);
        let mut with_lev = base.clone();
        with_lev["maxLeverage"] = serde_json::json!(75);
        let m2 = parse_perp_symbol(&with_lev, &["TRADIFI_PERPETUAL"]).unwrap();
        assert_eq!(m2.max_leverage, Some(75));
        assert_eq!(m2.min_size.to_string(), "0.00001");
    }

    #[test]
    fn test_build_order_params_time_in_force_passthrough() {        // v4: TIF 由请求携带; None = GTC (与旧硬编码逐位一致), GTX 原样透传
        let p = build_order_params(
            "BTCUSDT", "BUY", "LIMIT", "0.01", Some("100"), None, false, Some("c1"),
            Some(TimeInForce::Gtx), 1,
        );
        assert!(p.contains(&("timeInForce".to_string(), "GTX".to_string())), "{p:?}");
        let g = build_order_params(
            "BTCUSDT", "BUY", "LIMIT", "0.01", Some("100"), None, false, Some("c1"), None, 1,
        );
        assert!(g.contains(&("timeInForce".to_string(), "GTC".to_string())), "{g:?}");
    }

    #[tokio::test]
    async fn test_replace_order_rest_channel_refuses() {
        // rest 模式换单必须硬失败 (不拆撤+下两步), 且**不触网** (先于任何连接尝试返回)
        let c = client_with_fake_keys().with_trade_channel(TradeChannel::Rest);
        let e = c
            .replace_order("BTCUSDT", "BUY", "LIMIT", "0.01", Some("100"), None, false, Some("c2"), None, "c1")
            .await
            .unwrap_err();
        assert!(matches!(&e, CoreError::InvalidArgument(m) if m.contains("换单")), "{e}");
    }

    #[test]
    fn test_build_order_params_fallback_id_and_market_shape() {
        // 缺省 (None 或空串) → 生成含框架前缀的 id; 市价单无 price/timeInForce/positionSide/reduceOnly。
        let p = build_order_params("ETHUSDT", "SELL", "MARKET", "1", None, None, false, None, None, 42);
        let get = |k: &str| p.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("newClientOrderId").as_deref(), Some("ricow-f-42"));
        assert!(get("price").is_none());
        assert!(get("timeInForce").is_none());
        assert!(get("positionSide").is_none());
        assert!(get("reduceOnly").is_none());

        let empty =
            build_order_params("ETHUSDT", "SELL", "MARKET", "1", None, None, false, Some(""), None, 7);
        let cid = empty.iter().find(|(n, _)| n == "newClientOrderId").unwrap();
        assert_eq!(cid.1, "ricow-f-7", "空串按缺省处理");
    }
}
