# ricow

<img src="website/logo.svg" alt="ricow" width="96">

**English** | [中文文档](README_zh.md)

A fully local, multi-platform quantitative strategy engine (backtest / Dry Run / live trading). Pure local CLI — no cloud, no telemetry, no auto-update. Strategies are native Rust, compiled into the binary; a UI can be built on top of the same library API (see [specs/strategy-api.md](specs/strategy-api.md)).

**From idea, to rule, to live.**

> Formerly named **locus**; renamed to **ricow** in 2026-09. The Git history was not carried over (this repository starts fresh at `v0.7.0`).

## Install

Prebuilt self-contained archives are published on the [releases page](https://github.com/ailenwu2000/ricow/releases) — **no Rust toolchain needed**. Four installers are generated from the same configuration: shell, PowerShell, Homebrew and msi.

**Linux / macOS — shell installer**

```bash
curl -LsSf https://github.com/ailenwu2000/ricow/releases/latest/download/ricow-installer.sh | sh
```

Open a **new terminal** after installing so the refreshed `PATH` is picked up; if `ricow` is still not found, check that the install directory (default `~/.cargo/bin`) is on your `PATH`. The same applies to the PowerShell installer.

**Windows — PowerShell installer**

```powershell
irm https://github.com/ailenwu2000/ricow/releases/latest/download/ricow-installer.ps1 | iex
```

**Windows — msi**

Download `ricow-x86_64-pc-windows-msvc.msi` from the release page and double-click it. It installs `ricow.exe` under `%ProgramFiles%\ricow\bin` and appends that directory to `PATH` — open a **new** terminal so the change is picked up. The msi carries the binary only.

**macOS — Homebrew**

```bash
curl -LO https://github.com/ailenwu2000/ricow/releases/latest/download/ricow.rb
brew install ./ricow.rb
```

There is **no tap** yet, so `brew install ricow` does not work: the formula itself is published as a release artifact and installs the prebuilt binary (nothing is compiled).

**Any platform — manual archive**

Download the archive matching your platform, extract it, and run `./ricow` (Windows: `ricow.exe`). Note: the binary sits **inside a nested directory** named after the archive (the standard `cargo-dist` layout) — that is expected. See [INSTALL.md](INSTALL.md) for a from-zero, prebuilt-user-oriented guide (where to put the binary and how to start).

**Updates.** Nothing we ship contains an auto-updater: the app never rewrites itself from the network, so upgrading is your explicit action — download the newer archive/msi or re-run the installer. `winget` and `scoop` packages are **not** provided; use the PowerShell installer, the msi, or the `.zip`.

## Quick start

### 1. Build from source (optional — skip this if you installed a release)

```bash
cargo build --release        # artifact: target/release/ricow
```

Data directory (`$RICOW_ROOT`) resolution order: env var `RICOW_ROOT` → current directory (if it contains `ricow.db` / `strategies/`) → platform default data directory.

### 2. Configuration: exactly one file

All config and credentials live in `$RICOW_ROOT/ricow.toml` (already in `.gitignore`; on Unix it is written `0600` — Windows has no POSIX mode, so there the write narrows the file to the current user via ACL). If the file is missing, the first command that needs it generates a commented template and tells you the path; edit it with your editor. Unknown top-level sections (e.g. leftovers from older versions such as `[ai]` / `[ui]`) are **ignored with a warning** — the file stays usable.

```toml
schema_version = 1

[exchange]               # optional: only needed for demo / live order placement
demo_key=***                  # Binance demo (testnet) credentials
demo_secret=***
binance_key=***               # Binance mainnet credentials (real money)
binance_secret=***

[market]                 # trading-pair view
show_all_pairs = false   # false: only the bStock universe; true: every TRADING pair

[supervisor]             # optional: daemon restart behaviour for crashed instances
restart_policy = "none"  # "none" | "on-failure" (max_retries / backoff_secs)
```

**How to get a demo key**: Binance's simulated-trading (demo) platform <https://demo.binance.com/> has its own account system (separate from mainnet). Create an API key there — enable **trading only**, **never** withdrawals. Note that demo keys are **not** interchangeable with the legacy spot testnet `testnet.binance.vision`. Mainnet keys are created the same way at <https://www.binance.com> (also recommended: disable withdrawals and restrict by IP).

### 3. Four run modes

| Mode | Command | Capital | Prerequisites |
|---|---|---|---|
| Backtest | `ricow backtest --strategy shannon_one_way_grid_futures --pair SOLUSDT --start 2026-03-01 --end 2026-06-01 --cash 10000 --param start_price=84.35` | none | zero config |
| Dry Run (local virtual matching) | `ricow start <name>` | none | zero config |
| demo (Binance testnet, **real orders**) | `ricow start <name> --demo` | simulated | `[exchange].demo_*` |
| Live (mainnet, **real money**) | instance TOML declares `live_enabled = true` + `ricow start <name> --live --accept-risk` | real | `[exchange].binance_*` + first-use risk acknowledgement + Dry Run duration gate |

demo and live both hit the real exchange API — they differ only in domain (`demo-api`/`demo-fapi` vs mainnet) and credentials, and the two credential sets **never fall back to each other**. The two live-only gates (risk acknowledgement / minimum Dry Run duration) do not apply to demo, because they protect real money.

Inspect: `ricow list` / `ricow info <name>` / `ricow exposure` (cross-strategy exposure: net position and open-order count per symbol, read from the local database only) / `ricow align <name>` (live-vs-backtest alignment: the backtest metrics from the strategy's latest run card and its live fills side by side over one window — read-only, and it says "no comparable sample" rather than showing an empty table); stop: `ricow stop <name> [--close-all]` (residual open orders / positions are reported from the exchange's actual state); emergency: `ricow kill [--close-all]` (stops **all** running instances, daemon keeps running).

Common backtest flags: `--days` (default 90) / `--interval` (default 1h) / `--cash` (initial cash, default 100000 USDT). Futures-specific flags (`--leverage` / `--max-leverage` / `--mmr-pct` / `--funding-rate` / `--market` / `--position-mode`) and all accepted values: see `ricow backtest --help`. `--limit-fill-penetration-bps` (default `0`) tightens the optimistic limit-fill model: at `0` a bar that merely touches your limit fills the order (the historical behaviour, unchanged); at `N > 0` price must trade `N` bps through the limit. The backtest report always prints the limit-fill count and share so the assumption stays visible.

### 4. Strategies

Strategies are **native Rust**, compiled into the binary — there is no script layer. The built-in registry (`crates/ricow_strategies`) currently ships three strategies:

- `neutral_grid_futures` — Binance-style fixed-amount neutral futures grid (starts flat, ATR-spaced two-sided orders around the mid price, re-anchor on every fill, exposure cap freezes the trend side).
- `shannon_one_way_grid_futures` — USDT-M futures one-way-position Shannon grid with three modes: neutral (no starter build, net position swings around 0), long (market-buy a starter position below `build_price`, never opens a short — closes out and ends normally when the long is exhausted) and short (mirror image); the virtual ledger keeps exact 1:1 value balance (`invest_amount` = leverage-included notional), each fill becomes the new balance price and both sides re-hang, a direction flag exponentially widens the trend-side spacing; cross-margin liquidation model. Positioning: long-horizon, low-risk, steady positive carry (leverage capped at 5x).
- `shannon_two_way_grid_futures` — USDT-M futures hedge-mode Shannon grid, currently long-only (no short hedge): a market-order event model — 1h EMA3/6 golden/death-cross state drives direction, golden buys to open the long, dead sells to close it (capped at the long), and either side fires only when |price − balance price| exceeds the minimum grid spacing; each fill resets the balance price. Sizes come from the 1:1 virtual-ledger recovery formula with invest_amount as the leverage-included notional budget (0 = full balance × leverage, leverage 1–20). The run starts flat: the first golden cross seeds the ledger at current price + spacing as the balance price and buys immediately; a dead cross with no position is a shadow sell (the virtual ledger still advances, counted separately); spacing = max(atr_mult × ATR, floor × price); cross-margin liquidation with halt-on-liquidation. Positioning: long-horizon low-risk steady carry (leverage capped at 20x).

Each strategy carries a machine-readable **manifest** (display name, bilingual description, grouped parameter schema), which drives `ricow backtest --help`, the exported `params.json`, and any future UI. To run a built-in strategy directly (no instance file needed): `ricow run <strategy-id> --pair <pair> [--param k=v …]`. For daemon-managed instances (`start`/`stop`/`restart`), write an instance TOML at `$RICOW_ROOT/strategies/<name>.toml` (`[strategy]` + `[strategy.params]`; the full config contract is [specs/strategy-api.md](specs/strategy-api.md)). Writing your own strategy means implementing the `Strategy` trait in Rust and registering it — the library API is the single interface contract for strategy authors **and** UI developers (the Web UI was retired in 070; a front end is meant to be built against the same crates).

### 5. Network and data sources

ricow **always needs to reach Binance** (public market data + signed endpoints). From mainland China use a proxy/VPN — the CLI uses `reqwest` and honours the standard proxy env vars:

```
export HTTPS_PROXY=http://127.0.0.1:7890   # your proxy (or HTTP_PROXY / ALL_PROXY)
```

- On `network error`, first check the proxy: `curl https://api.binance.com/api/v3/time` should return JSON.
- `RICOW_BN_BASE_URL` / `RICOW_FAPI_BASE_URL` replace the whole REST domain (spot / futures): **public data and signed orders both move with it**; Binance's public-data-only domain `https://data-api.binance.vision` has **no trading endpoints** — fine for pure backtests, but orders will fail there.
- Binance free public-market endpoints (no account needed): REST = `https://data-api.binance.vision` (klines / snapshots / history), WebSocket = `wss://data-stream.binance.vision` (real-time streams). Note: the WS endpoint is currently derived in code from the REST base URL (see `ws.rs::ws_base`); there is no standalone WS domain config yet.
- demo (`--demo`) needs no domain config: the CLI uses `demo-api.binance.com` / `demo-fapi.binance.com`.

### 6. Security notes

- Credentials are stored in **plaintext** in `ricow.toml` (local-only, never committed; `0600` on Unix, current-user-only ACL on Windows): encryption only moves the problem ("where do you keep the decryption key?" — same file = security theatre, machine fingerprint = breaks on hardware change).
- Never share your keys with anyone and never commit them.
- Go live small, and only after Dry Run and demo.
- The dangerous confirmations are **typed by you, verbatim, in an interactive terminal** — go live `确认实盘 <name>` (required on every live start) / stop everything `确认停止全部` or `确认停止全部并平仓` (`ricow kill`). Phrases fed through pipes or scripts are always rejected, and a bare `y`/`yes`/Enter never counts. Going live still re-runs the host-side gates (risk acknowledgement → Dry Run duration → clock pre-check) unchanged.

## FAQ

**Chinese output is mojibake / boxes in the Windows console.** The console code page is not UTF-8. Run `chcp 65001` in that terminal first. To fix it once for all consoles, turn on Windows 11's *Settings → Time & language → Language & region → Administrative language settings → Beta: Use Unicode UTF-8 for worldwide language support*.

**Windows: "Windows protected your PC" / SmartScreen blocked it.** We do not ship a code-signing certificate (a deliberate decision, explained below). Click *More info → Run anyway*, or unblock the extracted files once and stop the prompts:

```powershell
powershell -Command "Get-ChildItem -Recurse .\ | Unblock-File"
```

**macOS: "cannot be opened because the developer cannot be verified" (or "is damaged").** That is Gatekeeper, not a broken download: the binaries are neither signed nor notarized. Drop the quarantine flag:

```bash
xattr -d com.apple.quarantine ./ricow
```

or use *System Settings → Privacy & Security → Open Anyway*. **Why we don't sign:** an Apple Developer certificate is a paid subscription and a Windows certificate requires an organization, while the whole point of this project is "build it locally and trust the source you read" — `cargo build --release` gives you a binary nothing has to vouch for.

**Can I run it offline?** The program itself has no cloud dependency (no telemetry, no auto-update, no hosted service). The trading core cannot run offline: backtests download real K-lines and demo/live place real orders, so Binance must be reachable (from mainland China, set `HTTPS_PROXY`).

**Where do my config, database and instance files live?** In `$RICOW_ROOT` — resolution order: the `RICOW_ROOT` env var → the current directory if it already contains `ricow.db`/`strategies/` → the platform default data directory. `ricow.toml` (`0600` on Unix / current-user ACL on Windows), `ricow.db`, instance TOMLs under `strategies/`, `logs/` and `run/` all live there. Strategies themselves are compiled into the binary.

**How big is the download, and how long does a build take?** Measured on the maintainer's machine, 2026-09-17, reported as measured rather than predicted: the `dist`-profile `ricow.exe` is 21,042,176 bytes (20.1 MiB) and the Windows `.zip` of `ricow.exe` + `README.md` + `LICENSE` is 8,614,204 bytes (≈8.2 MiB); a from-scratch build of that profile (cold cache) took 284.5 s (4m44s). Plain `cargo build --release` produces a 19,930,624-byte (≈19.0 MiB) binary. One machine, one measurement — treat these as an order of magnitude. (Numbers predate the 070 slimming; the binary is somewhat smaller now.)

## Repository layout

- `specs/` — the single documentation tree: constitution / product / architecture / strategy-api (the 070 Rust library contract) / backtest / roadmap / research / changes (SDD artefacts); `lua-api.md` remains only as a historical archive
- `crates/` — 6-crate workspace: ricow_core / ricow_binance / ricow_strategy (contract layer) / ricow_strategies (built-in Rust strategies + manifest registry) / ricow_engine / ricow (CLI binary)
- `crates/ricow_strategies/src/` — built-in strategies: each = implementation + `StrategyManifest` (bilingual metadata + grouped param schema), registered in `registry.rs`
- `website/` — the landing page served at <https://ricow.xyz> (plain static HTML/CSS, deployed to GitHub Pages by `.github/workflows/pages.yml`)
- `crates/ricow/src/supervisor/` — strategy process manager (resident daemon + local control channel + instance ledger; see [specs/architecture.md §三](specs/architecture.md))

## Platform support

| Platform | Status |
|---|---|
| Linux x86_64 | Verified on a real machine (build, backtests, demo/testnet flows) |
| Linux arm64 | Built and published by CI; not exercised on real hardware |
| Windows x86_64 | Builds and the full unit-test suite pass in CI (`test (windows-latest)`, 2026-09-15); live/Dry Run flows have **not** been exercised on real hardware yet |
| macOS | Not verified — no hardware available and no CI coverage yet; the code takes the `cfg(unix)` path shared with Linux |

The four installers are generated from a single configuration, but only the shell installer has been exercised on a real machine (Linux); the PowerShell installer, the msi and the Homebrew formula have **not** been installed on real Windows/macOS hardware yet. What *is* verified locally: `dist plan` lists shell + PowerShell + Homebrew + msi, every archive carries `LICENSE`/`README.md`, and no artifact contains an updater.

## Disclaimer

This software is for learning and research only and is not investment advice. Cryptocurrency trading carries extreme risk. You are solely responsible for any use of it with real funds.

---

[中文文档](README_zh.md) · [项目宪法 / constitution](specs/constitution.md) · [贡献指南 / Contributing](CONTRIBUTING.md)
