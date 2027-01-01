#!/usr/bin/env python3
"""BANANAUSDT V1(版本C) 回测: 纯标准库, 现货 1s。"""
import argparse
import os
from collections import Counter

FAST, MID, SLOW, ATR_N = 5, 13, 34, 20
SEP_MIN = 0.15
MAX_ENTRY_DISTANCE = 0.008
PULLBACK_WINDOW = 5      # 最近5秒(根)
REVERSE_N = 2            # 连续2根反向交叉
INIT_STOP_ATR = 1.5
TRAIL_ATR = 2.0
USE_SLOPE_EXIT = True
TAKER = 0.001            # 现货 taker 0.1%
NOTIONAL = 100.0


def ema(vals, span):
    a = 2.0 / (span + 1)
    out = [vals[0]]
    for v in vals[1:]:
        out.append(a * v + (1 - a) * out[-1])
    return out


def atr(bars, span):
    a = 2.0 / (span + 1)
    out = []
    for i, (_t, _o, h, l, _c, _v) in enumerate(bars):
        if i == 0:
            tr = h - l
            out.append(tr)
        else:
            pc = bars[i - 1][4]
            tr = max(h - l, abs(h - pc), abs(l - pc))
            out.append(a * tr + (1 - a) * out[-1])
    return out


def compute_indicators(bars):
    closes = [b[4] for b in bars]
    e5, e13, e34 = ema(closes, FAST), ema(closes, MID), ema(closes, SLOW)
    at = atr(bars, ATR_N)
    n = len(bars)
    slope, sep = [0.0] * n, [0.0] * n
    for i in range(n):
        if at[i] > 1e-12:
            sep[i] = abs(e5[i] - e13[i]) / at[i]
            if i >= 3:
                slope[i] = (e13[i] - e13[i - 3]) / at[i]
    return dict(ema5=e5, ema13=e13, ema34=e34, atr=at, slope=slope, sep=sep)


def simulate_leg(bars, ind, side, slip=0.0, use_slope=USE_SLOPE_EXIT, taker=TAKER, notional=NOTIONAL):
    e5, e13, e34 = ind["ema5"], ind["ema13"], ind["ema34"]
    at, slope, sep = ind["atr"], ind["slope"], ind["sep"]
    n = len(bars)
    trades = []
    i = SLOW + 4
    while i < n - 1:
        c = bars[i][4]
        if side > 0:
            trend = e5[i] > e13[i] > e34[i] and slope[i] > 0 and sep[i] > SEP_MIN and c > e13[i]
        else:
            trend = e5[i] < e13[i] < e34[i] and slope[i] < 0 and sep[i] > SEP_MIN and c < e13[i]
        if not trend:
            i += 1
            continue
        lo = i - PULLBACK_WINDOW + 1
        if side > 0:
            pb = any(bars[k][3] <= e5[k] for k in range(lo, i + 1))
            rec = bars[i][4] > e5[i] and bars[i - 1][4] > e5[i - 1]
        else:
            pb = any(bars[k][2] >= e5[k] for k in range(lo, i + 1))
            rec = bars[i][4] < e5[i] and bars[i - 1][4] < e5[i - 1]
        dist = abs(c - e13[i]) / c if c else 1.0
        if not (pb and rec and dist < MAX_ENTRY_DISTANCE):
            i += 1
            continue

        ei = i + 1
        entry = bars[ei][1] * (1 + side * slip)
        qty = notional / entry
        peak = entry
        stop = entry - side * INIT_STOP_ATR * at[ei]
        rev = 0
        j, exit_px, reason = ei, None, None
        while j < n:
            _t, o, h, l, cc, _v = bars[j]
            peak = max(peak, h) if side > 0 else min(peak, l)
            trail = peak - side * TRAIL_ATR * at[j]
            stop = max(stop, trail) if side > 0 else min(stop, trail)
            hit = (l <= stop) if side > 0 else (h >= stop)
            if hit:                                   # 先算止损(保守)
                exit_px, reason = (min(o, stop) if side > 0 else max(o, stop)), "stop"
                break
            revc = (e5[j] < e13[j]) if side > 0 else (e5[j] > e13[j])
            rev = rev + 1 if revc else 0
            srev = (slope[j] < 0) if side > 0 else (slope[j] > 0)
            if rev >= REVERSE_N:
                exit_px, reason = (bars[j + 1][1] if j + 1 < n else cc), "rev"
                break
            if use_slope and srev and j > ei:
                exit_px, reason = (bars[j + 1][1] if j + 1 < n else cc), "slope"
                break
            j += 1
        if exit_px is None:
            break                                     # 末尾仍持仓, 不记为一笔完整交易
        px_out = exit_px * (1 - side * slip)
        fee = qty * (entry + px_out) * taker
        pnl = side * (px_out - entry) * qty - fee
        trades.append(dict(t_in=bars[ei][0], t_out=bars[j][0], side=side, reason=reason,
                           pnl=pnl, ret=side * (px_out / entry - 1) - 2 * taker,
                           hold_s=(bars[j][0] - bars[ei][0]) / 1000.0, fee=fee))
        i = j + 1
    return trades


def load_bars(path):
    out = []
    with open(path) as f:
        next(f)
        for line in f:
            t, o, h, l, c, v = line.split(",")
            out.append((int(t), float(o), float(h), float(l), float(c), float(v)))
    return out


def _stats(trades, notional=NOTIONAL):
    if not trades:
        return dict(n=0, net=0.0, net_pct=0.0, win=0.0, avg_pct=0.0, hold=0.0, dd=0.0, fee=0.0)
    curve = peak = dd = 0.0
    for t in trades:
        curve += t["pnl"]
        peak = max(peak, curve)
        dd = min(dd, curve - peak)
    rets = [t["ret"] for t in trades]
    return dict(n=len(trades), net=curve, net_pct=100 * curve / notional,
                win=100 * sum(1 for r in rets if r > 0) / len(rets),
                avg_pct=100 * sum(rets) / len(rets),
                hold=sum(t["hold_s"] for t in trades) / len(trades),
                dd=dd, fee=sum(t["fee"] for t in trades))


def _merge(legs):
    return sorted([t for tr in legs for t in tr], key=lambda t: t["t_out"])


def report(bars, ind, slip, use_slope=True, taker=TAKER):
    long_t = simulate_leg(bars, ind, +1, slip, use_slope, taker)
    short_t = simulate_leg(bars, ind, -1, slip, use_slope, taker)
    all_t = _merge([long_t, short_t])
    first, last = bars[0][4], bars[-1][4]
    print(f"窗口 {bars[0][0]} -> {bars[-1][0]}  根数 {len(bars)}  slip_bps {slip * 1e4:.0f}  斜率出场 {'on' if use_slope else 'off'}")
    print(f"基准: 买入持有 {100 * (last / first - 1):.2f}%  做空持有 "
          f"{100 * (1 - last / first) - 2 * 100 * taker:.2f}%  持U 0%  taker_bps={taker * 1e4:.1f}")
    for name, tr in (("多腿", long_t), ("空腿", short_t), ("合计", all_t)):
        s = _stats(tr)
        print(f"{name}: n={s['n']:5d} net={s['net']:9.3f}U ({s['net_pct']:7.2f}%) "
              f"win={s['win']:5.1f}% avg={s['avg_pct']:6.3f}%/笔 hold={s['hold']:7.1f}s "
              f"maxDD={s['dd']:8.3f}U 费用={s['fee']:7.3f}U")
    net = _stats(all_t)["net"]
    for name, tr in (("多腿", long_t), ("空腿", short_t)):
        if tr:
            c = Counter(t["reason"] for t in tr)
            gross = sum(t["ret"] for t in tr) / len(tr) + 2 * taker
            print(f"{name} 出场分布: " + " ".join(f"{k}={v}" for k, v in c.most_common())
                  + f"  | 扣费前毛边/笔={100 * gross:.4f}%")
    print(f"结论: 扣费后净{'盈利(正期望)' if net > 0 else '亏损(无正期望)'} = {net:.3f} USDT")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--csv", default=os.path.expanduser("~/.hermes/cache/tmp/banana_BANANAUSDT_1s_5d.csv"))
    ap.add_argument("--slip-bps", type=float, default=0.0)
    ap.add_argument("--take-bps", type=float, default=10.0)  # 10bps=现货0.1%; 合约传5
    ap.add_argument("--no-slope-exit", action="store_true")
    a = ap.parse_args()
    bars = load_bars(a.csv)
    report(bars, compute_indicators(bars), a.slip_bps / 1e4,
           use_slope=not a.no_slope_exit, taker=a.take_bps / 1e4)


if __name__ == "__main__":
    main()
