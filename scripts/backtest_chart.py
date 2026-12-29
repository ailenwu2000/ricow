#!/usr/bin/env python3
"""ricow 回测图表: 读 --export-dir 四件套 + 本地 K 线库 -> 自包含 HTML。

用法:
  python3 scripts/backtest_chart.py --export-dir backtests/pmm-soxl-5d-1m \
      --db ricow.db --out backtests/pmm-soxl-5d-1m/chart.html

零第三方依赖 (仅标准库), 生成的 HTML 内联 CSS/JS, 浏览器离线可看。
数据来源:
  - fills/equity/params/report: ricow backtest --export-dir 的四件套;
  - 价格背景: <root>/ricow.db 的 klines 表 (回测回填的缓存), 1s 会聚合成 1m 展示。
口径纪律: 指标数字一律来自 report.txt 原文, 不在图表里重算第二套。
任何输入缺失/不对齐 -> 中文报错退出 (SystemExit), 不做降级。
"""
import argparse
import csv
import html
import json
import os
import re
import sqlite3
import sys
from datetime import datetime, timezone

INTERVAL_MS = {
    "1s": 1000,
    "1m": 60000,
    "5m": 300000,
    "15m": 900000,
    "1h": 3600000,
    "4h": 14400000,
    "1d": 86400000,
}
MAX_EQUITY_POINTS = 4000
MAX_PRICE_BUCKET_MS = 60000  # 价格背景最细 1m (5 天 1s=432k 根全画太重)


def _one(dirpath: str, suffix: str) -> str:
    fs = [f for f in os.listdir(dirpath) if f.endswith(suffix)]
    if len(fs) != 1:
        sys.exit(f"export-dir 内 {suffix} 文件应恰好 1 个, 实得: {fs}")
    return os.path.join(dirpath, fs[0])


def load_params(dirpath: str) -> dict:
    with open(_one(dirpath, "_params.json"), encoding="utf-8") as fh:
        return json.load(fh)


def parse_ts_ms(s: str) -> int:
    """RFC3339 -> epoch ms (要求带时区, 导出为 +00:00)。"""
    return int(datetime.fromisoformat(s).timestamp() * 1000)


def classify(cid: str):
    """订单标签 -> (kind, level); 见 crates/ricow_strategies/src/pmm_simple.rs:41-56。

    kind ∈ long_entry|short_entry|long_exit|short_exit|liq|close_at_end|other
    """
    i = cid.rfind("pmm-")
    if i >= 0:
        parts = cid[i + 4:].split("-")
        if (
            len(parts) >= 3
            and parts[0] in ("e", "t", "c")
            and parts[1] in ("b", "s")
            and parts[2].isdigit()
        ):
            role, leg, lvl = parts[0], parts[1], int(parts[2])
            if role == "e":  # 入场 = 开该腿仓
                return ("long_entry" if leg == "b" else "short_entry"), lvl
            return ("long_exit" if leg == "b" else "short_exit"), lvl
    if "LIQ-" in cid:
        return "liq", None
    if "CLOSE-" in cid:
        return "close_at_end", None
    return "other", None


def role_of(cid: str):
    """订单标签角色: e=入场 / t=止盈限价 / c=屏障市价平仓; 非本策略订单 None。"""
    i = cid.rfind("pmm-")
    if i >= 0:
        parts = cid[i + 4:].split("-")
        if len(parts) >= 3 and parts[0] in ("e", "t", "c"):
            return parts[0]
    return None


LOG_REASON_MAP = {"市价止盈": "止盈(市价)", "止损": "止损", "限时": "限时", "移动止损": "移动止损"}
_EXIT_RE = re.compile(r"\[pmm_simple_futures\] (市价止盈|止损|限时|移动止损)平仓: (long|short) ")
_FILL_EXIT_RE = re.compile(r"\[FILL\] 屏障平仓 (long|short) 档(\d+) ([\d.]+) @")


def parse_log_exit_reasons(log_path: str) -> list:
    """解析回测日志里策略自己打印的屏障平仓原因, 与紧随的 [FILL] 屏障平仓 行按顺序配对。

    cid 的 role=c 不编码原因 (止损/限时/移动止损/市价止盈共用 c), 逐笔原因只有日志里有。
    返回 [{reason, side, level, size}] (日志顺序)。原因行无对应 FILL 行 -> 报错 (不猜)。
    """
    pending = []
    out = []
    with open(log_path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            m = _EXIT_RE.search(line)
            if m:
                pending.append(m.group(1))
                continue
            m = _FILL_EXIT_RE.search(line)
            if m:
                if not pending:
                    sys.exit(f"日志解析错位: [FILL] 屏障平仓 前无对应平仓原因行: {line.strip()}")
                reason = pending.pop(0)
                out.append(
                    {
                        "reason": LOG_REASON_MAP.get(reason, reason),
                        "side": m.group(1),
                        "level": int(m.group(2)),
                        "size": float(m.group(3)),
                    }
                )
    if pending:
        sys.exit(f"日志中平仓原因行无对应 [FILL] 屏障平仓 行: {pending}")
    return out


def attach_exit_reasons(fills: list, log_events: list) -> list:
    """把日志平仓原因按顺序贴到 role=c 的 fill 上; 对不上/数量不符 -> 报错 (不猜)。"""
    q = list(log_events)
    for f in fills:
        if role_of(f["cid"]) != "c":
            continue
        if not q:
            sys.exit(f"日志平仓原因不足: fill {f['cid']} ({f['ts']}) 找不到对应原因行")
        e = q.pop(0)
        if (
            e["side"] != f["pos"]
            or e["level"] != f["level"]
            or abs(e["size"] - f["size"]) > 1e-6
        ):
            sys.exit(f"日志平仓原因与 fill 不匹配: log={e} fill={f}")
        f["reason"] = e["reason"]
    if q:
        sys.exit(f"日志平仓原因多出未消费: {q}")
    return fills


def load_fills(dirpath: str) -> list:
    rows = []
    with open(_one(dirpath, "_fills.csv"), newline="", encoding="utf-8") as fh:
        for r in csv.DictReader(fh):
            kind, lvl = classify(r["client_order_id"])
            reason = ""
            if role_of(r["client_order_id"]) == "t":
                reason = "止盈"
            elif kind == "liq":
                reason = "强平"
            elif kind == "close_at_end":
                reason = "期末平仓"
            rows.append(
                {
                    "ts": parse_ts_ms(r["timestamp"]),
                    "side": r["side"],
                    "pos": r["position_side"] or "",
                    "price": float(r["fill_price"]),
                    "size": float(r["fill_size"]),
                    "fee": float(r["fee"]),
                    "cid": r["client_order_id"],
                    "kind": kind,
                    "level": lvl,
                    "reason": reason,
                }
            )
    rows.sort(key=lambda x: x["ts"])
    return rows


def load_equity(dirpath: str, params: dict) -> list:
    with open(_one(dirpath, "_equity.csv"), newline="", encoding="utf-8") as fh:
        rows = [(int(r["bar_index"]), float(r["equity"])) for r in csv.DictReader(fh)]
    n = int(params["kline_bars"])
    if len(rows) != n + 1 or rows[0][0] != 0 or rows[-1][0] != n:
        sys.exit(
            f"equity.csv 与 K 线不对齐: rows={len(rows)}, kline_bars={n} "
            f"(期望 rows=n+1, bar_index 0..n)"
        )
    return rows


def load_candles(db_path: str, market: str, pair: str, interval: str, start_ms: int, end_ms: int, step_ms: int) -> list:
    """从本地 klines 表读 [start_ms, end_ms) 的 K 线, 聚合成展示桶 (<=1m) 蜡烛。"""
    if not os.path.exists(db_path):
        sys.exit(f"K 线库不存在: {db_path} (先在该 root 下成功跑过一次回测, 缓存会落 klines 表)")
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    q = (
        "SELECT open_time, open, high, low, close FROM klines "
        "WHERE market=? AND pair=? AND interval=? AND open_time>=? AND open_time<? "
        "ORDER BY open_time"
    )
    rows = con.execute(q, (market, pair, interval, start_ms, end_ms)).fetchall()
    con.close()
    expect = (end_ms - start_ms) // step_ms
    if len(rows) < expect:
        sys.exit(
            f"K 线库未覆盖回测窗口: 需 {expect} 根 {interval}, 实得 {len(rows)} "
            f"(market={market} pair={pair}); 缺数据必须报错, 不得降级出图"
        )
    bucket = min(step_ms, MAX_PRICE_BUCKET_MS)
    out, cur = [], None
    for t, o, h, l, c in rows:
        b = (t // bucket) * bucket
        if cur is None or cur[0] != b:
            if cur is not None:
                out.append(cur)
            cur = [b, float(o), float(h), float(l), float(c)]
        else:
            cur[2] = max(cur[2], float(h))
            cur[3] = min(cur[3], float(l))
            cur[4] = float(c)
    if cur is not None:
        out.append(cur)
    return out


def compute_drawdown(vals: list) -> list:
    peak = float("-inf")
    out = []
    for v in vals:
        if v > peak:
            peak = v
        out.append((v - peak) / peak if peak else 0.0)
    return out


def downsample(pts: list, max_points: int = MAX_EQUITY_POINTS) -> list:
    """按桶保留首/末/最小权益/最深回撤点 (先全分辨率算完再抽稀)。"""
    n = len(pts)
    if n <= max_points:
        return pts
    k = (n + max_points - 1) // max_points
    out = []
    for i in range(0, n, k):
        chunk = pts[i:i + k]
        lo_v = min(chunk, key=lambda p: p[1])
        lo_dd = min(chunk, key=lambda p: p[2])
        keep = {chunk[0][0]: chunk[0], chunk[-1][0]: chunk[-1], lo_v[0]: lo_v, lo_dd[0]: lo_dd}
        out.extend(keep[p] for p in sorted(keep))
    return out


def build_data(export_dir: str, db_path: str, log_path=None) -> dict:
    params = load_params(export_dir)
    interval = str(params.get("params", {}).get("interval") or "1s")
    if interval not in INTERVAL_MS:
        sys.exit(f"不支持的 interval: {interval}")
    step = INTERVAL_MS[interval]
    n = int(params["kline_bars"])
    first_ms = parse_ts_ms(params["kline_first_open_time"])
    end_ms = first_ms + n * step
    candles = load_candles(db_path, params["market"], params["pair"], interval, first_ms, end_ms, step)
    eq_rows = load_equity(export_dir, params)
    eq_vals = [v for _, v in eq_rows]
    dds = compute_drawdown(eq_vals)
    eq_pts = []
    for bi, v in eq_rows:
        t = first_ms if bi == 0 else first_ms + bi * step
        eq_pts.append([t, v, dds[bi]])
    eq_pts = downsample(eq_pts)
    fills = load_fills(export_dir)
    if log_path is None:
        log_path = os.path.join(export_dir, "backtest.log")
    if not os.path.exists(log_path):
        sys.exit(
            f"缺少回测日志: {log_path} (cid 的 role=c 不带平仓原因, 止损/限时/移动止损的逐笔原因只在日志里。"
            "重跑回测时把 stdout+stderr 重定向到该文件)"
        )
    attach_exit_reasons(fills, parse_log_exit_reasons(log_path))
    with open(_one(export_dir, "_report.txt"), encoding="utf-8") as fh:
        report = fh.read()
    return {
        "meta": {
            "strategy": params["strategy"],
            "pair": params["pair"],
            "market": params["market"],
            "interval": interval,
            "step": step,
            "first": first_ms,
            "last": end_ms,
            "first_label": datetime.fromtimestamp(first_ms / 1000, timezone.utc).strftime("%Y-%m-%d %H:%M"),
            "last_label": datetime.fromtimestamp((end_ms - 1) / 1000, timezone.utc).strftime("%Y-%m-%d %H:%M"),
        },
        "candles": candles,
        "equity": eq_pts,
        "fills": fills,
        "report": report,
    }


HTML_TEMPLATE = """<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>__TITLE__</title>
<style>
  :root { --bg:#f8fafc; --fg:#0f172a; --muted:#64748b; --line:#e2e8f0; }
  * { box-sizing: border-box; }
  body { margin:0; padding:16px 20px 40px; background:var(--bg); color:var(--fg);
         font: 13px/1.5 system-ui, -apple-system, "PingFang SC", "Microsoft YaHei", sans-serif; }
  h1 { font-size: 16px; margin: 0 0 8px; }
  .meta { color: var(--muted); margin-bottom: 12px; }
  details { margin-bottom: 12px; }
  details pre { background:#fff; border:1px solid var(--line); border-radius:6px; padding:10px 12px;
                max-height: 320px; overflow:auto; font: 12px/1.5 ui-monospace, Menlo, Consolas, monospace; white-space: pre-wrap; }
  .cards { display:flex; flex-wrap:wrap; gap:8px; margin-bottom:10px; }
  .card { background:#fff; border:1px solid var(--line); border-radius:6px; padding:6px 10px; }
  .card b { display:block; font-size: 14px; }
  .card span { color: var(--muted); font-size: 11px; }
  .panel { background:#fff; border:1px solid var(--line); border-radius:8px; padding:8px 8px 4px; margin-bottom:12px; position:relative; }
  canvas { display:block; width:100%; }
  .legend { display:flex; flex-wrap:wrap; gap:14px; padding:4px 8px 8px; color:var(--muted); font-size:12px; }
  .legend i { display:inline-block; width:9px; height:9px; margin-right:4px; border-radius:2px; vertical-align:-1px; }
  #tip { position:fixed; display:none; pointer-events:none; z-index:10; background:rgba(15,23,42,.92); color:#fff;
         border-radius:6px; padding:6px 8px; font:12px/1.5 ui-monospace, Menlo, Consolas, monospace; max-width:360px; white-space:pre-line; }
  table { width:100%; border-collapse:collapse; background:#fff; }
  th, td { padding:4px 6px; border-bottom:1px solid var(--line); text-align:right; white-space:nowrap; }
  th:nth-child(-n+6), td:nth-child(-n+6) { text-align:left; }
  td.cid { font: 11px ui-monospace, Menlo, Consolas, monospace; color: var(--muted); text-align:left; }
  thead th { position: sticky; top: 0; background:#f1f5f9; }
  .tblwrap { max-height: 520px; overflow:auto; border:1px solid var(--line); border-radius:6px; background:#fff; }
  .pager { display:flex; gap:10px; align-items:center; padding:8px 2px; color:var(--muted); }
  button { padding:4px 10px; border:1px solid var(--line); background:#fff; border-radius:5px; cursor:pointer; }
  button:disabled { opacity:.4; cursor:default; }
  .hint { color:var(--muted); font-size:12px; margin: 4px 0 10px; }
</style>
</head>
<body>
<h1>__TITLE__</h1>
<div class="meta">__META__</div>
<details><summary>回测报告全文 (report.txt)</summary><pre>__REPORT__</pre></details>
<div class="cards" id="cards"></div>
<div class="panel">
  <canvas id="price"></canvas>
  <div class="legend">
    <span><i style="background:#16a34a"></i>开多 ▲</span>
    <span><i style="background:#0f766e"></i>平多 ▼</span>
    <span><i style="background:#ea580c"></i>开空 ▼</span>
    <span><i style="background:#b45309"></i>平空 ▲</span>
    <span><i style="background:#dc2626"></i>强平</span>
    <span><i style="background:#7c3aed"></i>期末平仓</span>
    <span><i style="background:#64748b"></i>其他</span>
  </div>
</div>
<div class="panel">
  <canvas id="eq"></canvas>
  <div class="legend"><span><i style="background:#2563eb"></i>权益 (USDT, 左轴)</span><span><i style="background:#fecaca"></i>回撤 % (右轴)</span></div>
</div>
<div class="hint">滚轮缩放 · 左键拖拽平移 · 双击重置。价格背景为 1m 蜡烛 (K 线缓存聚合); 成交标记为逐笔 fill 原时间。</div>
<div class="tblwrap">
  <table>
    <thead><tr><th>时间 (UTC)</th><th>方向</th><th>持仓侧</th><th>动作</th><th>平仓原因</th><th>档位</th><th>价格</th><th>数量</th><th>手续费</th><th>client_order_id</th></tr></thead>
    <tbody id="tbody"></tbody>
  </table>
</div>
<div class="pager">
  <button id="prev">上一页</button><button id="next">下一页</button>
  <span id="pginfo"></span>
</div>
<div id="tip"></div>
<script>
const DATA = __DATA__;
const ACTION_LABEL = {long_entry:'开多', short_entry:'开空', long_exit:'平多', short_exit:'平空', liq:'强平', close_at_end:'期末平仓', other:'其他'};
const KIND_COLOR = {long_entry:'#16a34a', short_entry:'#ea580c', long_exit:'#0f766e', short_exit:'#b45309', liq:'#dc2626', close_at_end:'#7c3aed', other:'#64748b'};
const M = DATA.meta;
const STEP = M.step;
const TICKS = [[1e3,'1s'],[6e4,'1m'],[3e5,'5m'],[9e5,'15m'],[3.6e6,'1h'],[4*3.6e6,'4h'],[432e5,'12h'],[864e5,'1d'],[3*864e5,'3d'],[7*864e5,'7d']];
const full = { t0: DATA.candles[0][0], t1: DATA.candles[DATA.candles.length-1][0] + STEP };
let view = { t0: full.t0, t1: full.t1 };
const priceCv = document.getElementById('price'), eqCv = document.getElementById('eq');
const tip = document.getElementById('tip');
let lastPriceGeom = null, lastEqGeom = null, mouse = null;

function fmtTs(ms){ return new Date(ms).toISOString().replace('T',' ').slice(0,19); }
function fmtShort(ms){ const s = new Date(ms).toISOString(); return s.slice(5,16).replace('T',' '); }
function usd(v){ return v.toLocaleString('en-US',{minimumFractionDigits:2, maximumFractionDigits:2}); }
function setup(cv, h){
  const dpr = window.devicePixelRatio || 1;
  const w = cv.clientWidth;
  cv.width = Math.round(w*dpr); cv.height = Math.round(h*dpr); cv.style.height = h+'px';
  const ctx = cv.getContext('2d'); ctx.setTransform(dpr,0,0,dpr,0,0);
  return { ctx, w, h };
}
function pickTick(span){
  for (const [ms,label] of TICKS) { if (span / ms <= 8) return [ms,label]; }
  return TICKS[TICKS.length-1];
}
function drawTimeAxis(ctx, x0, x1, y, W){
  const span = view.t1 - view.t0;
  const [ms] = pickTick(span);
  const first = Math.ceil(view.t0 / ms) * ms;
  ctx.strokeStyle = '#e5e7eb'; ctx.fillStyle = '#64748b'; ctx.font = '11px system-ui'; ctx.textAlign = 'center';
  for (let t = first; t <= view.t1; t += ms) {
    const x = x0 + (t - view.t0) / span * W;
    ctx.beginPath(); ctx.moveTo(x, 10); ctx.lineTo(x, y); ctx.stroke();
    ctx.fillText(fmtShort(t), x, y + 14);
  }
}
function drawPrice(){
  const { ctx, w, h } = setup(priceCv, 420);
  ctx.clearRect(0,0,w,h);
  const padL=64, padR=14, padT=12, padB=26, W=w-padL-padR, H=h-padT-padB;
  const vis = DATA.candles.filter(c => c[0]+STEP > view.t0 && c[0] < view.t1);
  let lo = Infinity, hi = -Infinity;
  for (const c of vis) { if (c[3] < lo) lo = c[3]; if (c[2] > hi) hi = c[2]; }
  if (!isFinite(lo)) { lo = 0; hi = 1; }
  const padv = (hi - lo) * 0.06 || 0.01; lo -= padv; hi += padv;
  const X = t => padL + (t - view.t0) / (view.t1 - view.t0) * W;
  const Y = p => padT + (hi - p) / (hi - lo) * H;
  lastPriceGeom = { X, Y, padL, padR, padT, H, W, lo, hi };
  ctx.strokeStyle = '#e5e7eb'; ctx.fillStyle = '#64748b'; ctx.font = '11px system-ui'; ctx.textAlign = 'right';
  for (let i = 0; i <= 4; i++) {
    const p = lo + (hi - lo) * i / 4, y = Y(p);
    ctx.beginPath(); ctx.moveTo(padL, y); ctx.lineTo(w-padR, y); ctx.stroke();
    ctx.fillText(p.toFixed(2), padL-6, y+4);
  }
  drawTimeAxis(ctx, padL, w-padR, h-padB+4, W);
  const bw = vis.length ? W / ((view.t1 - view.t0) / STEP) : 0;
  if (bw >= 2.2) {
    const bodyW = Math.max(1, bw * 0.62);
    for (const c of vis) {
      const xc = X(c[0] + STEP/2), up = c[4] >= c[1];
      ctx.strokeStyle = up ? '#16a34a' : '#dc2626'; ctx.fillStyle = ctx.strokeStyle;
      ctx.beginPath(); ctx.moveTo(xc, Y(c[2])); ctx.lineTo(xc, Y(c[3])); ctx.stroke();
      const y1 = Y(Math.max(c[1], c[4])), y2 = Y(Math.min(c[1], c[4]));
      ctx.fillRect(xc - bodyW/2, y1, bodyW, Math.max(1, y2 - y1));
    }
  } else {
    ctx.strokeStyle = '#334155'; ctx.lineWidth = 1; ctx.beginPath();
    for (const c of vis) { const x = X(c[0] + STEP/2), y = Y(c[4]); if (c === vis[0]) ctx.moveTo(x,y); else ctx.lineTo(x,y); }
    ctx.stroke(); ctx.lineWidth = 1;
  }
  for (const f of DATA.fills) {
    if (f.ts < view.t0 || f.ts > view.t1) continue;
    const x = X(f.ts), y = Y(f.price);
    if (y < padT || y > padT + H) continue;
    const buy = f.side === 'buy', s = (f.kind.endsWith('entry')) ? 6 : 5;
    const cy = buy ? y + 9 : y - 9;
    ctx.fillStyle = KIND_COLOR[f.kind] || '#64748b';
    ctx.beginPath();
    if (buy) { ctx.moveTo(x, cy - s); ctx.lineTo(x - s, cy + s); ctx.lineTo(x + s, cy + s); }
    else     { ctx.moveTo(x, cy + s); ctx.lineTo(x - s, cy - s); ctx.lineTo(x + s, cy - s); }
    ctx.closePath(); ctx.fill();
  }
  if (mouse) {
    const x = mouse.x;
    if (x > padL && x < w - padR) {
      ctx.strokeStyle = 'rgba(100,116,139,.55)'; ctx.setLineDash([3,3]);
      ctx.beginPath(); ctx.moveTo(x, padT); ctx.lineTo(x, padT + H); ctx.stroke(); ctx.setLineDash([]);
    }
  }
}
function drawEq(){
  const { ctx, w, h } = setup(eqCv, 200);
  ctx.clearRect(0,0,w,h);
  const padL=64, padR=48, padT=10, padB=26, W=w-padL-padR, H=h-padT-padB;
  const vis = DATA.equity.filter(p => p[0] >= view.t0 && p[0] <= view.t1);
  let lo = Infinity, hi = -Infinity, ddMin = 0;
  for (const p of vis) { if (p[1] < lo) lo = p[1]; if (p[1] > hi) hi = p[1]; if (p[2] < ddMin) ddMin = p[2]; }
  if (!isFinite(lo)) { lo = 0; hi = 1; }
  const padv = (hi - lo) * 0.08 || 1; lo -= padv; hi += padv;
  const X = t => padL + (t - view.t0) / (view.t1 - view.t0) * W;
  const Y = v => padT + (hi - v) / (hi - lo) * H;
  const Yd = v => padT + (0 - v) / (0 - (ddMin || -0.001)) * H;
  lastEqGeom = { X, Y, padL, padR, padT, H, W, lo, hi };
  ctx.strokeStyle = '#e5e7eb'; ctx.fillStyle = '#64748b'; ctx.font = '11px system-ui';
  ctx.textAlign = 'right';
  for (let i = 0; i <= 2; i++) {
    const v = lo + (hi - lo) * i / 2, y = Y(v);
    ctx.beginPath(); ctx.moveTo(padL, y); ctx.lineTo(w-padR, y); ctx.stroke();
    ctx.fillText(v.toFixed(2), padL-6, y+4);
  }
  ctx.textAlign = 'left';
  for (let i = 0; i <= 2; i++) {
    const v = (ddMin || -0.001) * i / 2, y = Yd(v);
    ctx.fillText((v*100).toFixed(2)+'%', w-padR+6, y+4);
  }
  drawTimeAxis(ctx, padL, w-padR, h-padB+4, W);
  if (vis.length > 1) {
    ctx.fillStyle = 'rgba(248,113,113,.28)'; ctx.beginPath();
    ctx.moveTo(X(vis[0][0]), Yd(0));
    for (const p of vis) ctx.lineTo(X(p[0]), Yd(p[2]));
    ctx.lineTo(X(vis[vis.length-1][0]), Yd(0)); ctx.closePath(); ctx.fill();
    ctx.strokeStyle = '#2563eb'; ctx.lineWidth = 1.5; ctx.beginPath();
    for (let i = 0; i < vis.length; i++) {
      const p = vis[i], x = X(p[0]), y = Y(p[1]);
      if (i === 0) ctx.moveTo(x,y); else ctx.lineTo(x,y);
    }
    ctx.stroke(); ctx.lineWidth = 1;
  }
  if (mouse) {
    const x = mouse.x;
    if (x > padL && x < w - padR) {
      ctx.strokeStyle = 'rgba(100,116,139,.55)'; ctx.setLineDash([3,3]);
      ctx.beginPath(); ctx.moveTo(x, padT); ctx.lineTo(x, padT + H); ctx.stroke(); ctx.setLineDash([]);
    }
  }
}
function redraw(){ drawPrice(); drawEq(); }
function showTip(ev){
  const el = ev.target === priceCv ? priceCv : eqCv;
  const r = el.getBoundingClientRect();
  const x = ev.clientX - r.left, y = ev.clientY - r.top;
  mouse = { x };
  const t = view.t0 + (x - 64) / (el.clientWidth - 64 - (el === priceCv ? 14 : 48)) * (view.t1 - view.t0);
  let lines = [];
  const ci = DATA.candles.findIndex(c => c[0] <= t && t < c[0] + STEP);
  if (ci >= 0) {
    const c = DATA.candles[ci];
    lines.push(fmtTs(c[0]) + ' UTC');
    lines.push('O ' + c[1].toFixed(3) + '  H ' + c[2].toFixed(3) + '  L ' + c[3].toFixed(3) + '  C ' + c[4].toFixed(3));
  }
  if (el === priceCv && lastPriceGeom) {
    let best = null, bd = 14;
    for (const f of DATA.fills) {
      const fx = lastPriceGeom.X(f.ts), fy = lastPriceGeom.Y(f.price);
      const d = Math.hypot(fx - x, fy - y);
      if (d < bd) { bd = d; best = f; }
    }
    if (best) {
      lines.push('--- ' + (best.reason ? (best.reason + ' ') : '') + (ACTION_LABEL[best.kind]||best.kind) + (best.level != null ? (' 档' + best.level) : '') +
                 '  ' + best.side.toUpperCase() + (best.pos ? ' / ' + best.pos : ''));
      lines.push('价 ' + best.price.toFixed(4) + '  量 ' + best.size.toFixed(4) + '  费 ' + best.fee.toFixed(4));
      lines.push(best.cid);
    }
  }
  if (el === eqCv) {
    let bi = 0, bd = Infinity;
    for (let i = 0; i < DATA.equity.length; i++) {
      const d = Math.abs(DATA.equity[i][0] - t);
      if (d < bd) { bd = d; bi = i; }
    }
    const p = DATA.equity[bi];
    lines.push('权益 ' + usd(p[1]) + ' USDT  回撤 ' + (p[2]*100).toFixed(3) + '%');
  }
  if (!lines.length) { tip.style.display = 'none'; mouse = null; redraw(); return; }
  tip.textContent = lines.join('\\n');
  tip.style.display = 'block';
  tip.style.left = Math.min(ev.clientX + 14, window.innerWidth - 380) + 'px';
  tip.style.top = Math.min(ev.clientY + 14, window.innerHeight - 120) + 'px';
  redraw();
}
function bind(cv){
  cv.addEventListener('wheel', ev => {
    ev.preventDefault();
    const r = cv.getBoundingClientRect();
    const padL = 64, padR = cv === priceCv ? 14 : 48;
    const x = ev.clientX - r.left;
    const frac = Math.max(0, Math.min(1, (x - padL) / (cv.clientWidth - padL - padR)));
    const anchor = view.t0 + frac * (view.t1 - view.t0);
    const f = ev.deltaY > 0 ? 1.25 : 0.8;
    let span = (view.t1 - view.t0) * f;
    const minSpan = Math.max(60e3, 30 * STEP);
    const maxSpan = full.t1 - full.t0;
    span = Math.max(minSpan, Math.min(maxSpan, span));
    view.t0 = anchor - frac * span; view.t1 = view.t0 + span;
    if (view.t0 < full.t0) { view.t0 = full.t0; view.t1 = Math.min(full.t1, view.t0 + span); }
    if (view.t1 > full.t1) { view.t1 = full.t1; view.t0 = Math.max(full.t0, view.t1 - span); }
    redraw();
  }, { passive: false });
  let drag = null;
  cv.addEventListener('pointerdown', ev => { drag = { x: ev.clientX, t0: view.t0, t1: view.t1 }; cv.setPointerCapture(ev.pointerId); });
  cv.addEventListener('pointermove', ev => {
    if (drag) {
      const dx = ev.clientX - drag.x;
      const span = drag.t1 - drag.t0;
      const dt = -dx / (cv.clientWidth - 64 - (cv === priceCv ? 14 : 48)) * span;
      let t0 = drag.t0 + dt, t1 = drag.t1 + dt;
      if (t0 < full.t0) { t0 = full.t0; t1 = t0 + span; }
      if (t1 > full.t1) { t1 = full.t1; t0 = t1 - span; }
      view.t0 = t0; view.t1 = t1; redraw();
    } else {
      showTip(ev);
    }
  });
  cv.addEventListener('pointerup', ev => { drag = null; });
  cv.addEventListener('pointerleave', () => { tip.style.display = 'none'; mouse = null; redraw(); });
  cv.addEventListener('dblclick', () => { view = { t0: full.t0, t1: full.t1 }; redraw(); });
}
// ---- 表格 ----
const PAGE = 200;
let page = 0;
const pages = Math.max(1, Math.ceil(DATA.fills.length / PAGE));
function renderTable(){
  const tb = document.getElementById('tbody');
  const rows = DATA.fills.slice(page * PAGE, (page + 1) * PAGE);
  tb.innerHTML = rows.map(f => '<tr>' +
    '<td>' + fmtTs(f.ts) + '</td>' +
    '<td>' + f.side + '</td>' +
    '<td>' + (f.pos || '') + '</td>' +
    '<td>' + (ACTION_LABEL[f.kind] || f.kind) + '</td>' +
    '<td>' + (f.reason || '—') + '</td>' +
    '<td>' + (f.level == null ? '' : f.level) + '</td>' +
    '<td>' + f.price.toFixed(4) + '</td>' +
    '<td>' + f.size.toFixed(6) + '</td>' +
    '<td>' + f.fee.toFixed(4) + '</td>' +
    '<td class="cid">' + f.cid + '</td>' +
    '</tr>').join('');
  document.getElementById('pginfo').textContent = '第 ' + (page+1) + ' / ' + pages + ' 页 · 共 ' + DATA.fills.length + ' 笔';
  document.getElementById('prev').disabled = page <= 0;
  document.getElementById('next').disabled = page >= pages - 1;
}
document.getElementById('prev').onclick = () => { if (page > 0) { page--; renderTable(); } };
document.getElementById('next').onclick = () => { if (page < pages - 1) { page++; renderTable(); } };
(function init(){
  let buys = 0, sells = 0, fee = 0;
  for (const f of DATA.fills) { if (f.side === 'buy') buys++; else sells++; fee += f.fee; }
  const cards = [
    ['成交笔数 (fills.csv)', DATA.fills.length + '（买 ' + buys + ' / 卖 ' + sells + '）'],
    ['手续费合计 (Σfills.csv fee)', fee.toFixed(4) + ' USDT'],
    ['K 线 / 成交标记', DATA.candles.length + ' 根 · ' + DATA.fills.length + ' 标记'],
  ];
  document.getElementById('cards').innerHTML = cards.map(c =>
    '<div class="card"><b>' + c[1] + '</b><span>' + c[0] + '</span></div>').join('');
  bind(priceCv); bind(eqCv);
  renderTable(); redraw();
  window.addEventListener('resize', redraw);
})();
</script>
</body>
</html>
"""


def render_html(data: dict) -> str:
    m = data["meta"]
    title = f"{m['strategy']} {m['pair']} 回测图表"
    meta = (
        f"{m['market']} · {m['interval']} · {m['first_label']} ~ {m['last_label']} UTC · "
        f"{len(data['candles'])} 根展示蜡烛 · 指标口径见 report.txt"
    )
    data_json = json.dumps(data, ensure_ascii=False).replace("</", "<\\/")
    return (
        HTML_TEMPLATE.replace("__TITLE__", html.escape(title))
        .replace("__META__", html.escape(meta))
        .replace("__REPORT__", html.escape(data["report"]))
        .replace("__DATA__", data_json)
    )


def main():
    ap = argparse.ArgumentParser(description="ricow 回测成交图表 (自包含 HTML)")
    ap.add_argument("--export-dir", required=True, help="ricow backtest --export-dir 的输出目录")
    ap.add_argument("--db", default="ricow.db", help="本地 K 线库 (默认 ./ricow.db)")
    ap.add_argument("--out", default=None, help="输出 HTML 路径 (默认 <export-dir>/chart.html)")
    ap.add_argument("--log", default=None, help="回测日志路径 (默认 <export-dir>/backtest.log)")
    args = ap.parse_args()
    data = build_data(args.export_dir, args.db, args.log)
    out = args.out or os.path.join(args.export_dir, "chart.html")
    with open(out, "w", encoding="utf-8") as fh:
        fh.write(render_html(data))
    print(f"OK: {out} (candles={len(data['candles'])}, fills={len(data['fills'])}, equity={len(data['equity'])})")


if __name__ == "__main__":
    main()
