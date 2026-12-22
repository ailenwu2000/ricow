/* ricow 交易机器人 —— 币安合约网格交易机器人页风格 (数据全部来自本地接口) */
(function () {
  'use strict';

  const TOKEN = new URLSearchParams(location.search).get('token') || '';
  const IV_LABEL = { '1m': '1分钟', '5m': '5分钟', '15m': '15分钟', '1h': '1小时', '4h': '4小时', '1d': '1天' };
  const $ = (id) => document.getElementById(id);
  const esc = (s) => String(s == null ? '' : s).replace(/[&<>"']/g, (ch) =>
    ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[ch]));

  const S = {
    data: null,
    view: 'create',
    pair: '',
    interval: '',
    rec: 'running',
    mode: 'dry_run',
    strategyId: '',
    klines: [],
  };
  let builtFor = null;

  // ---------- 小工具 ----------
  const num = (v) => { const x = Number(v); return Number.isFinite(x) ? x : null; };
  const nf = (x, d) => x.toLocaleString('en-US', { minimumFractionDigits: d, maximumFractionDigits: d });

  function fmtPrice(v) {
    const x = num(v);
    if (x == null) return '—';
    const a = Math.abs(x);
    if (a >= 1000) return nf(x, 1);
    if (a >= 100) return nf(x, 2);
    if (a >= 1) return nf(x, 3);
    if (a >= 0.01) return nf(x, 4);
    return nf(x, 6);
  }
  function fmtAmt(v, d) { const x = num(v); return x == null ? '—' : nf(x, d == null ? 2 : d); }
  function fmtSigned(v, d) {
    const x = num(v);
    if (x == null) return '—';
    return (x >= 0 ? '+' : '') + nf(x, d == null ? 2 : d);
  }
  function shortVol(v) {
    const x = num(v);
    if (x == null) return '—';
    const a = Math.abs(x);
    if (a >= 1e9) return (x / 1e9).toFixed(2) + 'B';
    if (a >= 1e6) return (x / 1e6).toFixed(2) + 'M';
    if (a >= 1e3) return (x / 1e3).toFixed(2) + 'K';
    return x.toFixed(2);
  }
  function fmtDuration(sec) {
    const x = num(sec);
    if (x == null) return '—';
    let s = Math.max(0, Math.floor(x));
    const h = Math.floor(s / 3600); s -= h * 3600;
    const m = Math.floor(s / 60); s -= m * 60;
    return String(h).padStart(2, '0') + ':' + String(m).padStart(2, '0') + ':' + String(s).padStart(2, '0');
  }
  function modeLabel(m) {
    if (m === 'live') return '实盘';
    if (m === 'demo') return 'Demo 测试网';
    if (m === 'dry_run') return 'Dry Run';
    return m ? String(m) : '—';
  }
  function fmtTs(ms) {
    const x = num(ms);
    if (x == null) return '—';
    const d = new Date(x);
    return d.toISOString().slice(5, 19).replace('T', ' ');
  }
  function fmtIso(s) {
    if (!s) return '—';
    const t = String(s).replace('T', ' ');
    return t.length >= 16 ? t.slice(0, 16) : t;
  }
  function truncate(s, n) { s = String(s || ''); return s.length > n ? s.slice(0, n) + '…' : s; }

  function api(path, extra) {
    const u = new URL(path, location.origin);
    u.searchParams.set('token', TOKEN);
    Object.entries(extra || {}).forEach(([k, v]) => u.searchParams.set(k, v));
    return fetch(u.toString()).then((r) => {
      if (!r.ok) throw new Error('HTTP ' + r.status);
      return r.json();
    });
  }
  function post(path, body) {
    const u = new URL(path, location.origin);
    u.searchParams.set('token', TOKEN);
    return fetch(u.toString(), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body || {}),
    }).then((r) => r.json());
  }
  function toast(msg, bad) {
    const el = document.createElement('div');
    el.className = 'toast-item' + (bad ? ' bad' : '');
    el.textContent = msg;
    $('toast').appendChild(el);
    setTimeout(() => el.remove(), 3600);
  }
  function confirmModal(title, text, onOk, danger) {
    const root = $('modal-root');
    root.innerHTML = '<div class="modal-mask"><div class="modal" role="dialog" aria-modal="true">' +
      '<h3>' + esc(title) + '</h3><p>' + esc(text) + '</p>' +
      '<div class="modal-actions"><button type="button" class="cancel">取消</button>' +
      '<button type="button" class="primary' + (danger ? ' danger' : '') + '">确认</button></div></div></div>';
    const close = () => { root.innerHTML = ''; };
    root.querySelector('.cancel').onclick = close;
    root.querySelector('.modal-mask').onclick = (e) => { if (e.target.classList.contains('modal-mask')) close(); };
    root.querySelector('.primary').onclick = () => { close(); onOk(); };
  }

  // ---------- 策略清单/表单 ----------
  function curStrategy() {
    const list = (S.data && S.data.strategies) || [];
    return list.find((s) => s.id === S.strategyId) || list[0] || null;
  }
  function strategyName(id) {
    const s = ((S.data && S.data.strategies) || []).find((x) => x.id === id);
    return s ? s.name : (id || '策略');
  }

  function fieldHtml(p) {
    const key = esc(p.key);
    const label = esc(p.name) + (p.required ? ' <span class="req">*</span>' : '');
    const hint = p.desc ? '<div class="hint">' + esc(p.desc) + '</div>' : '';
    if (p.type === 'bool') {
      return '<div class="field field-inline"><div><div class="field-top"><span>' + label + '</span></div>' + hint + '</div>' +
        '<label class="switch"><input type="checkbox" data-key="' + key + '"' + (p.default === true ? ' checked' : '') + '>' +
        '<span class="track"></span></label></div>';
    }
    let ctrl = '';
    const def = p.default == null ? '' : String(p.default);
    if (p.type === 'enum') {
      const opts = p.options || [];
      ctrl = '<select id="f-' + key + '" data-key="' + key + '">' +
        opts.map((o) => '<option value="' + esc(o) + '"' + (o === def ? ' selected' : '') + '>' + esc(o) + '</option>').join('') +
        '</select>';
    } else if (p.type === 'f64' || p.type === 'i64') {
      ctrl = '<input id="f-' + key + '" type="number" step="' + (p.type === 'f64' ? 'any' : '1') + '" data-key="' + key +
        '" value="' + esc(def) + '">';
    } else {
      ctrl = '<input id="f-' + key + '" type="text" data-key="' + key + '" value="' + esc(def) + '" autocomplete="off">';
    }
    return '<div class="field"><label for="f-' + key + '"><span>' + label + '</span></label>' + ctrl + hint + '</div>';
  }

  function buildForm() {
    const st = curStrategy();
    const form = $('create-form');
    if (!st) {
      form.innerHTML = '';
      $('form-strategy-name').textContent = '—';
      $('form-summary').textContent = '没有可用的内置策略';
      return;
    }
    $('form-strategy-name').textContent = st.name;
    $('form-summary').textContent = st.summary || '';
    const order = [];
    const byGroup = new Map();
    (st.params || []).forEach((p) => {
      const g = p.group || '参数';
      if (!byGroup.has(g)) { byGroup.set(g, []); order.push(g); }
      byGroup.get(g).push(p);
    });
    form.innerHTML = order.map((g) =>
      '<div class="fgroup"><div class="fgroup-title">' + esc(g) + '</div>' +
      byGroup.get(g).map(fieldHtml).join('') + '</div>'
    ).join('');
  }

  function collectParams() {
    const out = {};
    document.querySelectorAll('#create-form [data-key]').forEach((el) => {
      out[el.dataset.key] = el.type === 'checkbox' ? el.checked : el.value;
    });
    return out;
  }

  function syncBots() {
    const list = (S.data && S.data.strategies) || [];
    $('sb-bots').innerHTML = list.map((s) =>
      '<button type="button" class="sb-bot' + (s.id === S.strategyId ? ' active' : '') + '" data-bot="' + esc(s.id) + '">' +
      '<svg class="ic sb-bot-ic"><use href="#i-grid"/></svg>' +
      '<span class="sb-bot-txt"><b>' + esc(s.name) + '</b><small>' + esc(truncate(s.summary || '', 24)) + '</small></span></button>'
    ).join('');
  }

  // ---------- 行情条 / 周期 ----------
  function syncPairs() {
    const ps = (S.data && S.data.pairs) || [];
    const sel = $('sym-pair');
    const sig = ps.map((p) => p.pair + '@' + p.market).join(',');
    if (sel.dataset.sig !== sig) {
      sel.dataset.sig = sig;
      sel.innerHTML = ps.length
        ? ps.map((p) => '<option value="' + esc(p.pair) + '">' + esc(p.pair) + '</option>').join('')
        : '<option value="">无本地 K 线</option>';
      if (!ps.some((p) => p.pair === S.pair)) S.pair = ps.length ? ps[0].pair : '';
    }
    if (S.pair) sel.value = S.pair;
    const hit = ps.find((p) => p.pair === S.pair);
    const ivs = (hit && hit.intervals) || [];
    if (!ivs.includes(S.interval)) S.interval = ivs.includes('1h') ? '1h' : (ivs[0] || '1h');
    const box = $('chart-ivs');
    const isig = ivs.join(',');
    if (box.dataset.sig !== isig) {
      box.dataset.sig = isig;
      box.innerHTML = ivs.map((iv) =>
        '<button type="button" data-iv="' + esc(iv) + '" class="' + (iv === S.interval ? 'on' : '') + '">' +
        esc(IV_LABEL[iv] || iv) + '</button>').join('');
    } else {
      box.querySelectorAll('button').forEach((b) => b.classList.toggle('on', b.dataset.iv === S.interval));
    }
    renderSym(hit);
  }

  function renderSym(p) {
    if (!p) {
      ['sym-last', 'sym-chg', 'sym-high', 'sym-low', 'sym-vol', 'sym-time'].forEach((id) => { $(id).textContent = '—'; });
      $('sym-chg').className = 'sym-chg';
      return;
    }
    const chg = num(p.change) || 0;
    $('sym-last').textContent = fmtPrice(p.last);
    $('sym-chg').textContent = (chg >= 0 ? '+' : '') + chg.toFixed(2) + '%';
    $('sym-chg').className = 'sym-chg ' + (chg >= 0 ? 'up' : 'down');
    $('sym-high').textContent = fmtPrice(p.high);
    $('sym-low').textContent = fmtPrice(p.low);
    $('sym-vol').textContent = shortVol(p.volume);
    $('sym-time').textContent = p.time ? String(p.time).slice(5, 16) : '—';
  }

  // ---------- 图表 ----------
  function loadChart() {
    if (!S.pair) { S.klines = []; drawChart(); return; }
    api('/api/klines', { pair: S.pair, interval: S.interval, limit: 160 })
      .then((r) => { S.klines = r.klines || []; drawChart(); })
      .catch(() => { S.klines = []; drawChart(); });
  }

  function drawChart() {
    const cv = $('chart');
    const wrap = cv.parentElement;
    const W = wrap.clientWidth || 600;
    const H = wrap.clientHeight || 360;
    const dpr = window.devicePixelRatio || 1;
    cv.width = Math.round(W * dpr);
    cv.height = Math.round(H * dpr);
    const c = cv.getContext('2d');
    c.setTransform(dpr, 0, 0, dpr, 0, 0);
    c.clearRect(0, 0, W, H);
    const kl = S.klines || [];
    const empty = $('chart-empty');
    if (!kl.length) {
      empty.hidden = false;
      empty.textContent = S.pair
        ? ('本地 K 线库暂无 ' + S.pair + ' 的 ' + (IV_LABEL[S.interval] || S.interval) + ' 数据')
        : '本地 K 线库暂无数据';
      $('chart-legend').innerHTML = '';
      return;
    }
    empty.hidden = true;

    const padL = 8, padR = 62, padT = 14, padB = 22, gap = 8;
    const volH = Math.max(44, Math.round((H - padT - padB) * 0.18));
    const plotW = W - padL - padR;
    const plotH = H - padT - padB - volH - gap;
    const hi = Math.max.apply(null, kl.map((k) => +k.h));
    const lo = Math.min.apply(null, kl.map((k) => +k.l));
    const span = (hi - lo) || (hi * 0.02) || 1;
    const top = hi + span * 0.08;
    const bot = lo - span * 0.08;
    const y = (p) => padT + plotH * (top - p) / (top - bot);
    const n = kl.length;
    const bw = plotW / n;
    const maxVol = Math.max.apply(null, kl.map((k) => +k.v)) || 1;
    const baseY = H - padB;

    c.font = '10px -apple-system, "Segoe UI", Arial, sans-serif';
    c.textBaseline = 'middle';
    c.textAlign = 'left';
    for (let i = 0; i <= 4; i++) {
      const yy = Math.round(padT + plotH * i / 4) + 0.5;
      c.strokeStyle = '#232830';
      c.lineWidth = 1;
      c.beginPath(); c.moveTo(padL, yy); c.lineTo(W - padR, yy); c.stroke();
      c.fillStyle = '#5e6673';
      c.fillText(fmtPrice(top - (top - bot) * i / 4), W - padR + 6, yy);
    }
    c.strokeStyle = '#232830';
    c.beginPath(); c.moveTo(padL, baseY - volH - gap / 2 + 0.5); c.lineTo(W - padR, baseY - volH - gap / 2 + 0.5); c.stroke();

    for (let i = 0; i < n; i++) {
      const k = kl[i];
      const o = +k.o, h = +k.h, l = +k.l, cl = +k.c, v = +k.v;
      const up = cl >= o;
      const col = up ? '#0ecb81' : '#f6465d';
      const x = padL + i * bw + bw / 2;
      c.strokeStyle = col; c.fillStyle = col; c.lineWidth = 1;
      c.beginPath();
      c.moveTo(Math.round(x) + 0.5, y(h));
      c.lineTo(Math.round(x) + 0.5, y(l));
      c.stroke();
      const bwid = Math.max(1, Math.min(bw * 0.68, 12));
      const y1 = y(Math.max(o, cl)), y2 = y(Math.min(o, cl));
      c.fillRect(x - bwid / 2, y1, bwid, Math.max(1, y2 - y1));
      c.globalAlpha = 0.5;
      const vh = volH * v / maxVol;
      c.fillRect(x - bwid / 2, baseY - vh, bwid, vh);
      c.globalAlpha = 1;
    }

    const mas = [[7, '#f0b90b'], [25, '#d46bff'], [99, '#5c7cfa']];
    mas.forEach(([p, col]) => {
      if (n < p) return;
      c.strokeStyle = col; c.lineWidth = 1.2; c.beginPath();
      let sum = 0;
      for (let i = 0; i < n; i++) {
        sum += +kl[i].c;
        if (i >= p) sum -= +kl[i - p].c;
        if (i >= p - 1) {
          const x = padL + i * bw + bw / 2;
          const yy = y(sum / p);
          if (i === p - 1) c.moveTo(x, yy); else c.lineTo(x, yy);
        }
      }
      c.stroke();
    });

    c.fillStyle = '#5e6673';
    c.textBaseline = 'top';
    c.textAlign = 'center';
    for (let i = 0; i <= 3; i++) {
      const idx = Math.min(n - 1, Math.round((n - 1) * i / 3));
      const d = new Date(+kl[idx].t);
      const lab = (d.getUTCMonth() + 1) + '/' + d.getUTCDate() + ' ' +
        String(d.getUTCHours()).padStart(2, '0') + ':' + String(d.getUTCMinutes()).padStart(2, '0');
      const xx = Math.min(Math.max(padL + idx * bw + bw / 2, 36), W - padR - 32);
      c.fillText(lab, xx, baseY + 6);
    }
    renderLegend(kl);
  }

  function renderLegend(kl) {
    const k = kl[kl.length - 1];
    const o = +k.o, h = +k.h, l = +k.l, c0 = +k.c;
    const chg = o ? (c0 - o) / o * 100 : 0;
    const amp = o ? (h - l) / o * 100 : 0;
    const d = new Date(+k.t);
    const ds = d.getUTCFullYear() + '/' + (d.getUTCMonth() + 1) + '/' + d.getUTCDate();
    const ma = (p) => {
      if (kl.length < p) return null;
      let s = 0;
      for (let i = kl.length - p; i < kl.length; i++) s += +kl[i].c;
      return s / p;
    };
    const m7 = ma(7), m25 = ma(25), m99 = ma(99);
    let html = '<span class="lg-date">' + esc(ds) + '</span>' +
      '<span>开 <b>' + fmtPrice(o) + '</b></span>' +
      '<span>高 <b>' + fmtPrice(h) + '</b></span>' +
      '<span>低 <b>' + fmtPrice(l) + '</b></span>' +
      '<span>收 <b class="' + (c0 >= o ? 'up' : 'down') + '">' + fmtPrice(c0) + '</b></span>' +
      '<span>涨跌幅 <b class="' + (chg >= 0 ? 'up' : 'down') + '">' + (chg >= 0 ? '+' : '') + chg.toFixed(2) + '%</b></span>' +
      '<span>振幅 <b>' + amp.toFixed(2) + '%</b></span>';
    if (m7 != null) html += '<span>MA(7) <b style="color:#f0b90b">' + fmtPrice(m7) + '</b></span>';
    if (m25 != null) html += '<span>MA(25) <b style="color:#d46bff">' + fmtPrice(m25) + '</b></span>';
    if (m99 != null) html += '<span>MA(99) <b style="color:#5c7cfa">' + fmtPrice(m99) + '</b></span>';
    html += '<span>Vol <b>' + shortVol(k.v) + '</b></span>';
    $('chart-legend').innerHTML = html;
  }

  // ---------- 记录列表 ----------
  function runningInsts(d) {
    return (d.instances || []).filter((r) => r.running || (r.has_config && !r.last_exit_at));
  }
  function historyInsts(d) {
    return (d.instances || []).filter((r) => !r.running && r.last_exit_at);
  }
  function recHead(id, sub) {
    return '<div class="rec-name"><b>' + esc(id) + '</b><small>' + esc(sub) + '</small></div>';
  }

  function runningHtml(d) {
    const rows = runningInsts(d);
    if (!rows.length) {
      return '<div class="empty-box"><b>暂无运行中的机器人</b>' +
        '<small>在右侧填好参数，点「创建并启动」即可开始；已保存未启动的配置也会列在这里。</small></div>';
    }
    const online = !!d.daemon_online;
    return rows.map((r) => {
      const running = !!r.running;
      const badge = running
        ? '<span class="badge green"><i></i>运行中</span>'
        : '<span class="badge grey"><i></i>未启动</span>';
      const pnl = r.pnl && r.pnl.net != null
        ? '<span class="' + (num(r.pnl.net) >= 0 ? 'up' : 'down') + '">' + fmtSigned(r.pnl.net) + '</span>'
        : '<span class="muted">—</span>';
      let act = '';
      if (running) {
        act = '<button type="button" class="btn-ghost danger" data-act="stop" data-name="' + esc(r.name) + '"' +
          (online ? '' : ' disabled') + '>停止</button>';
      } else if (r.has_config) {
        act = '<button type="button" class="btn-ghost" data-act="start" data-name="' + esc(r.name) + '"' +
          (online ? '' : ' disabled') + '>启动</button>';
      }
      const sub = strategyName(r.type) + (r.pair ? ' · ' + r.pair : '') + (r.market ? ' · ' + r.market : '');
      return '<div class="rec-row">' + badge + recHead(r.name, sub) +
        '<div class="rec-cell"><label>模式</label><span>' + esc(modeLabel(r.mode)) + '</span></div>' +
        '<div class="rec-cell"><label>运行时长</label><span>' + (running ? fmtDuration(r.uptime_secs) : '—') + '</span></div>' +
        '<div class="rec-cell"><label>净盈亏</label>' + pnl + '</div>' +
        '<div class="rec-act">' + act + '</div></div>';
    }).join('');
  }

  function historyHtml(d) {
    const rows = historyInsts(d);
    if (!rows.length) {
      return '<div class="empty-box"><b>暂无历史记录</b><small>实例停止或退出后会记录在这里。</small></div>';
    }
    return rows.map((r) => {
      const code = r.last_exit == null ? '—' : String(r.last_exit);
      const sub = strategyName(r.type) + (r.pair ? ' · ' + r.pair : '') + ' · 退出码 ' + code;
      const act = r.has_config && d.daemon_online
        ? '<button type="button" class="btn-ghost" data-act="start" data-name="' + esc(r.name) + '">重新启动</button>'
        : '';
      return '<div class="rec-row"><span class="badge grey"><i></i>已停止</span>' + recHead(r.name, sub) +
        '<div class="rec-cell"><label>模式</label><span>' + esc(modeLabel(r.mode)) + '</span></div>' +
        '<div class="rec-cell"><label>退出时间</label><span title="' + esc(r.last_exit_at || '') + '">' + esc(fmtIso(r.last_exit_at)) + '</span></div>' +
        '<div class="rec-cell"><label>原因</label><span title="' + esc(r.last_reason || '') + '">' + esc(r.last_reason || '—') + '</span></div>' +
        '<div class="rec-act">' + act + '</div></div>';
    }).join('');
  }

  function pnlTable(d) {
    const rows = d.pnl || [];
    if (!rows.length) {
      return '<div class="empty-box"><b>暂无盈亏快照</b><small>策略运行后会在本地库记录 pnl_snapshots。</small></div>';
    }
    return '<div class="tbl-wrap"><table class="tbl"><thead><tr>' +
      '<th>时间(UTC)</th><th>策略</th><th>已实现</th><th>手续费</th><th>净盈亏</th><th>成交数</th>' +
      '</tr></thead><tbody>' +
      rows.map((p) => '<tr><td class="muted">' + esc(fmtTs(p.ts)) + '</td><td>' + esc(p.strategy) + '</td>' +
        '<td>' + fmtAmt(p.realized) + '</td><td class="muted">' + fmtAmt(p.fees) + '</td>' +
        '<td class="' + (num(p.net) >= 0 ? 'up' : 'down') + '">' + fmtSigned(p.net) + '</td>' +
        '<td>' + esc(p.trades) + '</td></tr>').join('') +
      '</tbody></table></div>';
  }

  function renderRecords() {
    if (!S.data) return;
    let html;
    if (S.rec === 'pnl') html = pnlTable(S.data);
    else if (S.rec === 'history') html = historyHtml(S.data);
    else html = runningHtml(S.data);
    $('rec-create').innerHTML = html;
    $('rec-my').innerHTML = html;
  }

  function renderMyCards() {
    const d = S.data;
    if (!d) return;
    const inst = d.instances || [];
    const run = inst.filter((r) => r.running).length;
    const hist = historyInsts(d).length;
    let net = 0, has = false;
    inst.forEach((r) => {
      if (r.pnl && r.pnl.net != null && num(r.pnl.net) != null) { net += num(r.pnl.net); has = true; }
    });
    const fills = (d.account && d.account.fills) || 0;
    const cards = [
      ['运行中', run + ' 个', ''],
      ['历史实例', hist + ' 个', ''],
      ['净盈亏（最近快照合计）', has ? fmtSigned(net) : '—', has ? (net >= 0 ? 'up' : 'down') : ''],
      ['最近成交留档', fills + ' 笔', ''],
    ];
    $('my-cards').innerHTML = cards.map(([k, v, c]) =>
      '<div class="my-card"><label>' + esc(k) + '</label><b class="' + c + '">' + esc(v) + '</b></div>').join('');
  }

  function renderFills() {
    const d = S.data;
    if (!d) return;
    const rows = d.fills || [];
    if (!rows.length) {
      $('my-fills').innerHTML = '<div class="tbl-empty">本地暂无成交留档</div>';
      return;
    }
    $('my-fills').innerHTML = '<table class="tbl"><thead><tr>' +
      '<th>时间(UTC)</th><th>策略</th><th>交易对</th><th>方向</th><th>价格</th><th>数量</th><th>手续费</th><th>模式</th>' +
      '</tr></thead><tbody>' +
      rows.slice(0, 30).map((f) => {
        const side = f.side === 'buy' ? '买入' : (f.side === 'sell' ? '卖出' : f.side);
        const cls = f.side === 'buy' ? 'up' : 'down';
        return '<tr><td class="muted">' + esc(fmtTs(f.ts)) + '</td><td>' + esc(f.strategy) + '</td>' +
          '<td>' + esc(f.pair) + '</td><td class="' + cls + '">' + esc(side) + '</td>' +
          '<td>' + fmtPrice(f.price) + '</td><td>' + fmtPrice(f.size) + '</td>' +
          '<td class="muted">' + fmtAmt(f.fee, 4) + '</td><td class="muted">' + esc(modeLabel(f.mode)) + '</td></tr>';
      }).join('') +
      '</tbody></table>';
  }

  function syncTabs() {
    document.querySelectorAll('.rec-tabs button').forEach((b) => b.classList.toggle('on', b.dataset.rec === S.rec));
  }

  // ---------- 视图切换 ----------
  function switchView(v) {
    if (v !== 'create' && v !== 'mybots') return;
    S.view = v;
    $('view-create').classList.toggle('hidden', v !== 'create');
    $('view-mybots').classList.toggle('hidden', v !== 'mybots');
    document.querySelectorAll('.sb-link').forEach((b) => b.classList.toggle('active', b.dataset.view === v));
    if (v === 'create') requestAnimationFrame(drawChart);
  }

  function renderDaemon() {
    const chip = $('daemon-chip');
    const on = !!(S.data && S.data.daemon_online);
    chip.className = 'daemon-chip ' + (on ? 'ok' : 'off');
    chip.innerHTML = '<i></i>' + (on ? 'daemon 在线' : 'daemon 未启动');
    chip.title = on
      ? '本机 daemon 可接收启停指令'
      : '本机 daemon 未启动：可以保存配置，但不能启动/停止实例';
  }

  // ---------- 控制动作 ----------
  function control(body) {
    post('/api/control', body).then((r) => {
      if (r.ok) { toast('已下发指令'); load(); }
      else toast(r.error || '指令失败', true);
    }).catch((e) => toast('指令失败：' + e.message, true));
  }

  function handleAct(act, name) {
    const inst = ((S.data && S.data.instances) || []).find((r) => r.name === name) || {};
    if (act === 'stop') {
      confirmModal('停止机器人', '将向本机 daemon 下发停止指令「' + name + '」。停机只停运行，不平仓。',
        () => control({ cmd: 'stop', name }), true);
    } else if (act === 'start') {
      const mode = inst.mode || 'dry_run';
      confirmModal('启动机器人', '将以 ' + modeLabel(mode) + ' 模式启动「' + name + '」。',
        () => control({ cmd: 'start', name, mode }));
    }
  }

  async function createInstance() {
    const st = curStrategy();
    if (!st) { toast('没有可用的策略清单', true); return; }
    const btn = $('btn-create');
    btn.disabled = true;
    try {
      const r = await post('/api/create', {
        type: st.id,
        name: $('f-name').value.trim(),
        mode: S.mode,
        start: true,
        params: collectParams(),
      });
      if (!r.ok) { toast(r.error || '创建失败', true); return; }
      if (r.started) toast('已创建并启动 ' + r.name);
      else if (r.start_error) toast('已保存配置 ' + r.name + '，但启动失败：' + r.start_error, true);
      else toast('已保存配置 ' + r.name);
      S.rec = 'running';
      syncTabs();
      await load();
    } catch (e) {
      toast('创建失败：' + e.message, true);
    } finally {
      btn.disabled = false;
    }
  }

  // ---------- 数据加载 ----------
  async function load() {
    const d = await api('/api/overview');
    S.data = d;
    const list = d.strategies || [];
    if (!S.strategyId || !list.some((s) => s.id === S.strategyId)) {
      S.strategyId = list.length ? list[0].id : '';
    }
    renderDaemon();
    syncBots();
    if (builtFor !== S.strategyId) { buildForm(); builtFor = S.strategyId; }
    syncPairs();
    renderRecords();
    renderMyCards();
    renderFills();
    document.title = S.pair ? ('ricow · 交易机器人 · ' + S.pair) : 'ricow · 交易机器人';
  }

  // ---------- 事件 ----------
  function onDocClick(ev) {
    const bot = ev.target.closest('[data-bot]');
    if (bot) {
      S.strategyId = bot.dataset.bot;
      buildForm();
      builtFor = S.strategyId;
      syncBots();
      switchView('create');
      return;
    }
    const rec = ev.target.closest('[data-rec]');
    if (rec) { S.rec = rec.dataset.rec; syncTabs(); renderRecords(); return; }
    const iv = ev.target.closest('[data-iv]');
    if (iv) { S.interval = iv.dataset.iv; syncPairs(); loadChart(); return; }
    const act = ev.target.closest('[data-act]');
    if (act) { handleAct(act.dataset.act, act.dataset.name); return; }
  }

  function init() {
    document.querySelectorAll('.sb-link').forEach((b) => b.addEventListener('click', () => switchView(b.dataset.view)));
    $('btn-refresh').addEventListener('click', () => { load().then(loadChart).catch(() => toast('刷新失败', true)); });
    $('sym-pair').addEventListener('change', (e) => { S.pair = e.target.value; syncPairs(); loadChart(); });
    $('mode-seg').addEventListener('click', (e) => {
      const b = e.target.closest('[data-mode]');
      if (!b) return;
      S.mode = b.dataset.mode;
      $('mode-seg').querySelectorAll('button').forEach((x) => x.classList.toggle('on', x === b));
      $('mode-tip').textContent = S.mode === 'demo'
        ? 'Demo：真实调用币安测试网（需 ricow.toml 配置 demo 凭据）。'
        : 'Dry Run：模拟撮合，不触达交易所。';
    });
    $('btn-create').addEventListener('click', createInstance);
    document.addEventListener('click', onDocClick);

    const tick = () => { $('top-clock').textContent = new Date().toLocaleTimeString('zh-CN', { hour12: false }); };
    tick();
    setInterval(tick, 1000);

    let rt = null;
    window.addEventListener('resize', () => { clearTimeout(rt); rt = setTimeout(drawChart, 60); });

    load().then(loadChart).catch((e) => toast(
      e && e.message === 'HTTP 401'
        ? '访问令牌无效：请用启动时打印的完整链接（?token=…）打开'
        : '本地数据接口未响应', true));
    setInterval(() => { load().catch(() => {}); }, 8000);
  }

  init();
})();
