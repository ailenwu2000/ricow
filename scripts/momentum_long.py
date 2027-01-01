#!/usr/bin/env python3
"""通用【只做多·突破动量】策略 (Donchian breakout, long-only)。

原理
  价格收盘突破过去 N 根最高 → 顺趋势做多（第 i 根收盘决策，第 i+1 根 open 成交）。
  收盘跌破过去 M 根最低 → 离场；4×ATR 兜底止损防插针（根内触发，跳空取更不利 open）。
  只做多、不做空（暴涨暴跌币做空易被挤爆）；不设固定止盈，让盈利单跑。

通用性（实测，只做多，合约 taker 5bps，名义 100U/笔）
  BANANAUSDT 合约 1m×30天 与 MAGMAUSDT 合约 1m×6天：
  N∈40-120 / M∈120-240 共 12 组在两币上全部为正期望，属稳健平台；共同最优 N=60 / M=180。
  ⚠ N/M 单位是"根"：换 timeframe 要按比例缩放（1m 上 N=60≈1h, M=180≈3h）。
  ⚠ 上述样本均为上涨/趋势行情；震荡/熊市未验证，勿宣称跨行情通用。

成交与资金口径
  第 i 根收盘决策→第 i+1 根 open 成交；每笔固定 notional 名义额，不复利；费率/滑点按名义扣。

用法
  python3 scripts/momentum_long.py --csv <csv> [--N 60 --M 180 --stop-atr 4 --take-bps 5 --slip-bps 0 --notional 100]
  CSV 列: open_time,open,high,low,close,volume（用 scripts/fetch_banana_klines.py 抓取）
"""
import argparse


def load_bars(path):
    bars = []
    with open(path) as f:
        next(f)  # 表头
        for line in f:
            line = line.strip()
            if not line:
                continue
            t, o, h, l, c, v = line.split(",")
            bars.append((int(t), float(o), float(h), float(l), float(c), float(v)))
    return bars


def atr(bars, span=20):
    """Wilder 式 ATR（ema(TR, span), adjust=False）。"""
    a = 2.0 / (span + 1)
    out = []
    for i, (_t, _o, h, l, _c, _v) in enumerate(bars):
        if i == 0:
            out.append(h - l)
        else:
            pc = bars[i - 1][4]
            tr = max(h - l, abs(h - pc), abs(l - pc))
            out.append(a * tr + (1 - a) * out[-1])
    return out


def simulate_long(bars, at, N=60, M=180, stop_atr=4.0,
                  slip=0.0, taker=0.0005, notional=100.0):
    """只做多突破动量。返回一笔笔 trade(dict) 列表。"""
    n = len(bars)
    trades = []
    i = N
    while i < n - 1:
        # 入场：收盘突破过去 N 根最高（不含当根）
        if bars[i][4] <= max(bars[k][2] for k in range(i - N, i)):
            i += 1
            continue
        ei = i + 1
        entry = bars[ei][1] * (1 + slip)
        qty = notional / entry
        stop = entry - stop_atr * at[ei]
        j, exit_px = ei, None
        while j < n:
            o, l, c = bars[j][1], bars[j][3], bars[j][4]
            if l <= stop:                                   # 兜底止损（先于其它出场）
                exit_px = min(o, stop)
                break
            if j >= M and c < min(bars[k][3] for k in range(j - M, j)):  # 跌破 M 根最低 → 离场
                exit_px = bars[j + 1][1] if j + 1 < n else c
                break
            j += 1
        if exit_px is None:
            break
        px_out = exit_px * (1 - slip)
        fee = qty * (entry + px_out) * taker
        trades.append(dict(
            t_in=bars[ei][0], t_out=bars[j][0],
            pnl=(px_out - entry) * qty - fee,
            ret=(px_out / entry - 1) - 2 * taker,
            hold_s=(bars[j][0] - bars[ei][0]) / 1000.0,
            fee=fee,
        ))
        i = j + 1
    return trades


def stats(trades, notional=100.0):
    if not trades:
        return dict(n=0, net=0.0, win=0.0, avg_pct=0.0, hold=0.0, dd=0.0, fee=0.0)
    curve = peak = dd = 0.0
    for t in trades:
        curve += t["pnl"]
        peak = max(peak, curve)
        dd = min(dd, curve - peak)
    rets = [t["ret"] for t in trades]
    return dict(n=len(trades), net=curve,
                win=100 * sum(1 for r in rets if r > 0) / len(rets),
                avg_pct=100 * sum(rets) / len(rets),
                hold=sum(t["hold_s"] for t in trades) / len(trades),
                dd=dd, fee=sum(t["fee"] for t in trades))


def report(bars, at, N, M, stop_atr, slip, taker, notional):
    trades = simulate_long(bars, at, N, M, stop_atr, slip, taker, notional)
    s = stats(trades, notional)
    first, last = bars[0][4], bars[-1][4]
    print(f"窗口 {bars[0][0]}->{bars[-1][0]} 根数 {len(bars)}  N={N} M={M} stop={stop_atr}ATR "
          f"taker={taker * 1e4:.0f}bps slip={slip * 1e4:.0f}bps notional={notional:.0f}U")
    print(f"基准 买入持有 {100 * (last / first - 1):.2f}%")
    print(f"只做多: n={s['n']} net={s['net']:.2f}U win={s['win']:.1f}% avg={s['avg_pct']:.3f}%/笔 "
          f"hold={s['hold']:.0f}s maxDD={s['dd']:.2f}U 费用={s['fee']:.2f}U")
    return trades, s


def main():
    ap = argparse.ArgumentParser(description="通用只做多突破动量策略回测")
    ap.add_argument("--csv", required=True, help="K线 CSV 路径")
    ap.add_argument("--N", type=int, default=60, help="入场突破回看根数(默认60)")
    ap.add_argument("--M", type=int, default=180, help="离场回看根数(默认180)")
    ap.add_argument("--stop-atr", type=float, default=4.0, help="兜底止损=多少倍ATR(默认4)")
    ap.add_argument("--take-bps", type=float, default=5.0, help="taker费率bps(合约5/现货10)")
    ap.add_argument("--slip-bps", type=float, default=0.0, help="单边滑点bps(默认0)")
    ap.add_argument("--notional", type=float, default=100.0, help="每笔名义USDT(默认100)")
    a = ap.parse_args()
    bars = load_bars(a.csv)
    at = atr(bars, 20)
    report(bars, at, a.N, a.M, a.stop_atr, a.slip_bps / 1e4, a.take_bps / 1e4, a.notional)


if __name__ == "__main__":
    main()
