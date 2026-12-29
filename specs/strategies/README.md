# 内置策略说明

面向界面开发者与产品经理的策略说明。参数 schema 的机器可读权威仍是
`ricow_strategies::manifests()`（`crates/ricow_strategies/src/registry.rs` 的 `BUILTIN`）；
本文档解释「参数怎么用、策略怎么跑、界面该展示什么」，与 manifest 由
`crates/ricow_strategies/tests/doc_guard.rs` 机械对齐。

| 文档 | 策略 id | 一句话 |
|:--|:--|:--|
| [pmm_simple_futures.md](pmm_simple_futures.md) | `pmm_simple_futures` | 合约纯做市：中间价两侧挂阶梯限价单，每档独立止盈/止损/限时退出 |
| [stack_long_grid_futures.md](stack_long_grid_futures.md) | `stack_long_grid_futures` | 合约做多栈式网格：首次市价建仓拆 N 条入栈，涨对冲卖、跌加仓，可盈利留仓 |

通用口径：配置实例、Dry Run/实盘入口见仓库 README；回测撮合与费用口径见 `specs/backtest.md`；
策略与界面的接口契约见 `specs/strategy-api.md`。
