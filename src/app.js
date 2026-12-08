'use strict';
// AI Quota Board: popover logic.
// Privacy: no cookies, no keys/tokens, no outbound network calls, zero telemetry.
// All state lives in localStorage on this device.

const T = window.__TAURI__;
const invoke = (cmd, args) => (T ? T.core.invoke(cmd, args) : Promise.resolve(null)).catch(() => null);
const emit = (ev, payload) => T && T.event.emit(ev, payload);
const listen = (ev, cb) => T && T.event.listen(ev, cb);
const $ = (id) => document.getElementById(id);
const clamp = (v, a, b) => Math.min(b, Math.max(a, Number(v) || 0));

const KEY = 'qb.v1';
const MIN = 60e3, HOUR = 60 * MIN;
const R = 34, C = +(2 * Math.PI * R).toFixed(2);

const PROVIDERS = [
  { id: 'gemini', name: 'Gemini', color: '#4f8cff', windowH: 24 },
  { id: 'antigravity', name: 'Antigravity', color: '#a46bff', windowH: 5 },
  { id: 'claude', name: 'Claude', color: '#e0895a', windowH: 5 },
  { id: 'codex', name: 'Codex', color: '#3fc59b', windowH: 5 },
];

// Risk badges describe where the numbers come from and how risky that source is.
const RISK = {
  manual: { label: 'Manual', cls: 'ok', tip: 'Values entered by you. No network access. Lowest risk.' },
  demo: { label: 'Demo', cls: 'demo', tip: 'Simulated, accelerated data for preview only.' },
  'local-log': { label: 'Local log', cls: 'info', tip: 'Fed by your local scripts via POST /quota on 127.0.0.1. No credentials involved.' },
  'unofficial-api': { label: 'Unofficial API', cls: 'risk', tip: 'Opt-in placeholder. Unofficial endpoints may violate provider ToS. Not implemented: no requests are made.' },
  live: { label: 'Live', cls: 'ok', tip: 'Real quota: official `agy usage` CLI (Gemini/Claude pools) + read-only Codex session log. No cookies, no keys.' },
};

// ---------- State ----------
const defaults = () => ({
  settings: { demo: false, unofficial: false, capsule: true, live: false },
  providers: Object.fromEntries(PROVIDERS.map((p) => [p.id, {
    remaining: 100, resetAt: Date.now() + p.windowH * HOUR, mode: 'manual', samples: [], detail: '',
  }])),
});

function load() {
  const d = defaults();
  try {
    const s = JSON.parse(localStorage.getItem(KEY) || 'null');
    if (s && s.providers) {
      d.settings = { ...d.settings, ...s.settings };
      for (const p of PROVIDERS) d.providers[p.id] = { ...d.providers[p.id], ...s.providers[p.id] };
    }
  } catch { /* corrupted storage: fall back to defaults */ }
  for (const r of Object.values(d.providers)) {
    if (!RISK[r.mode] || r.mode === 'demo' || (r.mode === 'unofficial-api' && !d.settings.unofficial) || (r.mode === 'live' && !d.settings.live)) r.mode = 'manual';
    if (!Array.isArray(r.samples)) r.samples = [];
  }
  return d;
}

let state = load();
let demo = null;      // in-memory demo providers, never persisted
let demoTask = null;  // current simulated capsule task
const save = () => localStorage.setItem(KEY, JSON.stringify(state));
const view = (id) => (state.settings.demo && demo ? demo[id] : state.providers[id]);

function addSample(rec, r) {
  const now = Date.now();
  const last = rec.samples.at(-1);
  if (last && r > last.r + 1) rec.samples = []; // quota went up (reset/recalibration): old trend is invalid
  rec.samples.push({ t: now, r });
  rec.samples = rec.samples.filter((s) => now - s.t <= 6 * HOUR).slice(-300);
}

// ---------- Math / formatting ----------
// Linear regression of remaining% over time. Returns consumption in %/hour, or null.
function burnRate(samples) {
  const now = Date.now();
  const s = samples.filter((x) => now - x.t <= 6 * HOUR);
  if (s.length < 2 || s.at(-1).t - s[0].t < MIN) return null;
  let mx = 0, my = 0;
  for (const p of s) { mx += p.t; my += p.r; }
  mx /= s.length; my /= s.length;
  let num = 0, den = 0;
  for (const p of s) { num += (p.t - mx) * (p.r - my); den += (p.t - mx) ** 2; }
  return den ? -(num / den) * HOUR : null;
}

function fmtDur(ms) {
  const s = Math.floor(Math.max(0, ms) / 1000);
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${m}m`;
  if (m) return `${m}m ${sec}s`;
  return `${sec}s`;
}
const ago = (t) => (Date.now() - t < MIN ? 'just now' : `${fmtDur(Date.now() - t).split(' ')[0]} ago`);
const toLocalInput = (ms) => new Date(ms - new Date(ms).getTimezoneOffset() * MIN).toISOString().slice(0, 16);

function etaText(v, mode) {
  const rate = burnRate(v.samples || []);
  if (rate == null) return { text: mode === 'manual' ? 'Burn rate: calibrate again later for an ETA' : 'Burn rate: collecting samples...', cls: '' };
  if (rate < 0.1) return { text: 'Burn ~0%/h · idle', cls: 'ok' };
  const emptyAt = v.samples.at(-1).t + (v.remaining / rate) * HOUR;
  const rs = `Burn ${rate.toFixed(1)}%/h`;
  if (v.resetAt && emptyAt >= v.resetAt) return { text: `${rs} · lasts until reset`, cls: 'ok' };
  const left = emptyAt - Date.now();
  return { text: left > 0 ? `${rs} · empty in ~${fmtDur(left)}` : `${rs} · likely exhausted`, cls: 'warn' };
}

// ---------- Cards ----------
const cards = {};

function buildCards() {
  const root = $('cards');
  for (const p of PROVIDERS) {
    const el = document.createElement('article');
    el.className = 'card';
    el.innerHTML = `
      <div class="ring-wrap">
        <svg class="ring" viewBox="0 0 80 80">
          <circle class="track" cx="40" cy="40" r="${R}"/>
          <circle class="bar" cx="40" cy="40" r="${R}" stroke-dasharray="${C}" stroke-dashoffset="${C}"/>
        </svg>
        <div class="pct">--</div>
      </div>
      <div class="info">
        <div class="row"><span class="name"><i class="swatch"></i>${p.name}</span><span class="badge"></span></div>
        <div class="meta reset"></div>
        <div class="meta eta"></div>
        <div class="row"><span class="meta small sub"></span><button class="btn small calib" type="button">Calibrate</button></div>
      </div>
      <form class="calib-form hidden">
        <label>Remaining %<input name="remaining" type="number" min="0" max="100" step="0.1" required></label>
        <label>Reset at<input name="resetAt" type="datetime-local"></label>
        <label class="wide">Data source
          <select name="mode">
            <option value="manual">Manual (you enter values)</option>
            <option value="local-log">Local log (POST /quota from local scripts)</option>
            <option value="unofficial-api">Unofficial API (opt-in, placeholder)</option>
          </select>
        </label>
        <div class="wide form-actions">
          <button type="button" class="btn ghost cancel">Cancel</button>
          <button type="submit" class="btn">Save</button>
        </div>
      </form>`;
    root.appendChild(el);
    const q = (s) => el.querySelector(s);
    const c = { el, bar: q('.bar'), pct: q('.pct'), badge: q('.badge'), reset: q('.reset'), eta: q('.eta'), sub: q('.sub'), btn: q('.calib'), form: q('.calib-form') };
    q('.swatch').style.background = p.color;
    c.btn.onclick = () => openForm(p.id);
    q('.cancel').onclick = () => c.form.classList.add('hidden');
    c.form.onsubmit = (e) => { e.preventDefault(); saveForm(p.id); };
    cards[p.id] = c;
  }
}

function openForm(id) {
  const c = cards[id], rec = state.providers[id], f = c.form.elements;
  f.remaining.value = Math.round(rec.remaining * 10) / 10;
  f.resetAt.value = rec.resetAt ? toLocalInput(rec.resetAt) : '';
  f.mode.querySelector('[value="unofficial-api"]').disabled = !state.settings.unofficial;
  f.mode.value = rec.mode;
  c.form.classList.toggle('hidden');
}

function saveForm(id) {
  const c = cards[id], f = c.form.elements, rec = state.providers[id];
  const rem = parseFloat(f.remaining.value);
  if (!Number.isFinite(rem)) return;
  rec.remaining = clamp(rem, 0, 100);
  const ts = f.resetAt.value ? new Date(f.resetAt.value).getTime() : NaN;
  rec.resetAt = Number.isFinite(ts) ? ts : null;
  let mode = f.mode.value;
  if (!RISK[mode] || mode === 'demo' || (mode === 'unofficial-api' && !state.settings.unofficial)) mode = 'manual';
  rec.mode = mode;
  addSample(rec, rec.remaining);
  save();
  c.form.classList.add('hidden');
  update(id);
}

function update(id) {
  const v = view(id), c = cards[id];
  const pct = clamp(v.remaining, 0, 100);
  c.bar.style.strokeDashoffset = String(C * (1 - pct / 100));
  c.bar.style.stroke = pct > 50 ? 'var(--ok)' : pct > 20 ? 'var(--warn)' : 'var(--bad)';
  c.pct.textContent = `${Math.round(pct)}%`;

  const mode = state.settings.demo ? 'demo' : v.mode;
  const risk = RISK[mode];
  c.badge.textContent = risk.label;
  c.badge.className = `badge ${risk.cls}`;
  c.badge.title = risk.tip;

  const left = v.resetAt ? v.resetAt - Date.now() : null;
  c.reset.textContent = left == null ? 'Reset time unknown' : left > 0 ? `Resets in ${fmtDur(left)}` : 'Reset time passed · recalibrate';
  const e = etaText(v, mode);
  c.eta.textContent = e.text;
  c.eta.className = `meta eta ${e.cls}`;
  const last = v.samples.at(-1);
  c.sub.textContent = v.detail ? `${v.detail} · ${last ? ago(last.t) : ''}` : last ? `Updated ${ago(last.t)}` : 'Never calibrated';
  c.sub.title = c.sub.textContent;
  c.btn.disabled = state.settings.demo;
  c.btn.title = state.settings.demo ? 'Turn off demo mode to calibrate' : 'Edit remaining % and reset time';
}
const updateAll = () => PROVIDERS.forEach((p) => update(p.id));

// ---------- Demo mode (simulated, accelerated) ----------
function seedDemo() {
  const now = Date.now();
  demo = {};
  for (const p of PROVIDERS) {
    const rate = 0.2 + Math.random() * 1.8; // %/minute
    const remaining = 25 + Math.random() * 70;
    const samples = [];
    for (let k = 12; k >= 1; k--) samples.push({ t: now - k * 30e3, r: Math.min(100, remaining + (rate * k) / 2 + (Math.random() - 0.5) * 0.3) });
    samples.push({ t: now, r: remaining });
    demo[p.id] = { remaining, resetAt: now + (15 + Math.random() * 75) * MIN, mode: 'demo', samples, rate };
  }
}

function demoTick() { // runs every 2s
  const now = Date.now();
  for (const p of PROVIDERS) {
    const d = demo[p.id];
    if (now >= d.resetAt || d.remaining <= 0) {
      Object.assign(d, { remaining: 100, resetAt: now + (20 + Math.random() * 70) * MIN, samples: [], rate: 0.2 + Math.random() * 1.8 });
    }
    d.remaining = Math.max(0, d.remaining - (d.rate / 30) * (0.4 + Math.random() * 1.2));
    d.samples.push({ t: now, r: d.remaining });
    if (d.samples.length > 300) d.samples.shift();
  }
}

const DEMO_TASKS = [
  { source: 'claude', title: 'Refactor auth module' },
  { source: 'codex', title: 'Write unit tests for parser' },
  { source: 'antigravity', title: 'Build landing page' },
  { source: 'gemini', title: 'Summarize PR #42' },
];

function demoTaskTick() {
  if (!demoTask) {
    const t = DEMO_TASKS[Math.floor(Math.random() * DEMO_TASKS.length)];
    demoTask = { ...t, status: 'running', progress: 0, waitAt: Math.random() < 0.6 ? 35 + Math.random() * 35 : -1, hold: 0 };
  }
  const t = demoTask;
  if (t.status === 'running') {
    t.progress = Math.min(100, t.progress + 4 + Math.random() * 8);
    if (t.waitAt > 0 && t.progress >= t.waitAt) { t.status = 'waiting_approval'; t.hold = 4; t.waitAt = -1; }
    else if (t.progress >= 100) { t.status = 'completed'; t.hold = 4; }
  } else if (t.status === 'waiting_approval') {
    if (--t.hold <= 0) t.status = 'running';
  } else if (--t.hold <= 0) { demoTask = null; return; }
  emit('task-update', { source: t.source, title: t.title, status: t.status, progress: Math.round(t.progress), ts: Date.now(), demo: true });
}

function setDemo(on) {
  state.settings.demo = on;
  save();
  if (on) { seedDemo(); if (state.settings.capsule) invoke('show_capsule'); }
  else { demo = null; demoTask = null; emit('task-clear', { demo: true }); }
  Object.values(cards).forEach((c) => c.form.classList.add('hidden'));
  updateAll();
}

// ---------- Settings / header ----------
function syncSettingsUI() {
  $('demoToggle').checked = state.settings.demo;
  $('optUnofficial').checked = state.settings.unofficial;
  $('optCapsule').checked = state.settings.capsule;
  $('optLive').checked = state.settings.live;
}

function bindUI() {
  let pinned = false, armed = 0;
  $('settingsBtn').onclick = () => $('settings').classList.toggle('hidden');
  $('closeBtn').onclick = () => invoke('hide_main');
  $('pinBtn').onclick = () => {
    pinned = !pinned;
    $('pinBtn').classList.toggle('active', pinned);
    invoke('set_pinned', { pinned });
  };
  $('demoToggle').onchange = (e) => setDemo(e.target.checked);
  $('optCapsule').onchange = (e) => {
    state.settings.capsule = e.target.checked;
    save();
    if (!e.target.checked) invoke('hide_capsule');
  };
  $('optLive').onchange = (e) => setLive(e.target.checked);
  $('optUnofficial').onchange = (e) => {
    state.settings.unofficial = e.target.checked;
    if (!e.target.checked) for (const r of Object.values(state.providers)) if (r.mode === 'unofficial-api') r.mode = 'manual';
    save();
    updateAll();
  };
  $('resetAll').onclick = (e) => {
    if (Date.now() - armed < 3000) {
      localStorage.removeItem(KEY);
      state = defaults();
      demo = null; demoTask = null;
      emit('task-clear', { demo: true });
      syncSettingsUI();
      updateAll();
      e.target.textContent = 'Reset local data';
      armed = 0;
    } else {
      armed = Date.now();
      e.target.textContent = 'Click again to confirm';
      setTimeout(() => { e.target.textContent = 'Reset local data'; }, 3000);
    }
  };
  document.addEventListener('keydown', (e) => { if (e.key === 'Escape') invoke('hide_main'); });

  invoke('hook_status').then((s) => {
    if (!s) return;
    $('hookAddr').textContent = s.address;
    $('hookState').className = `dot ${s.listening ? 'on' : 'off'}`;
    $('hookState').title = s.listening ? 'Listening' : 'Port unavailable (in use?)';
  });
}

// Local scripts can feed providers set to "Local log" via POST /quota.
listen('quota-update', ({ payload: q }) => {
  const rec = state.providers[q.provider];
  if (!rec || rec.mode !== 'local-log') return;
  rec.remaining = clamp(q.remaining, 0, 100);
  if (q.resetAt) rec.resetAt = q.resetAt;
  addSample(rec, rec.remaining);
  save();
  update(q.provider);
});

// ---------- Live quota (opt-in) ----------
// Backend runs official `agy usage` + reads the Codex session log locally,
// then emits `live-quota`. Off by default; nothing runs until enabled.
let liveTimer = null;
function fetchLive() { invoke('fetch_quota'); }
function setLive(on) {
  state.settings.live = on;
  if (!on) for (const r of Object.values(state.providers)) if (r.mode === 'live') r.mode = 'manual';
  save();
  syncSettingsUI();
  clearInterval(liveTimer);
  if (on) { fetchLive(); liveTimer = setInterval(fetchLive, 5 * MIN); }
  updateAll();
}
listen('live-quota', ({ payload }) => {
  if (!state.settings.live) return;
  for (const [id, q] of Object.entries(payload.providers || {})) {
    const rec = state.providers[id];
    if (!rec) continue;
    rec.remaining = clamp(q.remaining, 0, 100);
    const reset = q.resetAtMs || (q.resetAt ? Date.parse(q.resetAt) : NaN);
    rec.resetAt = Number.isFinite(reset) && reset > 0 ? reset : null;
    rec.mode = 'live';
    rec.detail = q.detail || q.source || '';
    addSample(rec, rec.remaining);
  }
  for (const [id, err] of Object.entries(payload.errors || {})) {
    const rec = state.providers[id];
    if (rec && rec.mode !== 'live') rec.detail = `Live failed: ${err}`;
  }
  save();
  updateAll();
});

// ---------- Boot ----------
buildCards();
syncSettingsUI();
bindUI();
if (state.settings.demo) setDemo(true);
invoke('launch_flags').then((f) => { if (f && f.live && !state.settings.live) setLive(true); });
if (state.settings.live) { fetchLive(); liveTimer = setInterval(fetchLive, 5 * MIN); }
updateAll();

let tickN = 0;
setInterval(() => {
  tickN++;
  if (state.settings.demo && demo && tickN % 2 === 0) { demoTick(); demoTaskTick(); }
  updateAll();
}, 1000);
