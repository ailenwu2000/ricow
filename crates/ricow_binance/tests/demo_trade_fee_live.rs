//! Demo 交易所真实费率查询冒烟 (#[ignore], 需 env key)。
//!
//! 纪律 (specs/constitution.md §三): 交易流程 testnet 真实调用, 禁 mock。
//! 覆盖 069「交易所相关项」实盘链路的取数端:
//!   现货 `GET /sapi/v1/asset/tradeFee` / 合约 `GET /fapi/v1/commissionRate`。
//! 断言只验"查询成功且费率在合法区间 [0, 0.01]", 不锁具体数值(demo 费率可变)。
//!
//! 运行:
//! ```bash
//! export RICOW_BN_API_KEY=<demo api key>
//! export RICOW_BN_SECRET_KEY=<demo secret>
//! export RICOW_BN_BASE_URL=https://demo-api.binance.com
//! export RICOW_FAPI_BASE_URL=https://demo-fapi.binance.com
//! cargo test -p ricow_binance --test demo_trade_fee_live -- --ignored --nocapture
//! ```

use ricow_binance::{BinanceClient, BnFuturesExchange, BnSpotExchange, FuturesClient};
use ricow_core::Exchange;
use rust_decimal::prelude::ToPrimitive;

fn fee_in_range(v: f64, ctx: &str) {
    assert!((0.0..=0.01).contains(&v), "{ctx} 费率异常: {v} (预期 [0, 1%)");
}

#[tokio::test]
#[ignore]
async fn demo_spot_get_trade_fee_real_call() {
    let api_key = std::env::var("RICOW_BN_API_KEY")
        .expect("RICOW_BN_API_KEY 未设置 (demo 测试网 key, 见 specs/testnet.md)");
    let secret = std::env::var("RICOW_BN_SECRET_KEY")
        .expect("RICOW_BN_SECRET_KEY 未设置 (demo 测试网 key, 见 specs/testnet.md)");
    let client =
        BinanceClient::new().expect("BinanceClient 构造失败").with_credentials(api_key, secret);
    let ex = BnSpotExchange::new(client);
    let fee = ex.get_trade_fee("BTCUSDT").await.expect("现货 tradeFee 真实查询失败");
    let maker = fee.maker.to_f64().unwrap_or(-1.0);
    let taker = fee.taker.to_f64().unwrap_or(-1.0);
    println!("spot BTCUSDT maker={maker} taker={taker}");
    fee_in_range(maker, "spot maker");
    fee_in_range(taker, "spot taker");
}

#[tokio::test]
#[ignore]
async fn demo_futures_get_trade_fee_real_call() {
    let api_key = std::env::var("RICOW_BN_API_KEY")
        .expect("RICOW_BN_API_KEY 未设置 (demo 测试网 key, 见 specs/testnet.md)");
    let secret = std::env::var("RICOW_BN_SECRET_KEY")
        .expect("RICOW_BN_SECRET_KEY 未设置 (demo 测试网 key, 见 specs/testnet.md)");
    let client =
        FuturesClient::with_credentials(api_key, secret, None).expect("FuturesClient 构造失败");
    let ex = BnFuturesExchange::new(client);
    let fee = ex.get_trade_fee("BTCUSDT").await.expect("合约 commissionRate 真实查询失败");
    let maker = fee.maker.to_f64().unwrap_or(-1.0);
    let taker = fee.taker.to_f64().unwrap_or(-1.0);
    println!("futures BTCUSDT maker={maker} taker={taker}");
    fee_in_range(maker, "futures maker");
    fee_in_range(taker, "futures taker");
}
