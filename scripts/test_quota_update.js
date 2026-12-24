'use strict';
// Regression test: a POST /quota push without resetAt (the documented example
// in docs/HOOKS_SETUP.md sends only {provider, remaining}) must not keep an
// already-expired reset time on the card — it rendered "Reset time passed ·
// recalibrate" next to fresh data forever. A still-future retained reset is
// kept, and an explicit resetAt always wins.
// Loads src/app.js in a vm with minimal DOM/Tauri stubs and fires the
// quota-update event handler the backend emits.
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const appJs = fs.readFileSync(path.join(__dirname, '..', 'src', 'app.js'), 'utf8');

function makeEl() {
  return {
    style: {},
    classList: { add() {}, toggle() {}, contains: () => true },
    querySelector: () => makeEl(),
    appendChild() {},
    elements: {
      remaining: { value: '' },
      resetAt: { value: '' },
      mode: { value: 'manual', querySelector: () => ({ disabled: false }) },
    },
    textContent: '',
    title: '',
    className: '',
    disabled: false,
    checked: false,
  };
}

// Boots app.js with claude seeded at the given resetAt, fires one quota push,
// and returns the persisted claude record.
function pushQuota(seedResetAt, payload) {
  const store = {
    'qb.v1': JSON.stringify({
      settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
      providers: {
        claude: {
          remaining: 50, resetAt: seedResetAt, mode: 'local-log', prevMode: 'manual',
          samples: [], sampleResetAt: seedResetAt, detail: '', liveError: '',
        },
      },
    }),
  };
  const handlers = {};
  const els = {};
  const sandbox = {
    console,
    setInterval: () => 0,
    clearInterval() {},
    setTimeout,
    clearTimeout,
    localStorage: {
      getItem: (k) => (k in store ? store[k] : null),
      setItem: (k, v) => { store[k] = String(v); },
      removeItem: (k) => { delete store[k]; },
    },
    document: {
      getElementById: (id) => (els[id] ??= makeEl()),
      createElement: () => makeEl(),
      addEventListener() {},
    },
    window: {
      __TAURI__: {
        core: { invoke: () => Promise.resolve(null) },
        event: {
          emit() {},
          listen: (ev, cb) => { handlers[ev] = cb; },
        },
      },
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(appJs, sandbox);
  assert.strictEqual(typeof handlers['quota-update'], 'function', 'quota-update handler registered');
  handlers['quota-update']({ payload });
  return JSON.parse(store['qb.v1']).providers.claude;
}

const now = Date.now();
const past = now - 3600e3;
const future = now + 3600e3;

// Push without resetAt + retained reset already passed -> reset cleared.
let rec = pushQuota(past, { provider: 'claude', remaining: 42, resetAt: null });
assert.strictEqual(rec.remaining, 42);
assert.strictEqual(rec.resetAt, null, `expired retained resetAt must be cleared, got ${rec.resetAt}`);

// Push without resetAt + retained reset still future -> kept (known window).
rec = pushQuota(future, { provider: 'claude', remaining: 42, resetAt: null });
assert.strictEqual(rec.resetAt, future, 'future retained resetAt must be kept');

// Push with explicit resetAt -> always wins over an expired retained one.
rec = pushQuota(past, { provider: 'claude', remaining: 42, resetAt: future });
assert.strictEqual(rec.resetAt, future, 'explicit resetAt must win');


// Regression: revoking the Unofficial API opt-in must also gate prevMode.
// Card in unofficial-api -> Live on (prevMode=unofficial-api) -> opt-in off
// -> Live off used to restore unofficial-api despite the opt-in being off.
function bootWith(seed) {
  const store = { 'qb.v1': JSON.stringify(seed) };
  const handlers = {}; const els = {};
  const sandbox = {
    console, setInterval: () => 0, clearInterval() {}, setTimeout, clearTimeout,
    localStorage: {
      getItem: (k) => (k in store ? store[k] : null),
      setItem: (k, v) => { store[k] = String(v); },
      removeItem: (k) => { delete store[k]; },
    },
    document: {
      getElementById: (id) => (els[id] ??= makeEl()),
      createElement: () => makeEl(), addEventListener() {},
    },
    window: { __TAURI__: { core: { invoke: () => Promise.resolve(null) },
      event: { emit() {}, listen: (ev, cb) => { handlers[ev] = cb; } } } },
  };
  vm.createContext(sandbox);
  vm.runInContext(appJs, sandbox);
  return {
    els,
    handlers,
    read: () => JSON.parse(store['qb.v1']),
    provider: (id) => vm.runInContext(`state.providers.${id}`, sandbox),
    card: (id) => vm.runInContext(`cards.${id}`, sandbox),
  };
}

{
  const { els, read } = bootWith({
    settings: { demo: false, unofficial: true, capsule: true, live: true, pinned: false },
    providers: { claude: { remaining: 50, resetAt: null, mode: 'live', prevMode: 'unofficial-api',
      samples: [], sampleResetAt: null, detail: '', liveError: '' } },
  });
  els.optUnofficial.onchange({ target: { checked: false } });
  els.optLive.onchange({ target: { checked: false } });
  const after = read();
  assert.strictEqual(after.settings.unofficial, false);
  assert.strictEqual(after.providers.claude.mode, 'manual',
    `opt-in revoked: Live off must not restore unofficial-api, got ${after.providers.claude.mode}`);
}
// Persisted prevMode with opt-in already off: same gate on Live off.
{
  const { els, read } = bootWith({
    settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
    providers: { claude: { remaining: 50, resetAt: null, mode: 'live', prevMode: 'unofficial-api',
      samples: [], sampleResetAt: null, detail: '', liveError: '' } },
  });
  els.optLive.onchange({ target: { checked: false } });
  assert.strictEqual(read().providers.claude.mode, 'manual',
    'persisted prevMode=unofficial-api with opt-in off must restore manual');
}

// Regression: cross-window burn rate pollution when a resetAt-less push clears
// an expired resetAt. Clearing resetAt to null must clear stale samples from
// the prior window (sampleResetAt != null -> resetAt == null), so a subsequent
// push in the new window with a future resetAt only keeps new-window samples.
{
  const { handlers, read } = bootWith({
    settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
    providers: {
      claude: {
        remaining: 55, resetAt: past, mode: 'local-log', prevMode: 'manual',
        samples: [{ t: now - 30 * 60e3, r: 60 }, { t: now - 15 * 60e3, r: 55 }],
        sampleResetAt: past, detail: '', liveError: '',
      },
    },
  });
  handlers['quota-update']({ payload: { provider: 'claude', remaining: 28 } });
  let after = read().providers.claude;
  assert.strictEqual(after.resetAt, null);
  assert.strictEqual(after.sampleResetAt, null);
  assert.deepStrictEqual(after.samples.map((s) => s.r), [28],
    `expired reset cleared to null must drop prior-window samples, got ${JSON.stringify(after.samples.map((s) => s.r))}`);

  handlers['quota-update']({ payload: { provider: 'claude', remaining: 27, resetAt: future } });
  after = read().providers.claude;
  assert.strictEqual(after.resetAt, future);
  assert.strictEqual(after.sampleResetAt, future);
  assert.deepStrictEqual(after.samples.map((s) => s.r), [28, 27],
    `new-window push after reset-less push must keep only [28, 27], got ${JSON.stringify(after.samples.map((s) => s.r))}`);
}

// Guard semantics preserved: still-future resetAt + resetAt-less push keeps
// samples, small jitter (<=120s) keeps samples, window switch (>120s) clears.
{
  const { handlers, read } = bootWith({
    settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
    providers: {
      claude: {
        remaining: 55, resetAt: future, mode: 'local-log', prevMode: 'manual',
        samples: [{ t: now - 30 * 60e3, r: 60 }, { t: now - 15 * 60e3, r: 55 }],
        sampleResetAt: future, detail: '', liveError: '',
      },
    },
  });
  handlers['quota-update']({ payload: { provider: 'claude', remaining: 50 } });
  assert.deepStrictEqual(read().providers.claude.samples.map((s) => s.r), [60, 55, 50],
    'future retained resetAt must preserve samples on resetAt-less push');

  handlers['quota-update']({ payload: { provider: 'claude', remaining: 48, resetAt: future + 60e3 } });
  assert.deepStrictEqual(read().providers.claude.samples.map((s) => s.r), [60, 55, 50, 48],
    'resetAt jitter within 120s must preserve samples');

  handlers['quota-update']({ payload: { provider: 'claude', remaining: 45, resetAt: future + 6 * 3600e3 } });
  assert.deepStrictEqual(read().providers.claude.samples.map((s) => s.r), [45],
    'switching to a different reset window (>120s) must clear old samples');
}

// Regression: localStorage mode/prevMode values that collide with Object
// prototype keys (constructor, toString, ...) used to survive load() because
// RISK[mode] is inherited and truthy, then the badge rendered "undefined".
{
  const { provider, card } = bootWith({
    settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
    providers: {
      claude: {
        remaining: 50, resetAt: null, mode: 'constructor', prevMode: 'toString',
        samples: [], sampleResetAt: null, detail: '', liveError: '',
      },
    },
  });
  const rec = provider('claude');
  assert.strictEqual(rec.mode, 'manual', `prototype mode must fall back to manual, got ${rec.mode}`);
  assert.strictEqual(rec.prevMode, 'manual', `prototype prevMode must fall back to manual, got ${rec.prevMode}`);
  assert.strictEqual(card('claude').badge.textContent, 'Manual');
}

console.log('test_quota_update: ok');
