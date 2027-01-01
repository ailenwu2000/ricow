#!/usr/bin/env python3
"""BANANAUSDT 动量(唐奇安通道突破) 参数扫描。纯标准库, 复用 banana_v1 的指标/统计。
多空独立, 名义100U/腿, 合约taker 5bps; 入场=收盘破 N 根高/低, 出场=收盘破 M 根反向量, 兜底止损 4ATR。
输出含 分段(H1/H2) 与滑点(5/10bps) 压力列, 用于判断参数是否只是拟合单段行情。
用法: python3 scripts/momentum_banana.py
"""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import argparse
import banana_v1 as bv

CSV = os.path.expanduser("~/.hermes/cache/tmp/banana_BANANAUSDT_fut_1m_30d.csv")
TAKER = 0.0005


def simulate(bars, at, N, M, side, slip=0.0, taker=TAKER, notional=100.0):
    n = len(bars)
    trades = []
    i = N
    while i < n - 1:
        if side > 0:
            brk = bars[i][4] > max(bars[k][2] for k in range(i - N, i))
        else:
            brk = bars[i][4] < min(bars[k][3] for k in range(i - N, i))
        if not brk:
            i += 1
            continue
        ei = i + 1
        ep = bars[ei][1] * (1 + side * slip)
        q = notional / ep
        stop = ep - side * 4.0 * at[ei]
        j, exit_px = ei, None
        while j < n:
            o, h, l, c = bars[j][1], bars[j][2], bars[j][3], bars[j][4]
            if (side > 0 and l <= stop) or (side < 0 and h >= stop):
                exit_px = min(o, stop) if side > 0 else max(o, stop)
                break
            if j >= M:
                if side > 0:
                    ex = c < min(bars[k][3] for k in range(j - M, j))
                else:
                    ex = c > max(bars[k][2] for k in range(j - M, j))
                if ex:
                    exit_px = bars[j + 1][1] if j + 1 < n else c
                    break
            j += 1
        if exit_px is None:
            break
        pxo = exit_px * (1 - side * slip)
        fee = q * (ep + pxo) * taker
        trades.append(dict(t_in=bars[ei][0], t_out=bars[j][0], side=side,
                           ret=side * (pxo / ep - 1) - 2 * taker, pnl=side * (pxo - ep) * q - fee,
                           hold_s=(bars[j][0] - bars[ei][0]) / 1000.0, fee=fee))
        i = j + 1
    return trades


def _net(bars, at, N, M, slip=0.0, long_only=False):
    lt = simulate(bars, at, N, M, +1, slip=slip)
    if long_only:
        return lt, [], bv._merge([lt])
    st = simulate(bars, at, N, M, -1, slip=slip)
    return lt, st, bv._merge([lt, st])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--csv", default=CSV)
    ap.add_argument("--long-only", action="store_true")
    args = ap.parse_args()
    lo = args.long_only
    bars = bv.load_bars(args.csv)
    at = bv.compute_indicators(bars)["atr"]
    mid = bars[len(bars) // 2][0]
    first, last = bars[0][4], bars[-1][4]
    print(f"窗口 {bars[0][0]}->{bars[-1][0]} 根数 {len(bars)} 买入持有 {100 * (last / first - 1):.1f}%  合约taker={TAKER * 1e4:.0f}bps")
    print(f"{'N':>4}{'M':>4}{'净U':>8}{'笔':>4}{'多U':>7}{'空U':>7}{'胜%':>5}{'毛边%':>7}{'回撤':>7}{'H1':>7}{'H2':>7}{'slip5':>8}{'slip10':>8}")
    rows = []
    for N in (60, 90, 120, 140, 180, 240):
        for M in sorted({N, 90, 120, 180, 240}):
            if M > 3 * N:
                continue
            lt, st, allt = _net(bars, at, N, M, long_only=lo)
            s = bv._stats(allt)
            rets = [t["ret"] for t in allt]
            gross = (sum(rets) / len(rets) + 2 * TAKER) * 100 if rets else 0.0
            h1 = bv._stats([t for t in allt if t["t_out"] < mid])["net"]
            h2 = bv._stats([t for t in allt if t["t_out"] >= mid])["net"]
            s5 = bv._stats(_net(bars, at, N, M, 5e-4, long_only=lo)[2])["net"]
            s10 = bv._stats(_net(bars, at, N, M, 1e-3, long_only=lo)[2])["net"]
            rows.append((N, M, s["net"], s["n"], bv._stats(lt)["net"], bv._stats(st)["net"],
                         s["win"], gross, s["dd"], h1, h2, s5, s10))
    rows.sort(key=lambda r: -r[2])
    for r in rows:
        print(f"{r[0]:>4}{r[1]:>4}{r[2]:>8.1f}{r[3]:>4}{r[4]:>7.1f}{r[5]:>7.1f}{r[6]:>5.0f}"
              f"{r[7]:>7.3f}{r[8]:>7.1f}{r[9]:>7.1f}{r[10]:>7.1f}{r[11]:>8.1f}{r[12]:>8.1f}")


if __name__ == "__main__":
    main()
