# INSTALL — 预编译包用户从这里开始

> 你下载的是 **release 页面的预编译包**(不需要 Rust 工具链)。想在源码上构建, 请回
> [README_zh.md](README_zh.md) §「快速开始」。

## 1. 解包

```bash
tar -xJf ricow-x86_64-unknown-linux-gnu.tar.xz    # Linux
# Windows: 右键解压 ricow-x86_64-pc-windows-msvc.zip
```

解出来是一个**以压缩包名命名的嵌套目录**(cargo-dist 的标准布局, 不是打错了包):

```
ricow-x86_64-unknown-linux-gnu/
├── ricow            # 主程序 (Windows: ricow.exe)
├── LICENSE
├── README.md        # 完整文档
└── INSTALL.md       # 本文件
```

## 2. 把 ricow 放进 PATH (任选其一)

- 把 `ricow`(Windows: `ricow.exe`)复制或移动到已在 `PATH` 里的目录
  (Linux/macOS 常用 `~/.local/bin` 或 `/usr/local/bin`; Windows 常用 `%LocalAppData%\Programs`);
- 或把解包目录本身加进 `PATH`。

改完 `PATH` 后请**新开一个终端**再执行 `ricow --version` 验证 —— 当前终端不会自动刷新 `PATH`。

## 3. 第一次运行

**零配置的第一步是回测**(不花钱、不需要交易所账号; 内置策略由 Rust 编写、编译进二进制,
直接按 id 使用):

```bash
ricow backtest --strategy <策略id> --pair SOLUSDT --days 30
```

内置策略 id 清单见报错提示或 `ricow backtest --help`(2026-12-14 起旧内置策略已全部下线,
注册表暂为空, 需自行注册策略后方可回测); 交易对视野见 `ricow pairs`。
交易所凭据(demo/实盘)写进数据目录的 `ricow.toml` `[exchange]` 段, 首次运行会自动生成模板。

## 4. 下一步

- 完整文档: 包内 `README.md` 或仓库 [README_zh.md](README_zh.md);
- 交易对视野(默认只列股票类): `ricow pairs`, 放开全部见 `[market] show_all_pairs`;
- 网络代理排障: README §6(国内网络通常需设 `HTTPS_PROXY`);
- 升级: 下载新压缩包覆盖, 或重跑安装脚本(程序**不含**自动更新组件)。
