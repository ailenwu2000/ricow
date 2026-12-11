//! 核心数据类型: 行情 / 订单 / 持仓 / 余额 / 事件等, 跨交易所共享。

use std::fmt;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// ---- Market ----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Market {
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub is_perpetual: bool,
    pub min_size: Decimal,
    pub tick_size: Decimal,
    /// 数量步进 (LOT_SIZE.stepSize): 下单数量须为 step_size 整数倍; None = 无步进约束 (兼容旧缓存数据)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_size: Option<Decimal>,
    /// 最小名义价值 (MIN_NOTIONAL.minNotional, 计价资产口径): 对齐后不足即拒单;
    /// None = 交易所无该过滤器或旧缓存数据 (不拦截, 交交易所判定)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_notional: Option<Decimal>,
    pub max_leverage: Option<u32>,
    /// 保证金模式: None = 默认(normal), Some("strictIsolated"), Some("noCross")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_mode: Option<String>,
    /// 是否已下架
    #[serde(default)]
    pub is_delisted: bool,
}

// ---- TradeFee ----

/// 交易对 maker/taker 手续费率 (小数口径, 0.001 = 0.1%)。实盘启动时向交易所查询,
/// 取大者覆盖策略回测配置里的 `fee_side` 单边假设 (保守口径)。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct TradeFee {
    pub maker: Decimal,
    pub taker: Decimal,
}

// ---- Kline ----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Kline {
    pub open_time: DateTime<Utc>,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
    pub close_time: DateTime<Utc>,
}

// ---- OrderBook ----

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct OrderBook {
    pub bids: Vec<PriceLevel>,
    pub asks: Vec<PriceLevel>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PriceLevel {
    pub price: Decimal,
    pub size: Decimal,
}

impl OrderBook {
    /// 创建已排序的 OrderBook, 确保 bids 降序 / asks 升序。
    pub fn new_sorted(mut bids: Vec<PriceLevel>, mut asks: Vec<PriceLevel>) -> Self {
        bids.sort_by_key(|p| std::cmp::Reverse(p.price));
        asks.sort_by_key(|p| p.price);
        Self { bids, asks, timestamp: Utc::now() }
    }

    pub fn best_bid(&self) -> Option<&PriceLevel> {
        self.bids.first()
    }

    pub fn best_ask(&self) -> Option<&PriceLevel> {
        self.asks.first()
    }

    pub fn mid_price(&self) -> Option<Decimal> {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => Some((bid.price + ask.price) / Decimal::from(2)),
            _ => None,
        }
    }

    pub fn spread(&self) -> Option<Decimal> {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => Some(ask.price - bid.price),
            _ => None,
        }
    }
}

// ---- Order enums ----

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderSide {
    Buy,
    Sell,
}

impl fmt::Display for OrderSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrderSide::Buy => write!(f, "buy"),
            OrderSide::Sell => write!(f, "sell"),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderType {
    Limit,
    Market,
}

impl fmt::Display for OrderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrderType::Limit => write!(f, "limit"),
            OrderType::Market => write!(f, "market"),
        }
    }
}

/// 限价单有效期 (v4 订单原语)。GTX = Post-Only (只挂不吃, 会立即成交则被交易所拒绝)。
///
/// 现货不支持 GTX (币安现货的 post-only 是 `LIMIT_MAKER` 订单类型, 非 TIF);
/// FOK/IOC 现货支持。None = 交易所默认 GTC (旧数据/旧调用零破坏)。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum TimeInForce {
    #[default]
    Gtc,
    Ioc,
    Fok,
    Gtx,
}

impl TimeInForce {
    /// 交易所线格式 (REST/WS 同词表)。
    pub fn as_str(self) -> &'static str {
        match self {
            TimeInForce::Gtc => "GTC",
            TimeInForce::Ioc => "IOC",
            TimeInForce::Fok => "FOK",
            TimeInForce::Gtx => "GTX",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderStatus {
    Open,
    Filled,
    PartiallyFilled,
    Cancelled,
    Rejected,
    Expired,
}

impl fmt::Display for OrderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrderStatus::Open => write!(f, "open"),
            OrderStatus::Filled => write!(f, "filled"),
            OrderStatus::PartiallyFilled => write!(f, "partially_filled"),
            OrderStatus::Cancelled => write!(f, "cancelled"),
            OrderStatus::Rejected => write!(f, "rejected"),
            OrderStatus::Expired => write!(f, "expired"),
        }
    }
}

// ---- Order request / ack / fill / update ----

/// 订单指令类型 (2026-09-17, 023 香农 ETF 指数增加策略)。
///
/// 策略层没有订单号通道 (`on_tick` 只回订单数组, 不回 ack; 拒单/撤单经 `on_order_update`
/// 回传, 但策略侧无 client_order_id 映射), 因此"成交后撤掉自己的其余挂单"只能按**本实例归属**
/// 整体撤: 回测/模拟盘清 `pending_orders`(策略是 context 内唯一下单方), 实盘按 `clientOrderId` 归属前缀撤。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OrderAction {
    /// 普通下单 (默认)。
    #[default]
    Place,
    /// 撤销本策略当前全部挂单。**不占下单限频、不计 `rejected_count`**;
    /// 必须在风控/对齐层之前短路 (该指令 size = 0, 走普通路径会被判"数量为 0"拒掉)。
    CancelPending,
    /// 原子换单 (撤旧单 + 下新单, 交易所侧一次往返; v4 订单原语)。
    /// 旧单号在 [`OrderRequest::replace`]; 缺失 → 本地拒单。
    /// 仅合约 WS `order.modify` 支持 (REST 原子端点不存在: demo 实测 -5000; **不拆撤+下两步**)。
    Replace,
}

/// 订单指令附加参数 (v4: Replace 携带被替换旧单号, 与 [`OrderAction`] 分离以保持其 `Copy`)。
///
/// 之所以不复用 `OrderAction::Replace { .. }`: 该枚举全仓按 `Copy` 使用 (比较/赋值遍布
/// 引擎与策略), 带 String 字段会破坏; 拆成独立可选结构影响面最小。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReplaceParams {
    /// 要撤销的旧挂单 client_order_id (必须是本实例归属前缀单 —— 引擎只撤自己下的单)。
    pub cancel_client_order_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRequest {
    pub client_order_id: String,
    pub pair: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub price: Option<Decimal>,
    pub size: Decimal,
    pub reduce_only: bool,
    /// 持仓方向 (合约 hedge 模式): None = one-way/BOTH 语义 (兼容旧脚本);
    /// Some("long")/Some("short") 显式指定持仓方向 (K7, specs/backtest.md §五.3)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_side: Option<String>,
    /// 订单指令 (默认 Place = 普通下单)。见 [`OrderAction`]。
    #[serde(default)]
    pub action: OrderAction,
    /// 限价单有效期 (None = 交易所默认 GTC; 市价单忽略)。v4 订单原语。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<TimeInForce>,
    /// `action = Replace` 时的换单参数 (撤哪张旧单)。其余 action 下应为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<ReplaceParams>,
}

impl OrderRequest {
    pub fn new_limit(
        pair: impl Into<String>,
        side: OrderSide,
        price: Decimal,
        size: Decimal,
    ) -> Self {
        Self {
            client_order_id: Uuid::new_v4().to_string(),
            pair: pair.into(),
            side,
            order_type: OrderType::Limit,
            price: Some(price),
            size,
            reduce_only: false,
            position_side: None,
            action: OrderAction::Place,
            time_in_force: None,
            replace: None,
        }
    }

    pub fn new_market(pair: impl Into<String>, side: OrderSide, size: Decimal) -> Self {
        Self {
            client_order_id: Uuid::new_v4().to_string(),
            pair: pair.into(),
            side,
            order_type: OrderType::Market,
            price: None,
            size,
            reduce_only: false,
            position_side: None,
            action: OrderAction::Place,
            time_in_force: None,
            replace: None,
        }
    }

    pub fn with_reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    pub fn with_time_in_force(mut self, tif: TimeInForce) -> Self {
        self.time_in_force = Some(tif);
        self
    }

    /// 原子换单: 下本单的同时撤销 `cancel_client_order_id` 旧单 (仅合约 WS 通道支持)。
    pub fn new_replace(
        pair: impl Into<String>,
        side: OrderSide,
        price: Decimal,
        size: Decimal,
        cancel_client_order_id: impl Into<String>,
    ) -> Self {
        Self {
            action: OrderAction::Replace,
            replace: Some(ReplaceParams { cancel_client_order_id: cancel_client_order_id.into() }),
            ..Self::new_limit(pair, side, price, size)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderAck {
    pub exchange_order_id: String,
    pub client_order_id: String,
    pub pair: String,
    pub side: OrderSide,
    pub price: Decimal,
    pub size: Decimal,
    pub filled_size: Decimal,
    pub status: OrderStatus,
}

impl OrderAck {
    /// 转成 [`OrderUpdate`] (审计 #3): 引擎在拒单/撤单等终态时回传给策略 `on_order_update`。
    pub fn to_update(&self, timestamp: DateTime<Utc>) -> OrderUpdate {
        OrderUpdate {
            exchange_order_id: self.exchange_order_id.clone(),
            client_order_id: self.client_order_id.clone(),
            pair: self.pair.clone(),
            status: self.status,
            filled_size: self.filled_size,
            remaining_size: self.size - self.filled_size,
            avg_price: None,
            timestamp,
        }
    }
}

/// 实时最优买卖价 (`@bookTicker` 推送, v4 行情提速): 一帧即盘口顶, 无 100ms 批处理延迟。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookTicker {
    pub pair: String,
    pub bid_price: Decimal,
    pub bid_qty: Decimal,
    pub ask_price: Decimal,
    pub ask_qty: Decimal,
    /// 交易所事件时间 (ms, `E` 字段); 缺失 = 0。
    pub event_ms: i64,
}

/// 未成交挂单 (停机清理用: 撤单兜底与残留明细)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderInfo {
    pub exchange_order_id: String,
    pub client_order_id: String,
    pub pair: String,
    pub side: OrderSide,
    pub price: Decimal,
    pub size: Decimal,
    pub filled_size: Decimal,
    pub status: OrderStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderFill {
    pub trade_id: Option<String>,
    pub exchange_order_id: String,
    pub client_order_id: String,
    pub pair: String,
    pub side: OrderSide,
    pub fill_price: Decimal,
    pub fill_size: Decimal,
    pub fee: Decimal,
    pub timestamp: DateTime<Utc>,
    /// 合约 hedge 方向仓 (032): "long"/"short"; 现货与 one-way 为 None。
    /// 用途: 双向策略的 on_fill 按方向路由回对应子网格
    /// (多头开仓 buy+long 与空头平仓 buy+short 的 side 同为 buy, 仅此字段可区分)。
    #[serde(default)]
    pub position_side: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderUpdate {
    pub exchange_order_id: String,
    pub client_order_id: String,
    pub pair: String,
    pub status: OrderStatus,
    pub filled_size: Decimal,
    pub remaining_size: Decimal,
    pub avg_price: Option<Decimal>,
    pub timestamp: DateTime<Utc>,
}

// ---- Balance / Position ----

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Balance {
    pub asset: String,
    pub free: Decimal,
    pub locked: Decimal,
}

impl Balance {
    pub fn total(&self) -> Decimal {
        self.free + self.locked
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub pair: String,
    pub side: OrderSide,
    pub size: Decimal,
    pub entry_price: Decimal,
    pub mark_price: Decimal,
    pub liquidation_price: Option<Decimal>,
    pub unrealized_pnl: Decimal,
    pub leverage: Option<Decimal>,
}

/// 解析跨所 pair 字符串。
///
/// 格式: `"exchange:pair"` → `("exchange", "pair")`, 无前缀回退 `"ETH"` → `("", "ETH")`。
/// 用于 Context 中统一路由交易所前缀。
pub fn parse_pair(pair: &str) -> (&str, &str) {
    pair.split_once(':').unwrap_or(("", pair))
}

// ---- Events ----

/// 资金费流水一条 (014): 以交易所账单口径为准(负 = 支付, 正 = 收取)。
///
/// 放在 `ricow_core` 而非交易所 crate: 它是**账户级事实**, 回测/实盘/报告都要用, 与 `OrderFill` 同级;
/// 具体交易所如何拉取(端点/签名)是 `ricow_binance` 的实现细节。
#[derive(Debug, Clone, PartialEq)]
pub struct FundingIncome {
    /// 交易对 (合约资金费按 symbol 计; 空串 = 账户级条目)。
    pub symbol: String,
    /// 净额: 负 = 支付, 正 = 收取。
    pub income: Decimal,
    /// 计价资产 (通常 USDT)。
    pub asset: String,
    /// 结算时间 (毫秒)。
    pub time_ms: i64,
    /// 交易所流水号 (落库幂等键)。
    pub tran_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UserEvent {
    Order(OrderUpdate),
    Fill(OrderFill),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderBookUpdate {
    pub pair: String,
    pub bids: Vec<PriceLevel>,
    pub asks: Vec<PriceLevel>,
    pub timestamp: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// URL 主机解析 (审计 H-6/H-7 共用)
// ---------------------------------------------------------------------------

/// 从 `scheme://host[:port]/path` 形式的 URL 提取**小写主机名** (去 userinfo/端口, IPv6 去括号)。
///
/// 放在 `ricow_core`: 币安 REST 域名白名单 (H-6) 与 AI 端点主机白名单 (H-7) 各自做主机
/// 判定时共用这一份解析, 避免"各抄一份解析逻辑、某一份有洞"的安全缺口。
/// 解析不出主机名(非绝对 URL / 空主机) → `None`, 调用方一律按**拒绝**处理。
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    // authority 到路径/查询/片段为止; 去掉 userinfo(`user@host`)。
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    // IPv6 用 `[...]` 括起来; 其余按第一个 `:` 切端口。
    let host = if let Some(tail) = authority.strip_prefix('[') {
        tail.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod url_host_tests {
    use super::*;

    #[test]
    fn test_url_host_extracts_lowercase_host() {
        assert_eq!(url_host("https://api.binance.com").as_deref(), Some("api.binance.com"));
        assert_eq!(
            url_host("https://API.Binance.COM/api/v3/time").as_deref(),
            Some("api.binance.com")
        );
        assert_eq!(url_host("http://127.0.0.1:8787/x?y=1").as_deref(), Some("127.0.0.1"));
        assert_eq!(url_host("http://user:pw@evil.example:8080/p").as_deref(), Some("evil.example"));
        assert_eq!(url_host("http://[::1]:11434/v1").as_deref(), Some("::1"));
    }

    #[test]
    fn test_url_host_rejects_unparseable() {
        assert_eq!(url_host("api.binance.com"), None, "无 scheme 不是绝对 URL");
        assert_eq!(url_host("https://"), None);
        assert_eq!(url_host(""), None);
    }

    // ---- v4 订单原语 ----

    #[test]
    fn test_time_in_force_wire_strings() {
        assert_eq!(TimeInForce::Gtc.as_str(), "GTC");
        assert_eq!(TimeInForce::Ioc.as_str(), "IOC");
        assert_eq!(TimeInForce::Fok.as_str(), "FOK");
        assert_eq!(TimeInForce::Gtx.as_str(), "GTX");
        assert_eq!(TimeInForce::default(), TimeInForce::Gtc);
    }

    #[test]
    fn test_order_request_tif_serde_backcompat() {
        // 旧 JSON (无 time_in_force/replace 字段) 必须照常反序列化 = None
        let old = r#"{"client_order_id":"a","pair":"BTCUSDT","side":"Buy","order_type":"Limit","price":"100","size":"1","reduce_only":false,"action":"Place"}"#;
        let req: OrderRequest = serde_json::from_str(old).expect("旧格式必须兼容");
        assert_eq!(req.time_in_force, None);
        assert_eq!(req.replace, None);
        // None 不序列化 (事件流/存档不膨胀)
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("time_in_force") && !json.contains("replace"), "{json}");
        // Some 往返
        let req2 = req.clone().with_time_in_force(TimeInForce::Gtx);
        let json2 = serde_json::to_string(&req2).unwrap();
        assert!(json2.contains("\"time_in_force\":\"Gtx\""), "{json2}");
        let back: OrderRequest = serde_json::from_str(&json2).unwrap();
        assert_eq!(back.time_in_force, Some(TimeInForce::Gtx));
    }

    #[test]
    fn test_new_replace_carries_target() {
        let r = OrderRequest::new_replace(
            "BTCUSDT",
            OrderSide::Buy,
            rust_decimal::Decimal::ONE,
            rust_decimal::Decimal::ONE,
            "old-cid",
        );
        assert_eq!(r.action, OrderAction::Replace);
        assert_eq!(r.replace.as_ref().unwrap().cancel_client_order_id, "old-cid");
        assert_eq!(r.order_type, OrderType::Limit);
    }
}
