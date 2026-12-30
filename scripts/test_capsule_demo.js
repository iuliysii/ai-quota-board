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
  let now = 1000;
  const sandbox = {
    console,
    Date: { now: () => ++now },
    setInterval: () => 0,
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
  return { els, handlers, invoked, store };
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

console.log('capsule demo isolation ok');
