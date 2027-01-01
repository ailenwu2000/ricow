#!/usr/bin/env python3
"""通用抓 K 线(现货/合约) -> CSV。keep-alive 复用连接。
现货: --host api.binance.com --prefix /api/v3    (limit<=1000)
合约: --host fapi.binance.com --prefix /fapi/v1  (limit<=1500)
示例: python3 scripts/fetch_banana_klines.py --host fapi.binance.com --prefix /fapi/v1 \
        --symbol BANANAUSDT --interval 1m --limit 1500 --days 5 \
        --out ~/.hermes/cache/tmp/banana_BANANAUSDT_fut_1m_5d.csv
"""
import argparse, http.client, json, os, time

DEFAULT_OUT = os.path.expanduser("~/.hermes/cache/tmp/klines.csv")


def _last_ts(path):
    if not os.path.exists(path):
        return None
    last = None
    with open(path) as f:
        for line in f:
            if line.startswith("open_time") or not line.strip():
                continue
            last = int(line.split(",", 1)[0])
    return last


def _get(conn, path):
    conn.request("GET", path)
    resp = conn.getresponse()
    body = resp.read()
    if resp.status != 200:
        raise RuntimeError(f"HTTP {resp.status}: {body[:200]!r}")
    return json.loads(body)


def fetch(host, prefix, symbol, interval, limit, days, out):
    end = int(time.time() * 1000)
    resume = _last_ts(out)
    fresh = resume is None
    start = end - days * 86400 * 1000 if fresh else resume + 1
    f = open(out, "a")
    if fresh:
        f.write("open_time,open,high,low,close,volume\n")
    conn = http.client.HTTPSConnection(host, timeout=30)
    total, cur = 0, start
    while cur < end:
        path = f"{prefix}/klines?symbol={symbol}&interval={interval}&startTime={cur}&limit={limit}"
        try:
            data = _get(conn, path)
        except Exception:
            conn.close()
            conn = http.client.HTTPSConnection(host, timeout=30)
            data = _get(conn, path)
        if not data:
            break
        for r in data:
            f.write(f"{r[0]},{r[1]},{r[2]},{r[3]},{r[4]},{r[5]}\n")
        f.flush()
        total += len(data)
        # 1s/1m 粒度: 下一根起点=最后一根 open+ 一个 interval(粗略按容错重拉即可)
        cur = data[-1][0] + (1000 if interval.endswith("s") else 60_000)
    conn.close()
    f.close()
    return start, cur, total


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="api.binance.com")
    ap.add_argument("--prefix", default="/api/v3")
    ap.add_argument("--symbol", default="BANANAUSDT")
    ap.add_argument("--interval", default="1s")
    ap.add_argument("--limit", type=int, default=1000)
    ap.add_argument("--days", type=int, default=5)
    ap.add_argument("--out", default=DEFAULT_OUT)
    a = ap.parse_args()
    s, e, total = fetch(a.host, a.prefix, a.symbol, a.interval, a.limit, a.days, a.out)
    print(f"rows_added={total} span={s}..{e} -> {a.out}")


if __name__ == "__main__":
    main()
