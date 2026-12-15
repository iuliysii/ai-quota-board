'use strict';
// Regression tests for live-quota generation tracking in src/app.js:
// 1. On a 2nd+ refresh, live-quota for the new generation (gen=2) can arrive
//    before invoke('fetch_quota') resolves; liveGen still held gen=1, so
//    payload.gen !== liveGen dropped the fresh update and left the Refresh
//    button disabled / liveStatus stuck on "Refreshing...".
// 2. Toggling Live off used to set liveGen=0 ("ignore any in-flight result"),
//    which actually disabled the generation guard (`payload.gen && liveGen` was
//    falsy) when Live was toggled back on while the cancelled fetch was still
//    exiting (fetch_quota returned 0), accepting stale "cancelled" errors.
// 3. Turning Live off before invoke('fetch_quota') resolved still let the late
//    .then() clobber liveStatus or re-arm the aborted generation.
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

function bootLive(liveOn = true) {
  const store = {
    'qb.v1': JSON.stringify({
      settings: { demo: false, unofficial: false, capsule: true, live: liveOn, pinned: false },
      providers: {
        codex: { remaining: 80, resetAt: null, mode: liveOn ? 'live' : 'manual', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
        gemini: { remaining: 80, resetAt: null, mode: liveOn ? 'live' : 'manual', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      },
    }),
  };
  const handlers = {};
  const els = {};
  const pendingFetches = [];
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
        core: {
          invoke: (cmd) => {
            if (cmd === 'fetch_quota') return new Promise((resolve) => pendingFetches.push(resolve));
            return Promise.resolve(null);
          },
        },
        event: {
          emit() {},
          listen: (ev, cb) => { handlers[ev] = cb; },
        },
      },
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(appJs, sandbox);
  return {
    els,
    handlers,
    pendingFetches,
    read: () => JSON.parse(store['qb.v1']),
    liveError: (id) => vm.runInContext(`state.providers.${id}.liveError`, sandbox),
  };
}

const flush = () => new Promise((r) => setImmediate(r));
const nextTick = () => new Promise((r) => setTimeout(r, 10));

(async () => {
  // Case 1: 2nd refresh emits gen=2 before invoke('fetch_quota') resolves.
  {
    const { els, handlers, pendingFetches, read } = bootLive(true);
    pendingFetches.shift()(1);
    await flush();
    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: { codex: { remaining: 70, detail: 'Codex 5h' } }, errors: {} },
    });
    assert.strictEqual(read().providers.codex.remaining, 70);
    assert.strictEqual(els.refreshLive.disabled, false);

    // Trigger 2nd refresh; backend emits gen=2 before invoke resolves.
    els.refreshLive.onclick();
    handlers['live-quota']({
      payload: { gen: 2, partial: true, providers: { codex: { remaining: 55, detail: 'Codex 5h' } }, errors: {} },
    });
    handlers['live-quota']({
      payload: { gen: 2, partial: false, providers: { codex: { remaining: 55, detail: 'Codex 5h' } }, errors: {} },
    });
    pendingFetches.shift()(2);
    await flush();

    assert.strictEqual(read().providers.codex.remaining, 55, 'newer gen=2 must not be dropped as stale');
    assert.strictEqual(els.liveStatus.textContent, 'Updated just now', 'status must not stick on Refreshing...');
    assert.strictEqual(els.refreshLive.disabled, false, 'Refresh button must be re-enabled');

    // A late event from older gen=1 must still be ignored.
    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: { codex: { remaining: 10, detail: 'old' } }, errors: {} },
    });
    assert.strictEqual(read().providers.codex.remaining, 55, 'older gen=1 must be ignored');
  }

  // Case 2: Live OFF -> Live ON while cancelled gen=1 is still exiting (fetch_quota returns 0).
  {
    const { els, handlers, pendingFetches, read, liveError } = bootLive(true);
    pendingFetches.shift()(1);
    await flush();

    els.optLive.onchange({ target: { checked: false } });
    els.optLive.onchange({ target: { checked: true } });
    pendingFetches.shift()(0); // backend still unwinding gen=1
    await flush();

    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: {}, errors: { gemini: 'cancelled' } },
    });
    assert.strictEqual(liveError('gemini'), '', 'cancelled gen=1 error must be rejected');
    assert.notStrictEqual(els.liveStatus.textContent, 'Partial (1 error)', 'cancelled gen=1 must not set error status');

    // Retry should start gen=2 automatically once cancelled gen=1 finished.
    await nextTick();
    assert.strictEqual(pendingFetches.length, 1, 'retry must invoke fetch_quota after cancelled fetch ends');
    pendingFetches.shift()(2);
    await flush();
    handlers['live-quota']({
      payload: { gen: 2, partial: false, providers: { gemini: { remaining: 64, detail: 'Gemini weekly' } }, errors: {} },
    });
    assert.strictEqual(read().providers.gemini.remaining, 64);
    assert.strictEqual(els.liveStatus.textContent, 'Updated just now');
    assert.strictEqual(els.refreshLive.disabled, false);
  }

  // Case 3: Live OFF before invoke('fetch_quota') resolves must neither clobber liveStatus
  // nor allow the aborted generation if Live is toggled back on.
  {
    const { els, handlers, pendingFetches, liveError } = bootLive(false);
    els.optLive.onchange({ target: { checked: true } });
    els.optLive.onchange({ target: { checked: false } });
    pendingFetches.shift()(1);
    await flush();
    assert.strictEqual(els.liveStatus.textContent, '', 'late invoke resolve must not write status while Live is off');

    els.optLive.onchange({ target: { checked: true } });
    pendingFetches.shift()(0);
    await flush();
    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: {}, errors: { gemini: 'cancelled' } },
    });
    assert.strictEqual(liveError('gemini'), '', 'aborted gen=1 must stay rejected after re-enabling Live');

    // Clean up retry/timeout timers so Node exits cleanly.
    els.optLive.onchange({ target: { checked: false } });
  }

  console.log('test_live_quota: ok');
})();
