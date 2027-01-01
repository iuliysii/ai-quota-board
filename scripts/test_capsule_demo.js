'use strict';
// Regressions: demo tasks must never overwrite, clear, or evict real tasks in the capsule.
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const src = fs.readFileSync(path.join(__dirname, '..', 'src', 'capsule.js'), 'utf8');
const appSrc = fs.readFileSync(path.join(__dirname, '..', 'src', 'app.js'), 'utf8');

function createHarness() {
  const els = {};
  const handlers = {};
  const invoked = [];
  const store = {};
  const intervals = [];
  let now = 1000;
  let frozen = false;
  const sandbox = {
    console,
    Date: { now: () => (frozen ? now : ++now) },
    setInterval: (fn) => { intervals.push(fn); return intervals.length; },
    clearInterval() {},
    setTimeout: () => 0,
    clearTimeout() {},
    localStorage: {
      getItem: (k) => (k in store ? store[k] : null),
      setItem: (k, v) => { store[k] = String(v); },
      removeItem: (k) => { delete store[k]; },
    },
    document: {
      getElementById: (id) => (els[id] ||= { textContent: '', className: '', style: {}, onclick: null }),
    },
    window: {
      __TAURI__: {
        core: { invoke: (cmd) => { invoked.push(cmd); return Promise.resolve(null); } },
        event: { listen: (name, fn) => { handlers[name] = fn; } },
      },
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(src, sandbox);
  return {
    els,
    handlers,
    invoked,
    store,
    freeze: (v = true) => { frozen = v; },
    advance: (ms) => { now += ms; },
    tick: () => { for (const fn of intervals) fn(); },
  };
}

// 1. Same source ('claude'): demo must not overwrite or clear real waiting_approval task.
{
  const { els, handlers } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Real task', status: 'waiting_approval' } });
  handlers['task-update']({ payload: { source: 'claude', title: 'Demo task', status: 'running', demo: true } });
  assert.strictEqual(els.capTitle.textContent, 'Real task', 'demo must not overwrite real waiting task');
  assert.strictEqual(els.capCount.textContent, '+1', 'real and demo tasks coexist');

  handlers['task-clear']({ payload: { demo: true } });
  assert.strictEqual(els.capTitle.textContent, 'Real task', 'demo clear must keep real task');
  assert.strictEqual(els.capsule.className, 'capsule waiting_approval');
  assert.strictEqual(els.capCount.textContent, '');
}

// 2. Prefix collision: real source 'demo:claude' must not collide with demo source 'claude'.
{
  const { els, handlers } = createHarness();
  handlers['task-update']({ payload: { source: 'demo:claude', title: 'Real prefixed task', status: 'waiting_approval' } });
  handlers['task-update']({ payload: { source: 'claude', title: 'Demo task', status: 'running', demo: true } });
  assert.strictEqual(els.capTitle.textContent, 'Real prefixed task', 'demo must not overwrite real demo:-prefixed task');
  assert.strictEqual(els.capCount.textContent, '+1', 'real demo:claude and demo claude coexist');

  handlers['task-clear']({ payload: { demo: true } });
  assert.strictEqual(els.capTitle.textContent, 'Real prefixed task', 'demo clear must keep real demo:-prefixed task');
  assert.strictEqual(els.capsule.className, 'capsule waiting_approval');
  assert.strictEqual(els.capCount.textContent, '');
}

// 3. Eviction isolation: when 32 real waiting_approval tasks fill the table, a demo waiting_approval is dropped.
{
  const { els, handlers } = createHarness();
  for (let i = 0; i < 32; i++) {
    handlers['task-update']({ payload: { source: `real-${i}`, title: `Real ${i}`, status: 'waiting_approval' } });
  }
  assert.strictEqual(els.capCount.textContent, '+31');

  handlers['task-update']({ payload: { source: 'demo-urgent', title: 'Demo urgent', status: 'waiting_approval', demo: true } });
  assert.strictEqual(els.capCount.textContent, '+31', 'table size remains 32');
  assert.notStrictEqual(els.capTitle.textContent, 'Demo urgent', 'demo newcomer must be dropped when table is full of real tasks');
  assert.strictEqual(els.capTitle.textContent, 'Real 31');

  handlers['task-clear']({ payload: { demo: true } });
  assert.strictEqual(els.capCount.textContent, '+31', 'all 32 real tasks remain intact');
}

// 4. Reverse eviction priority: with 31 real + 1 demo, an incoming real task evicts the demo task first.
{
  const { els, handlers } = createHarness();
  for (let i = 0; i < 31; i++) {
    handlers['task-update']({ payload: { source: `real-${i}`, title: `Real ${i}`, status: 'waiting_approval' } });
  }
  handlers['task-update']({ payload: { source: 'demo-0', title: 'Demo 0', status: 'waiting_approval', demo: true } });
  assert.strictEqual(els.capCount.textContent, '+31');

  handlers['task-update']({ payload: { source: 'real-31', title: 'Real 31', status: 'running' } });
  assert.strictEqual(els.capCount.textContent, '+31');
  assert.notStrictEqual(els.capTitle.textContent, 'Demo 0', 'incoming real task must evict the demo task');

  handlers['task-clear']({ payload: { demo: true } });
  assert.strictEqual(els.capCount.textContent, '+31', 'demo clear must not reduce real task count');
}

// 5. Re-enabling capsule shows existing waiting_approval tasks, never shows when empty or disabled.
{
  const { els, handlers, invoked, store } = createHarness();
  store['qb.v1'] = JSON.stringify({ settings: { capsule: false } });

  handlers['task-update']({ payload: { source: 'claude', title: 'Approve deploy', status: 'waiting_approval' } });
  assert.deepStrictEqual(invoked, [], 'disabled capsule must not show on task-update');

  handlers['capsule-visibility']({ payload: { enabled: false } });
  assert.deepStrictEqual(invoked, [], 'capsule-visibility enabled:false must not show');

  store['qb.v1'] = JSON.stringify({ settings: { capsule: true } });
  handlers['capsule-visibility']({ payload: { enabled: true } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 're-enabling capsule with pending task must show');
  assert.strictEqual(els.capTitle.textContent, 'Approve deploy');
  assert.strictEqual(els.capsule.className, 'capsule waiting_approval');
}

{
  const { handlers, invoked, store } = createHarness();
  store['qb.v1'] = JSON.stringify({ settings: { capsule: true } });
  handlers['capsule-visibility']({ payload: { enabled: true } });
  assert.deepStrictEqual(invoked, [], 're-enabling capsule with empty task table must not show');
}

// 6. app.js optCapsule toggle emits capsule-visibility on enable and hides on disable.
{
  const makeEl = () => ({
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
  });
  const store = {
    'qb.v1': JSON.stringify({
      settings: { demo: false, unofficial: false, capsule: false, live: false, pinned: false },
      providers: {},
    }),
  };
  const els = {};
  const emitted = [];
  const invoked = [];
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
        core: { invoke: (cmd) => { invoked.push(cmd); return Promise.resolve(null); } },
        event: {
          emit: (ev, payload) => { emitted.push({ ev, payload }); },
          listen() {},
        },
      },
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(appSrc, sandbox);
  invoked.length = 0;

  els.optCapsule.onchange({ target: { checked: true } });
  assert.strictEqual(emitted.length, 1, 'enabling optCapsule must emit one event');
  assert.strictEqual(emitted[0].ev, 'capsule-visibility');
  assert.strictEqual(emitted[0].payload?.enabled, true,
    'enabling optCapsule must emit capsule-visibility { enabled: true }');
  assert.deepStrictEqual(invoked, [], 'enabling optCapsule must not unconditionally invoke show_capsule');
  assert.strictEqual(JSON.parse(store['qb.v1']).settings.capsule, true);

  emitted.length = 0;
  els.optCapsule.onchange({ target: { checked: false } });
  assert.deepStrictEqual(emitted, [], 'disabling optCapsule should not emit capsule-visibility');
  assert.deepStrictEqual(invoked, ['hide_capsule'], 'disabling optCapsule must invoke hide_capsule');
  assert.strictEqual(JSON.parse(store['qb.v1']).settings.capsule, false);
}

// 7. Closing the capsule suppresses same-task heartbeats until status/task/clear changes.
{
  // 7a. Same task heartbeat (progress change) after close must not re-show, while status change must re-show.
  const { els, handlers, invoked } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 40 } });
  assert.deepStrictEqual(invoked, ['show_capsule']);
  invoked.length = 0;

  els.capClose.onclick();
  assert.deepStrictEqual(invoked, ['hide_capsule']);
  invoked.length = 0;

  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 44 } });
  assert.deepStrictEqual(invoked, [], 'same-task heartbeat after close must not invoke show_capsule');
  assert.strictEqual(els.capSub.textContent, 'claude · Running · 44%', 'DOM still updates silently on heartbeat');

  // Lower-priority newcomer that does not change pick() must not disturb the closed capsule.
  handlers['task-update']({ payload: { source: 'codex', title: 'Done lint', status: 'completed', progress: 100 } });
  assert.deepStrictEqual(invoked, [], 'lower-priority newcomer must not re-show closed capsule');

  // Status transition to waiting_approval must re-show and clear dismissed.
  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'waiting_approval' } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 'status change to waiting_approval must re-show capsule');
  assert.strictEqual(els.capsule.className, 'capsule waiting_approval');
}

{
  // 7b. After close, a new source task becoming pick() must re-show.
  const { els, handlers, invoked } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Task A', status: 'running', progress: 20 } });
  invoked.length = 0;

  els.capClose.onclick();
  invoked.length = 0;

  handlers['task-update']({ payload: { source: 'codex', title: 'Task B', status: 'running', progress: 10 } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 'new source task becoming pick must re-show capsule');
  assert.strictEqual(els.capTitle.textContent, 'Task B');
}

{
  // 7c. After close, task-clear followed by the same task must re-show.
  const { els, handlers, invoked } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 40 } });
  invoked.length = 0;

  els.capClose.onclick();
  assert.deepStrictEqual(invoked, ['hide_capsule']);
  invoked.length = 0;

  handlers['task-clear']({ payload: {} });
  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 40 } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 'same task after task-clear must re-show capsule');
}

{
  // 7d. After close, re-enabling capsule via capsule-visibility clears dismissed and re-shows.
  const { els, handlers, invoked } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 40 } });
  els.capClose.onclick();
  invoked.length = 0;

  handlers['capsule-visibility']({ payload: { enabled: true } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 're-enabling capsule must re-show dismissed task');
  invoked.length = 0;

  handlers['task-update']({ payload: { source: 'claude', title: 'Build app', status: 'running', progress: 50 } });
  assert.deepStrictEqual(invoked, ['show_capsule'], 'dismissed cleared after re-enable');
}

{
  // 7e. When dismissed high-priority A is removed by TTL expiry or demo task-clear, suppressed newcomer B must show.
  // Case 1: TTL expiry removes dismissed A while newcomer B is still alive.
  const { els, handlers, invoked, advance, tick } = createHarness();
  handlers['task-update']({ payload: { source: 'claude', title: 'Approve A', status: 'waiting_approval' } });
  assert.deepStrictEqual(invoked, ['show_capsule']);
  invoked.length = 0;

  els.capClose.onclick();
  assert.deepStrictEqual(invoked, ['hide_capsule']);
  invoked.length = 0;

  advance(110 * 60 * 1000); // A is 110 min old (10 min left before 2h WAITING_TTL)
  handlers['task-update']({ payload: { source: 'codex', title: 'Task B', status: 'running', progress: 30 } });
  assert.deepStrictEqual(invoked, [], 'lower-priority B is suppressed while dismissed A is still pick');
  assert.strictEqual(els.capTitle.textContent, 'Approve A');

  advance(15 * 60 * 1000); // A is now 125 min old (> 2h TTL); B is 15 min old (< 30 min RUNNING_TTL)
  tick();
  assert.deepStrictEqual(invoked, ['show_capsule'], 'newcomer B must show once dismissed A expires');
  assert.strictEqual(els.capTitle.textContent, 'Task B');
  assert.strictEqual(els.capsule.className, 'capsule running');

  // Case 2: demo task-clear removes dismissed demo A while real newcomer B was suppressed.
  const h2 = createHarness();
  h2.handlers['task-update']({ payload: { source: 'claude', title: 'Demo A', status: 'waiting_approval', demo: true } });
  h2.invoked.length = 0;
  h2.els.capClose.onclick();
  h2.invoked.length = 0;

  h2.handlers['task-update']({ payload: { source: 'codex', title: 'Real B', status: 'running', progress: 50 } });
  assert.deepStrictEqual(h2.invoked, [], 'real B is suppressed while dismissed demo A is still pick');
  assert.strictEqual(h2.els.capTitle.textContent, 'Demo A');

  h2.handlers['task-clear']({ payload: { demo: true } });
  assert.deepStrictEqual(h2.invoked, ['show_capsule'], 'real B must show once demo-clear removes dismissed demo A');
  assert.strictEqual(h2.els.capTitle.textContent, 'Real B');
  assert.strictEqual(h2.els.capsule.className, 'capsule running');

  // Case 3: if B was already dismissed alongside A, removing A must not re-show B.
  const h3 = createHarness();
  h3.handlers['task-update']({ payload: { source: 'claude', title: 'Demo A', status: 'waiting_approval', demo: true } });
  h3.handlers['task-update']({ payload: { source: 'codex', title: 'Real B', status: 'running', progress: 50 } });
  h3.els.capClose.onclick();
  h3.invoked.length = 0;

  h3.handlers['task-clear']({ payload: { demo: true } });
  assert.deepStrictEqual(h3.invoked, [], 'already-dismissed B must remain suppressed when A is cleared');
  assert.strictEqual(h3.els.capTitle.textContent, 'Real B');
}

// 8. Same-millisecond tie-breaking: later arrival wins via seq, and heartbeats preserve seq.
{
  const { els, handlers, freeze, advance } = createHarness();
  freeze(true);

  handlers['task-update']({ payload: { source: 'claude', title: 'Task A', status: 'running', progress: 10 } });
  assert.strictEqual(els.capTitle.textContent, 'Task A');

  handlers['task-update']({ payload: { source: 'codex', title: 'Task B', status: 'running', progress: 20 } });
  assert.strictEqual(els.capTitle.textContent, 'Task B', 'later same-priority task in same ms must win pick()');
  assert.strictEqual(els.capCount.textContent, '+1');

  // Heartbeat for earlier task (same status & title) in same ms must keep original seq and not preempt Task B.
  handlers['task-update']({ payload: { source: 'claude', title: 'Task A', status: 'running', progress: 30 } });
  assert.strictEqual(els.capTitle.textContent, 'Task B', 'heartbeat in same ms must not steal pick()');

  // Heartbeat for earlier task at a later ms must also keep original since & seq and not preempt Task B.
  advance(500);
  handlers['task-update']({ payload: { source: 'claude', title: 'Task A', status: 'running', progress: 50 } });
  assert.strictEqual(els.capTitle.textContent, 'Task B', 'heartbeat at later ms must not steal pick()');

  // Changing title in the same ms resets since=now and allocates a new seq, winning pick().
  const h2 = createHarness();
  h2.freeze(true);
  h2.handlers['task-update']({ payload: { source: 'claude', title: 'Task A', status: 'running' } });
  h2.handlers['task-update']({ payload: { source: 'codex', title: 'Task B', status: 'running' } });
  assert.strictEqual(h2.els.capTitle.textContent, 'Task B');
  h2.handlers['task-update']({ payload: { source: 'claude', title: 'Task A v2', status: 'running' } });
  assert.strictEqual(h2.els.capTitle.textContent, 'Task A v2', 'title change in same ms must allocate new seq and win pick()');
}

console.log('capsule demo isolation ok');
