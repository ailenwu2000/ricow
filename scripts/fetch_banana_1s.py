#!/usr/bin/env python3
"""抓币安现货 BANANAUSDT 最近 N 天 1s K 线 -> CSV(缓存)。
用法: python3 scripts/fetch_banana_1s.py --days 5
多线程(每线程一条 keep-alive 连接)分片抓取后合并; 1s K 线单请求上限 1000 根。
"""
import argparse, http.client, json, os, time
from concurrent.futures import ThreadPoolExecutor

HOST = "api.binance.com"
OUT = os.path.expanduser("~/.hermes/cache/tmp/banana_BANANAUSDT_1s_5d.csv")
THREADS = 8


def _fetch_slice(symbol, lo, hi):
    """抓 (lo, hi] 区间的 1s K 线, 返回原始行列表。"""
    conn = http.client.HTTPSConnection(HOST, timeout=30)
    rows, cur = [], lo + 1000
    while cur < hi:
        path = f"/api/v3/klines?symbol={symbol}&interval=1s&startTime={cur}&limit=1000"
        for attempt in range(3):
            try:
                conn.request("GET", path)
                resp = conn.getresponse()
                body = resp.read()
                if resp.status != 200:
                    raise RuntimeError(f"HTTP {resp.status}: {body[:200]!r}")
                data = json.loads(body)
                break
            except Exception:
                conn.close()
                conn = http.client.HTTPSConnection(HOST, timeout=30)
        else:
            raise RuntimeError(f"slice {lo}..{hi} failed at {cur}")
        if not data:
            break
        rows.extend(data)
        cur = data[-1][0] + 1000
    conn.close()
    return rows


def fetch(symbol, days, out, threads=THREADS):
    end = int(time.time() * 1000)
    start = end - days * 86400 * 1000
    step = (end - start) // threads
    bounds = [(start + i * step, start + (i + 1) * step) for i in range(threads)]
    bounds[-1] = (bounds[-1][0], end)
    with ThreadPoolExecutor(max_workers=threads) as ex:
        chunks = list(ex.map(lambda b: _fetch_slice(symbol, *b), bounds))
    rows = sorted({r[0]: r for ch in chunks for r in ch}.values(), key=lambda r: r[0])
    with open(out + ".tmp", "w") as f:
        f.write("open_time,open,high,low,close,volume\n")
        for r in rows:
            f.write(f"{r[0]},{r[1]},{r[2]},{r[3]},{r[4]},{r[5]}\n")
    os.replace(out + ".tmp", out)
    return start, end, rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--symbol", default="BANANAUSDT")
    ap.add_argument("--days", type=int, default=5)
    ap.add_argument("--out", default=OUT)
    ap.add_argument("--threads", type=int, default=THREADS)
    a = ap.parse_args()
    s, e, rows = fetch(a.symbol, a.days, a.out, a.threads)
    print(f"rows={len(rows)} span={rows[0][0]}..{rows[-1][0]} -> {a.out}")


if __name__ == "__main__":
    main()
