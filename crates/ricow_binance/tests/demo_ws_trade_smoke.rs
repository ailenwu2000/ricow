//! v4 demo 实测冒烟 (2026-12-11): 新 demo key 下合约下单/撤单完整链路 + 往返延迟基线。
//!
//! 覆盖 v4 改动的真实网络路径: `place_order/cancel_order` 的 WS 优先单一出口
//! (demo 无 ws-fapi → `ws_api_base_for=None` → 干净退化 REST, 不产生无效 logon 尝试)、
//! TIF 透传、TradFi symbol (commissionRate 新字段名口径)。
//!
//! 凭据走环境变量 (项目口径, 见 specs/testnet.md): `BN_DEMO_KEY` / `BN_DEMO_SECRET`。
//! 只在 demo 环境下单 (无真实资金), 下的是远离盘口的限价单并即时撤掉。
//!
//! 运行: `cargo test -p ricow_binance --test demo_ws_trade_smoke -- --ignored --nocapture`

use std::time::{Duration, Instant};

use ricow_binance::FuturesClient;

const DEMO_FAPI: &str = "https://demo-fapi.binance.com";

fn demo_client() -> Option<FuturesClient> {
    let key = std::env::var("BN_DEMO_KEY").ok()?;
    let secret = std::env::var("BN_DEMO_SECRET").ok()?;
    FuturesClient::with_credentials(key, secret, Some(DEMO_FAPI.to_string())).ok()
}

/// 单笔往返延迟样本 (中位数口径, 抗网络抖动)。
fn median(v: &[Duration]) -> Duration {
    let mut s: Vec<Duration> = v.to_vec();
    s.sort();
    s[s.len() / 2]
}

/// 高延迟网络下本机时间戳偶发触发 -1021 (引擎侧有时钟预检, client 级测试用重试兜底)。
async fn retry_on_clock<T, F, Fut>(mut f: F) -> ricow_core::CoreResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ricow_core::CoreResult<T>>,
{
    let mut last = None;
    for _ in 0..3 {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e @ ricow_core::CoreError::Exchange(_)) => {
                if e.to_string().contains("ahead of the server") || e.to_string().contains("-1021") {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    last = Some(e);
                    continue;
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| ricow_core::CoreError::Network("重试耗尽".into())))
}

#[tokio::test]
#[ignore = "demo 实测: 需 BN_DEMO_KEY/BN_DEMO_SECRET, 手动运行"]
async fn demo_futures_order_roundtrip_baseline() {
    let Some(c) = demo_client() else {
        eprintln!("跳过: 未设置 BN_DEMO_KEY/BN_DEMO_SECRET");
        return;
    };
    // 时钟保守落后 800ms (demo 集群时钟互差实测, 防间歇 -1021; 见 FuturesClient::set_clock_offset_ms)
    c.set_clock_offset_ms(-800);

    // 1) TradFi symbol 费率解析 (2026-12-11 实测字段名 makerCommissionRate)
    let fee = c.commission_rate("TSLAUSDT").await.expect("TradFi commissionRate 应可解析");
    println!("TSLAUSDT 费率: maker={} taker={}", fee.maker, fee.taker);

    // 2) 杠杆上限 (leverageBracket, 引擎 prepare 预检同源)
    let max_lev = retry_on_clock(|| c.get_max_leverage("TSLAUSDT")).await.expect("leverageBracket 应可用");
    println!("TSLAUSDT 最大杠杆: {max_lev:?}");

    // 3) 下单→撤单往返基线 (远价限价单, 不会成交; demo 无 ws-fapi → 验证 auto 干净退化 REST)
    // demo 账户默认双向持仓 (2026-12-11 实测 -4061 position side not match) → 显式 LONG
    let t0 = Instant::now();
    let book = c.get_depth("TSLAUSDT", 5).await.expect("盘口");
    println!("盘口获取: {:?} (best_bid={:?})", t0.elapsed(), book.bids.first());
    // tick=0.01 对齐 (TradFi PRICE_FILTER, 2026-12-11 exchangeInfo 实测)
    let far = book
        .bids
        .first()
        .map(|l| (l.price * rust_decimal::Decimal::new(8, 1)).round_dp(2))
        .unwrap_or(rust_decimal::Decimal::new(1, 1));

    let mut place_lat = Vec::new();
    let mut cancel_lat = Vec::new();
    for i in 0..3u32 {
        let cid = format!("ricow-v4smoke-{i}-{}", chrono::Utc::now().timestamp_millis());
        let t = Instant::now();
        let far_s = far.to_string();
        let ack = retry_on_clock(|| c.place_order("TSLAUSDT", "BUY", "LIMIT", "0.03", Some(&far_s), Some("LONG"), false, Some(&cid), None))
            .await
            .expect("demo 限价下单应成功");
        place_lat.push(t.elapsed());
        println!("下单 #{i}: {:?} status={} orderId={}", t.elapsed(), ack["status"], ack["orderId"]);
        let t = Instant::now();
        let r = c.cancel_order("TSLAUSDT", &cid).await;
        cancel_lat.push(t.elapsed());
        println!("撤单 #{i}: {:?} ok={}", t.elapsed(), r.is_ok());
    }
    println!("--- demo REST 基线 (本机网络): 下单 median={:?} 撤单 median={:?}", median(&place_lat), median(&cancel_lat));

    // 4) 单一出口验证: trade_channel=ws (严格) 在 demo 必须**快速失败** (ws_api_base_for=None,
    //    不是等 logon 超时) —— 且错误口径为 Network (未发出)。
    let cw = c.clone().with_trade_channel(ricow_binance::TradeChannel::Ws);
    let t = Instant::now();
    let e = cw
        .place_order("TSLAUSDT", "BUY", "LIMIT", "0.03", Some(&far.to_string()), Some("LONG"), false, Some("ricow-v4smoke-strict"), None)
        .await
        .expect_err("demo 严格 ws 模式必须失败");
    println!("严格 ws 模式: {:?} 后失败: {e}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(2), "demo 无端点应快速失败而非等 logon 超时");
    assert!(matches!(e, ricow_core::CoreError::Network(_)), "不可用须为未发出口径: {e}");
}
