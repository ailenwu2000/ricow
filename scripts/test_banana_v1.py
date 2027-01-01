import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import banana_v1 as bv


def test_ema_known():
    # span=3 -> alpha=0.5; [1,2,3] -> [1, 1.5, 2.25]
    assert bv.ema([1.0, 2.0, 3.0], 3) == [1.0, 1.5, 2.25]


def test_atr_known():
    # 恒定价差: 每根 h-l=2, TR 恒为2 -> atr 收敛到 2
    bars = [(i, 10, 11, 9, 10, 1) for i in range(30)]
    a = bv.atr(bars, 20)
    assert abs(a[-1] - 2.0) < 1e-9, a[-1]


def test_flat_no_trades():
    bars = [(i, 100, 101, 99, 100, 1) for i in range(80)]
    ind = bv.compute_indicators(bars)
    assert bv.simulate_leg(bars, ind, +1) == []
    assert bv.simulate_leg(bars, ind, -1) == []


def _trend_then_pullback():
    # 温和上行(每根 +0.1), 制造 ema5>ema13>ema34 且距离<0.8%; 第48根插一根下探到 ema5 下方
    bars = []
    for i in range(50):
        c = 100.0 + 0.1 * i
        h, l = c + 0.15, c - 0.15
        if i == 48:
            l = c - 0.45
        bars.append((i, c, h, l, c, 1))
    return bars


def test_long_entry_on_pullback():
    bars = _trend_then_pullback()
    ind = bv.compute_indicators(bars)
    assert bv.simulate_leg(bars, ind, +1), "应至少产生1笔多头"
    assert bv.simulate_leg(bars, ind, -1) == [], "上行不应有空头"


def test_no_repeat_open():
    bars = _trend_then_pullback() + _trend_then_pullback()
    ind = bv.compute_indicators(bars)
    for side in (+1, -1):
        tr = bv.simulate_leg(bars, ind, side)
        for a, b in zip(tr, tr[1:]):
            assert b["t_in"] > a["t_out"], (side, a, b)


def test_stats_sign():
    tr = [dict(t_in=0, t_out=1, side=1, pnl=5.0, ret=0.05, hold_s=10.0, fee=0.1),
          dict(t_in=2, t_out=3, side=1, pnl=-2.0, ret=-0.02, hold_s=20.0, fee=0.1)]
    s = bv._stats(tr)
    assert s["n"] == 2 and abs(s["net"] - 3.0) < 1e-9 and s["win"] == 50.0


def test_merge_sorted():
    a = [dict(t_out=5)]
    b = [dict(t_out=2)]
    assert [t["t_out"] for t in bv._merge([a, b])] == [2, 5]
