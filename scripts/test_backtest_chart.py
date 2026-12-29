#!/usr/bin/env python3
"""scripts/backtest_chart.py 的单元测试 (标准库 unittest, 纯逻辑合成数据)。"""
import json
import os
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import backtest_chart as bc  # noqa: E402


class TestClassify(unittest.TestCase):
    def test_classify(self):
        self.assertEqual(bc.classify("pmm-e-b-0-3"), ("long_entry", 0))
        self.assertEqual(bc.classify("pmm-e-s-1"), ("short_entry", 1))
        self.assertEqual(bc.classify("pmm-t-b-0"), ("long_exit", 0))
        self.assertEqual(bc.classify("pmm-c-s-1-9"), ("short_exit", 1))
        self.assertEqual(bc.classify("pmm_simple_futures-pmm-t-s-1-2"), ("short_exit", 1))
        self.assertEqual(bc.classify("CLOSE-SOXLUSDT-long"), ("close_at_end", None))
        self.assertEqual(bc.classify("LIQ-SOXLUSDT-short"), ("liq", None))
        self.assertEqual(bc.classify("weird"), ("other", None))


class TestDownsample(unittest.TestCase):
    def test_downsample_keeps_extremes_and_bounds(self):
        pts = [[i, 100 - i if i == 1234 else 100 + i, 0.0] for i in range(5000)]
        out = bc.downsample(pts, 500)
        self.assertLessEqual(len(out), 1200)
        self.assertIn(min(pts, key=lambda p: p[1]), out)
        self.assertEqual(out[0], pts[0])
        self.assertEqual(out[-1], pts[-1])
        self.assertTrue(all(out[i][0] < out[i + 1][0] for i in range(len(out) - 1)))

    def test_downsample_noop_when_small(self):
        pts = [[1, 2, 0], [2, 3, 0]]
        self.assertEqual(bc.downsample(pts, 500), pts)


class TestEquityAndBuild(unittest.TestCase):
    def _write_export(self, d, bars, first="2026-01-01T00:00:00+00:00", fills_rows=None):
        with open(os.path.join(d, "S_P_params.json"), "w", encoding="utf-8") as fh:
            json.dump(
                {
                    "strategy": "S",
                    "pair": "P",
                    "market": "futures",
                    "kline_bars": bars,
                    "kline_first_open_time": first,
                    "params": {"interval": "1m"},
                },
                fh,
            )
        with open(os.path.join(d, "S_P_equity.csv"), "w", encoding="utf-8") as fh:
            fh.write("bar_index,equity\n")
            for i in range(bars + 1):
                fh.write(f"{i},{100 + i}\n")
        with open(os.path.join(d, "S_P_fills.csv"), "w", encoding="utf-8") as fh:
            fh.write("index,timestamp,pair,side,position_side,fill_price,fill_size,fee,client_order_id,exchange_order_id\n")
            for r in fills_rows or []:
                fh.write(r)
        with open(os.path.join(d, "S_P_report.txt"), "w", encoding="utf-8") as fh:
            fh.write("report sample\n")

    def _write_log(self, d, text=""):
        p = os.path.join(d, "backtest.log")
        with open(p, "w", encoding="utf-8") as fh:
            fh.write(text)
        return p

    def _db(self, path, rows):
        con = sqlite3.connect(path)
        con.execute(
            "CREATE TABLE klines (market TEXT, pair TEXT, interval TEXT, open_time INTEGER, "
            "open TEXT, high TEXT, low TEXT, close TEXT, volume TEXT, close_time INTEGER)"
        )
        con.executemany(
            "INSERT INTO klines VALUES ('futures','P','1m',?,?,?,?,?,'0',?)",
            rows,
        )
        con.commit()
        con.close()

    def test_equity_len_mismatch_exits(self):
        d = tempfile.mkdtemp()
        with open(os.path.join(d, "S_P_equity.csv"), "w", encoding="utf-8") as fh:
            fh.write("bar_index,equity\n0,100\n1,101\n")
        with self.assertRaises(SystemExit):
            bc.load_equity(d, {"kline_bars": 5})

    def test_build_data_ok(self):
        d = tempfile.mkdtemp()
        self._write_export(
            d,
            2,
            fills_rows=[
                "0,2026-01-01T00:00:30+00:00,P,buy,long,10,1,0,pmm-e-b-0-1,x\n",
            ],
        )
        self._write_log(d)
        db = os.path.join(d, "t.db")
        first = bc.parse_ts_ms("2026-01-01T00:00:00+00:00")
        self._db(db, [(first + i * 60000, "10", "11", "9", str(10 + i), first + i * 60000 + 59999) for i in range(2)])
        data = bc.build_data(d, db)
        self.assertEqual(len(data["candles"]), 2)
        self.assertEqual(len(data["equity"]), 3)
        self.assertEqual(data["fills"][0]["kind"], "long_entry")
        self.assertEqual(data["fills"][0]["ts"], first + 30000)
        # dd: 首点 0, 其后 0 (单调上升)
        self.assertEqual([p[2] for p in data["equity"]], [0.0, 0.0, 0.0])
        self.assertEqual(data["equity"][1][0], first + 60000)  # bar_index 1 -> 第 1 根 bar 结束

    def test_missing_db_coverage_exits(self):
        d = tempfile.mkdtemp()
        self._write_export(d, 5)
        db = os.path.join(d, "t.db")
        first = bc.parse_ts_ms("2026-01-01T00:00:00+00:00")
        self._db(db, [(first, "10", "11", "9", "10", first + 59999)])
        with self.assertRaises(SystemExit):
            bc.build_data(d, db)

    def test_parse_log_reasons_pairs(self):
        d = tempfile.mkdtemp()
        p = self._write_log(
            d,
            "x INFO strategy.backtest: [pmm_simple_futures] 止损平仓: long 1.000000 @ ~10.0 (入场 10.5)\n"
            "x INFO strategy.backtest: [FILL] 屏障平仓 long 档0 1.000000 @ 9.9876 (入场 10.5) 盈亏 -0.5\n"
            "x INFO strategy.backtest: [pmm_simple_futures] 限时平仓: short 2.000000 @ ~10.0 (入场 9.9)\n"
            "x INFO strategy.backtest: [FILL] 屏障平仓 short 档1 2.000000 @ 10.0123 (入场 9.9) 盈亏 +0.1\n",
        )
        ev = bc.parse_log_exit_reasons(p)
        self.assertEqual([e["reason"] for e in ev], ["止损", "限时"])
        self.assertEqual(ev[1]["side"], "short")
        self.assertEqual(ev[1]["level"], 1)

    def test_attach_reason_and_mismatch(self):
        fills = [
            {"pos": "long", "level": 0, "size": 1.0, "cid": "pmm-c-b-0-1", "reason": ""},
            {"pos": "long", "level": 1, "size": 2.0, "cid": "pmm-c-b-1-2", "reason": ""},
        ]
        out = bc.attach_exit_reasons(fills, [
            {"reason": "止损", "side": "long", "level": 0, "size": 1.0},
            {"reason": "限时", "side": "long", "level": 1, "size": 2.0},
        ])
        self.assertEqual([f["reason"] for f in out], ["止损", "限时"])
        bad = [{"pos": "long", "level": 0, "size": 1.0, "cid": "pmm-c-b-0-1", "reason": ""}]
        with self.assertRaises(SystemExit):
            bc.attach_exit_reasons(bad, [{"reason": "止损", "side": "long", "level": 0, "size": 9.0}])

    def test_missing_log_exits(self):
        d = tempfile.mkdtemp()
        self._write_export(d, 1)
        db = os.path.join(d, "t.db")
        first = bc.parse_ts_ms("2026-01-01T00:00:00+00:00")
        self._db(db, [(first, "10", "11", "9", "10", first + 59999)])
        with self.assertRaises(SystemExit):
            bc.build_data(d, db)

    def test_build_data_attaches_c_exit_reason(self):
        d = tempfile.mkdtemp()
        self._write_export(
            d,
            1,
            fills_rows=[
                "0,2026-01-01T00:00:10+00:00,P,buy,long,10,1,0,pmm-e-b-0-1,x\n",
                "1,2026-01-01T00:00:20+00:00,P,sell,long,10.2,1,0,pmm-c-b-0-2,x\n",
            ],
        )
        self._write_log(
            d,
            "x INFO strategy.backtest: [pmm_simple_futures] 止损平仓: long 1.000000 @ ~10.2 (入场 10.0)\n"
            "x INFO strategy.backtest: [FILL] 屏障平仓 long 档0 1.000000 @ 10.2000 (入场 10.0) 盈亏 +0.2\n",
        )
        db = os.path.join(d, "t.db")
        first = bc.parse_ts_ms("2026-01-01T00:00:00+00:00")
        self._db(db, [(first, "10", "11", "9", "10", first + 59999)])
        data = bc.build_data(d, db)
        self.assertEqual(data["fills"][1]["reason"], "止损")


if __name__ == "__main__":
    unittest.main()
