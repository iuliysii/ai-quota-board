'use strict';
// AI Quota Board: popover logic.
// Privacy: no cookies, no provider keys/tokens, no outbound network calls, zero telemetry.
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
// Own properties only: RISK['constructor'] / RISK['toString'] are inherited and
// used to survive load() as a "valid" mode, then render badge text "undefined".
const isRisk = (mode) => typeof mode === 'string' && Object.hasOwn(RISK, mode);

// ---------- State ----------
const defaults = () => ({
  settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
  providers: Object.fromEntries(PROVIDERS.map((p) => [p.id, {
    remaining: 100, resetAt: Date.now() + p.windowH * HOUR, mode: 'manual', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '', stale: false,
  }])),
});

function load() {
  const d = defaults();
  try {
    const s = JSON.parse(localStorage.getItem(KEY) || 'null');
    if (s && s.providers) {
      if (s.settings && typeof s.settings === 'object') {
        for (const k of ['demo', 'unofficial', 'capsule', 'live', 'pinned']) {
          if (typeof s.settings[k] === 'boolean') d.settings[k] = s.settings[k];
        }
      }
      for (const p of PROVIDERS) {
        const sp = s.providers[p.id];
        if (!sp || typeof sp !== 'object') continue;
        const r = d.providers[p.id];
        if (Number.isFinite(sp.remaining)) r.remaining = clamp(sp.remaining, 0, 100);
        r.resetAt = Number.isFinite(sp.resetAt) && sp.resetAt > 0 ? sp.resetAt : null;
        // Must survive restart too: addSample compares it against the next
        // resetAt to detect a quota-window switch and drop stale samples.
        r.sampleResetAt = Number.isFinite(sp.sampleResetAt) && sp.sampleResetAt > 0 ? sp.sampleResetAt : null;
        if (typeof sp.mode === 'string') r.mode = sp.mode;
        if (typeof sp.prevMode === 'string' && isRisk(sp.prevMode) && sp.prevMode !== 'live' && sp.prevMode !== 'demo') r.prevMode = sp.prevMode;
        if (typeof sp.detail === 'string') r.detail = sp.detail;
        r.stale = sp.stale === true;
        r.liveError = ''; // transient, not persisted
        if (Array.isArray(sp.samples)) {
          r.samples = sp.samples.filter((x) => x && Number.isFinite(x.t) && Number.isFinite(x.r)).slice(-300);
        }
      }
    }
  } catch { /* corrupted storage: fall back to defaults */ }
  for (const r of Object.values(d.providers)) {
    if (r.mode === 'live' && !d.settings.live) { r.mode = r.prevMode; r.detail = ''; }
    if (!isRisk(r.mode) || r.mode === 'demo' || (r.mode === 'unofficial-api' && !d.settings.unofficial)) r.mode = 'manual';
    if (r.prevMode === 'unofficial-api' && !d.settings.unofficial) r.prevMode = 'manual';
    if (!d.settings.live) { r.liveError = ''; if (r.detail && r.mode === 'manual') r.detail = ''; }
    if (r.mode !== 'live') r.stale = false;
  }
  return d;
}

let state = load();
let demo = null;      // in-memory demo providers, never persisted
let demoTask = null;  // current simulated capsule task
let livePersisted = !!state.settings.live; // settings.live may be session-only via --live
const save = () => {
  try {
    const disk = {
      settings: { ...state.settings, live: livePersisted },
      providers: Object.fromEntries(Object.entries(state.providers).map(([id, r]) => [id, { ...r, liveError: '' }])),
    };
    localStorage.setItem(KEY, JSON.stringify(disk));
  } catch { /* ignore storage quota errors */ }
};
const view = (id) => (state.settings.demo && demo ? demo[id] : state.providers[id]);

function addSample(rec, r) {
  const now = Date.now();
  const last = rec.samples.at(-1);
  if (last && r > last.r + 1) rec.samples = []; // quota went up (reset/recalibration): old trend is invalid
  // A different reset time means a different quota window (e.g. binding window
  // switched 5h<->weekly), and clearing a previously known reset time to null
  // (e.g. after the prior window expired) likewise starts a fresh trend: the
  // step between windows is not burn rate.
  if (last && rec.sampleResetAt && (!rec.resetAt || Math.abs(rec.resetAt - rec.sampleResetAt) > 120e3)) rec.samples = [];
  rec.sampleResetAt = rec.resetAt || null;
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
const toLocalInput = (ms) => {
  if (!Number.isFinite(ms)) return '';
  const d = new Date(ms - new Date(ms).getTimezoneOffset() * MIN);
  return Number.isNaN(d.getTime()) ? '' : d.toISOString().slice(0, 16);
};

function etaText(v, mode) {
  const now = Date.now();
  const suppressed = { text: mode === 'manual' ? 'Burn rate: calibrate again later for an ETA' : 'Burn rate: collecting samples...', cls: '' };
  if (v.resetAt && v.resetAt <= now) return suppressed;
  const rem = clamp(v.remaining, 0, 100);
  if (rem <= 0) return { text: 'Quota exhausted', cls: 'warn' };
  const s = (v.samples || []).filter((x) => now - x.t <= 6 * HOUR);
  if (s.length && Math.abs(rem - s.at(-1).r) > 1) return suppressed;
  if (s.length >= 2 && now - s.at(-1).t > s.at(-1).t - s[0].t) return suppressed;
  const rate = burnRate(s);
  if (rate == null) return suppressed;
  if (rate < 0.1) return { text: 'Burn ~0%/h · idle', cls: 'ok' };
  const emptyAt = s.at(-1).t + (v.remaining / rate) * HOUR;
  const rs = `Burn ${rate.toFixed(1)}%/h`;
  if (v.resetAt && v.resetAt > now && emptyAt >= v.resetAt) return { text: `${rs} · lasts until reset`, cls: 'ok' };
  const left = emptyAt - now;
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
            <option value="live">Live (agy usage / Codex log)</option>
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
  f.mode.querySelector('[value="live"]').disabled = !state.settings.live;
  f.mode.querySelector('[value="unofficial-api"]').disabled = !state.settings.unofficial;
  f.mode.value = rec.mode;
  if (f.mode.value !== rec.mode) f.mode.value = 'manual';
  c.form.classList.toggle('hidden');
}

function saveForm(id) {
  const c = cards[id], f = c.form.elements, rec = state.providers[id];
  const rem = parseFloat(f.remaining.value);
  if (!Number.isFinite(rem)) return;
  rec.remaining = clamp(rem, 0, 100);
  const ts = f.resetAt.value ? new Date(f.resetAt.value).getTime() : NaN;
  rec.resetAt = Number.isFinite(ts) && ts > 0 ? ts : null;
  let mode = f.mode.value;
  if (!isRisk(mode) || mode === 'demo' || (mode === 'unofficial-api' && !state.settings.unofficial) || (mode === 'live' && !state.settings.live)) mode = 'manual';
  rec.mode = mode;
  rec.stale = false;
  rec.detail = '';
  rec.liveError = '';
  if (mode !== 'live') rec.prevMode = mode;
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
  const liveErr = mode === 'live' && !!v.liveError;
  // Refresh failure leaves the previous numbers on screen, so treat the card
  // as stale even when the backend never marked the payload stale.
  const stale = mode === 'live' && (!!v.stale || liveErr);
  const risk = isRisk(mode) ? RISK[mode] : RISK.manual;
  c.el.classList.toggle('stale', stale);
  c.badge.textContent = liveErr ? 'Live · refresh failed' : stale ? 'Live · stale' : risk.label;
  c.badge.className = `badge ${liveErr ? 'warn' : stale ? 'stale' : risk.cls}`;
  c.badge.title = liveErr ? `Last refresh failed: ${v.liveError}` : risk.tip;

  const left = v.resetAt ? v.resetAt - Date.now() : null;
  c.reset.textContent = left == null ? 'Reset time unknown' : left > 0 ? `Resets in ${fmtDur(left)}` : 'Reset time passed · recalibrate';
  const e = etaText(v, mode);
  c.eta.textContent = e.text;
  c.eta.className = `meta eta ${e.cls}`;
  const last = v.samples.at(-1);
  let sub = v.detail
    ? (last ? `${v.detail} · ${ago(last.t)}` : v.detail)
    : last ? `Updated ${ago(last.t)}` : 'Never calibrated';
  // Prepend so the 380px ellipsis footer cannot hide the failure notice.
  if (liveErr) sub = `Refresh failed · ${sub}`;
  c.sub.textContent = sub;
  c.sub.title = liveErr ? `${sub}\nLast error: ${v.liveError}` : sub;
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
  $('pinBtn').classList.toggle('active', !!state.settings.pinned);
  $('refreshLive').disabled = !state.settings.live || liveFetching;
  if (!state.settings.live) $('liveStatus').textContent = '';
}

function bindUI() {
  let armed = 0, armTimer = null;
  $('settingsBtn').onclick = () => $('settings').classList.toggle('hidden');
  $('closeBtn').onclick = () => invoke('hide_main');
  $('pinBtn').onclick = () => {
    state.settings.pinned = !state.settings.pinned;
    save();
    $('pinBtn').classList.toggle('active', state.settings.pinned);
    invoke('set_pinned', { pinned: state.settings.pinned });
  };
  $('demoToggle').onchange = (e) => setDemo(e.target.checked);
  $('optCapsule').onchange = (e) => {
    state.settings.capsule = e.target.checked;
    save();
    if (e.target.checked) emit('capsule-visibility', { enabled: true });
    else invoke('hide_capsule');
  };
  $('optLive').onchange = (e) => setLive(e.target.checked);
  $('refreshLive').onclick = () => { if (state.settings.live) fetchLive(); };
  $('optUnofficial').onchange = (e) => {
    state.settings.unofficial = e.target.checked;
    if (!e.target.checked) for (const r of Object.values(state.providers)) {
      if (r.mode === 'unofficial-api') r.mode = 'manual';
      if (r.prevMode === 'unofficial-api') r.prevMode = 'manual';
    }
    save();
    updateAll();
  };
  $('resetAll').onclick = (e) => {
    if (Date.now() - armed < 3000) {
      clearTimeout(armTimer);
      clearInterval(liveTimer);
      liveTimer = null;
      clearTimeout(liveTimeout);
      clearTimeout(liveRetry);
      liveRetry = null;
      liveFetching = false;
      liveSession++;
      liveMinGen = Math.max(liveMinGen, liveGen + 1);
      sampledGen = {};
      livePersisted = false;
      invoke('cancel_fetch');
      localStorage.removeItem(KEY);
      state = defaults();
      demo = null; demoTask = null;
      emit('task-clear', { demo: false });
      invoke('set_pinned', { pinned: false });
      Object.values(cards).forEach((c) => c.form.classList.add('hidden'));
      $('liveStatus').textContent = '';
      syncSettingsUI();
      updateAll();
      e.target.textContent = 'Reset local data';
      armed = 0;
    } else {
      armed = Date.now();
      e.target.textContent = 'Click again to confirm';
      clearTimeout(armTimer);
      armTimer = setTimeout(() => { armed = 0; e.target.textContent = 'Reset local data'; }, 3000);
    }
  };
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    const openForms = Object.values(cards).filter((c) => !c.form.classList.contains('hidden'));
    if (openForms.length) {
      openForms.forEach((c) => c.form.classList.add('hidden'));
    } else if (!$('settings').classList.contains('hidden')) {
      $('settings').classList.add('hidden');
    } else {
      invoke('hide_main');
    }
  });

  invoke('hook_status').then((s) => {
    if (!s) return;
    $('hookAddr').textContent = s.address;
    $('hookState').className = `dot ${s.listening ? 'on' : 'off'}`;
    $('hookState').title = s.listening ? 'Listening (token auth required)' : 'Port unavailable (in use?)';
    if (s.tokenFile) $('hookToken').textContent = s.tokenFile;
  });
}

// Local scripts feed providers via POST /quota. An authenticated push is an
// explicit signal, so the card switches to "Local log" rather than the update
// being silently dropped in the default manual mode.
listen('quota-update', ({ payload: q }) => {
  if (!q || !q.provider) return;
  const rec = state.providers[q.provider];
  if (!rec) return;
  if (rec.mode !== 'local-log') { if (rec.mode !== 'live') rec.prevMode = rec.mode; rec.mode = 'local-log'; }
  rec.remaining = clamp(q.remaining, 0, 100);
  if (Number.isFinite(q.resetAt) && q.resetAt > 0) rec.resetAt = q.resetAt;
  // A push without resetAt (the documented {provider, remaining} form) keeps a
  // still-future retained reset, but an already-passed one is stale: dropping
  // it shows "Reset time unknown" instead of "Reset time passed" next to the
  // fresh remaining value.
  else if (rec.resetAt && rec.resetAt <= Date.now()) rec.resetAt = null;
  rec.detail = '';
  rec.liveError = '';
  rec.stale = false;
  addSample(rec, rec.remaining);
  save();
  update(q.provider);
});

// ---------- Live quota (opt-in) ----------
// Backend runs official `agy usage` + reads the Codex session log locally,
// then emits `live-quota`. Off by default; nothing runs until enabled.
let liveTimer = null, liveFetching = false, liveTimeout = null, liveRetry = null;
let liveGen = 0, liveMinGen = 1, liveSession = 0, sampledGen = {};
function fetchLive() {
  if (!state.settings.live) return;
  const session = liveSession;
  clearTimeout(liveRetry);
  liveRetry = null;
  liveFetching = true;
  $('refreshLive').disabled = true;
  $('liveStatus').textContent = 'Refreshing...';
  clearTimeout(liveTimeout);
  liveTimeout = setTimeout(() => {
    liveFetching = false;
    $('refreshLive').disabled = !state.settings.live;
    if (state.settings.live) $('liveStatus').textContent = 'Refresh timed out';
  }, 50000);
  invoke('fetch_quota').then((gen) => {
    if (gen > 0) liveGen = Math.max(liveGen, gen);
    if (session !== liveSession || !state.settings.live) {
      if (gen > 0) liveMinGen = Math.max(liveMinGen, gen + 1);
      return;
    }
    if (gen > 0) {
      clearTimeout(liveRetry);
      liveRetry = null;
    } else if (gen === 0) {
      // Backend already fetching: keep liveFetching/liveTimeout armed.
      if (liveFetching) $('liveStatus').textContent = 'Refresh already in progress...';
    } else {
      // invoke() maps failures to null; no backend fetch started.
      clearTimeout(liveTimeout);
      liveFetching = false;
      $('refreshLive').disabled = !state.settings.live;
      $('liveStatus').textContent = 'Refresh failed';
    }
  });
}
function setLive(on, opts = {}) {
  state.settings.live = on;
  if (opts.persist !== false) livePersisted = on;
  if (on) {
    // Remember each card's own data source so turning Live off restores it
    // instead of flattening every card to manual.
    for (const r of Object.values(state.providers)) {
      if (r.mode !== 'live') { r.prevMode = r.mode; r.mode = 'live'; }
    }
  } else {
    liveSession++;
    liveMinGen = Math.max(liveMinGen, liveGen + 1); // ignore any in-flight result
    invoke('cancel_fetch'); // actually stop the agy subprocess, not just the UI
    for (const r of Object.values(state.providers)) {
      if (r.mode === 'live') {
        // Never restore a mode the user has since opted out of.
        r.mode = r.prevMode && r.prevMode !== 'live' && !(r.prevMode === 'unofficial-api' && !state.settings.unofficial) ? r.prevMode : 'manual';
        r.detail = '';
      }
      r.stale = false;
      r.liveError = '';
      if (r.detail && r.detail.startsWith('Live failed:')) r.detail = '';
    }
    clearTimeout(liveTimeout);
    clearTimeout(liveRetry);
    liveRetry = null;
    liveFetching = false;
  }
  save();
  syncSettingsUI();
  clearInterval(liveTimer);
  liveTimer = null;
  if (on) { fetchLive(); liveTimer = setInterval(fetchLive, 5 * MIN); }
  updateAll();
}
listen('live-quota', ({ payload }) => {
  if (!payload) return;
  if (!state.settings.live) {
    if (payload.gen > 0) {
      liveGen = Math.max(liveGen, payload.gen);
      liveMinGen = Math.max(liveMinGen, payload.gen + 1);
    }
    return;
  }
  if (payload.gen > 0) {
    if (payload.gen < liveMinGen || payload.gen < liveGen) {
      if (payload.partial !== true && liveFetching && liveGen < liveMinGen) {
        clearTimeout(liveRetry);
        liveRetry = setTimeout(() => {
          liveRetry = null;
          if (liveFetching && liveGen < liveMinGen) fetchLive();
        }, 0);
      }
      return;
    }
    liveGen = payload.gen;
  }
  const hasGen = payload.gen > 0;
  for (const [id, q] of Object.entries(payload.providers || {})) {
    const rec = state.providers[id];
    if (!rec || rec.mode !== 'live') continue; // respect per-card data source
    rec.remaining = clamp(q.remaining, 0, 100);
    const reset = q.resetAtMs || (q.resetAt ? Date.parse(q.resetAt) : NaN);
    rec.resetAt = Number.isFinite(reset) && reset > 0 ? reset : null;
    rec.detail = q.detail || q.source || '';
    rec.stale = Boolean(q.stale);
    rec.liveError = '';
    if (!q.stale && (!hasGen || sampledGen[id] !== payload.gen)) {
      addSample(rec, rec.remaining);
      if (hasGen) sampledGen[id] = payload.gen;
    }
  }
  const errEntries = Object.entries(payload.errors || {});
  for (const [id, err] of errEntries) {
    const rec = state.providers[id];
    if (!rec || rec.mode !== 'live') continue;
    rec.liveError = String(err);
    rec.stale = true; // previous numbers may now be outdated
  }
  if (payload.partial !== true) {
    clearTimeout(liveTimeout);
    clearTimeout(liveRetry);
    liveRetry = null;
    liveFetching = false;
    $('refreshLive').disabled = !state.settings.live;
    $('liveStatus').textContent = errEntries.length
      ? `Partial (${errEntries.length} error${errEntries.length > 1 ? 's' : ''})`
      : 'Updated just now';
  }
  save();
  updateAll();
});

// ---------- Boot ----------
buildCards();
syncSettingsUI();
bindUI();
invoke('set_pinned', { pinned: !!state.settings.pinned });
if (state.settings.demo) setDemo(true);
invoke('launch_flags').then((f) => { if (f && f.live && !state.settings.live) setLive(true, { persist: false }); });
if (state.settings.live) { fetchLive(); liveTimer = setInterval(fetchLive, 5 * MIN); }
updateAll();

let tickN = 0;
setInterval(() => {
  tickN++;
  if (state.settings.demo && demo && tickN % 2 === 0) { demoTick(); demoTaskTick(); }
  updateAll();
}, 1000);
