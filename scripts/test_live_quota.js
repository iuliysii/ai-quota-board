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
  const classes = new Set();
  return {
    style: {},
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      toggle: (c, force) => {
        if (force === undefined) {
          if (classes.has(c)) { classes.delete(c); return false; }
          classes.add(c); return true;
        }
        if (force) { classes.add(c); return true; }
        classes.delete(c); return false;
      },
      contains: (c) => classes.has(c),
    },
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

function bootWithSeed(seed, launchFlags = null, opts = {}) {
  const store = seed == null ? {} : { 'qb.v1': JSON.stringify(seed) };
  const handlers = {};
  const els = {};
  const pendingFetches = [];
  const timeouts = [];
  let timeoutSeq = 1;
  const sandbox = {
    console,
    setInterval: () => 0,
    clearInterval() {},
    setTimeout: opts.captureTimeouts
      ? (fn, ms) => {
          const id = timeoutSeq++;
          timeouts.push({ id, fn, ms, cleared: false });
          return id;
        }
      : setTimeout,
    clearTimeout: opts.captureTimeouts
      ? (id) => {
          const t = timeouts.find((x) => x.id === id);
          if (t) t.cleared = true;
        }
      : clearTimeout,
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
            if (cmd === 'fetch_quota') {
              if (typeof opts.fetchQuota === 'function') return opts.fetchQuota();
              return new Promise((resolve) => pendingFetches.push(resolve));
            }
            if (cmd === 'launch_flags') return Promise.resolve(launchFlags);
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
    timeouts,
    fireTimeout(ms) {
      const t = timeouts.find((x) => !x.cleared && x.ms === ms);
      assert.ok(t, `expected an active ${ms}ms timeout`);
      t.cleared = true;
      t.fn();
    },
    read: () => JSON.parse(store['qb.v1']),
    liveError: (id) => vm.runInContext(`state.providers.${id}.liveError`, sandbox),
    provider: (id) => vm.runInContext(`state.providers.${id}`, sandbox),
    card: (id) => vm.runInContext(`cards.${id}`, sandbox),
  };
}

function bootLive(liveOn = true) {
  return bootWithSeed({
    settings: { demo: false, unofficial: false, capsule: true, live: liveOn, pinned: false },
    providers: {
      codex: { remaining: 80, resetAt: null, mode: liveOn ? 'live' : 'manual', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      gemini: { remaining: 80, resetAt: null, mode: liveOn ? 'live' : 'manual', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
    },
  });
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
    assert.deepStrictEqual(
      read().providers.codex.samples.map((s) => s.r),
      [70, 55],
      'partial + final for same gen must sample codex only once',
    );
    assert.strictEqual(els.liveStatus.textContent, 'Updated just now', 'status must not stick on Refreshing...');
    assert.strictEqual(els.refreshLive.disabled, false, 'Refresh button must be re-enabled');

    // A late event from older gen=1 must still be ignored.
    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: { codex: { remaining: 10, detail: 'old' } }, errors: {} },
    });
    assert.strictEqual(read().providers.codex.remaining, 55, 'older gen=1 must be ignored');
    assert.strictEqual(read().providers.codex.samples.length, 2, 'ignored gen=1 must not append a sample');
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

  // Case 4: After a --live session (disk has settings.live=false, mode='live',
  // prevMode='local-log'), relaunching with --live and then turning Live off
  // must restore mode='local-log' instead of flattening prevMode to 'manual'.
  {
    const { els, read, provider } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
      providers: {
        claude: {
          remaining: 72, resetAt: null, mode: 'live', prevMode: 'local-log',
          samples: [], sampleResetAt: null, detail: 'Claude 5h', liveError: '',
        },
      },
    }, { live: true });
    await flush();
    assert.strictEqual(provider('claude').mode, 'live', '--live launch flag must activate live mode');
    assert.strictEqual(provider('claude').prevMode, 'local-log', 'prevMode must stay local-log across --live boot');
    assert.strictEqual(read().settings.live, false, '--live launch flag must remain session-only on disk');

    els.optLive.onchange({ target: { checked: false } });
    assert.strictEqual(provider('claude').mode, 'local-log', 'turning Live off after --live relaunch must restore local-log');
    assert.strictEqual(provider('claude').detail, '', 'stale live detail must be cleared after turning Live off');
    assert.strictEqual(read().providers.claude.mode, 'local-log', 'persisted mode after Live off must be local-log');
  }

  // Case 5: Same post-(--live) seed booted without --live restores local-log
  // directly and clears stale live detail (without regressing manual detail cleanup).
  {
    const { provider } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
      providers: {
        claude: {
          remaining: 72, resetAt: null, mode: 'live', prevMode: 'local-log',
          samples: [], sampleResetAt: null, detail: 'Claude 5h', liveError: '',
        },
        gemini: {
          remaining: 60, resetAt: null, mode: 'manual', prevMode: 'manual',
          samples: [], sampleResetAt: null, detail: 'stale detail', liveError: '',
        },
      },
    }, { live: false });
    await flush();
    assert.strictEqual(provider('claude').mode, 'local-log', 'boot without --live must restore prevMode=local-log');
    assert.strictEqual(provider('claude').detail, '', 'restored local-log card must clear stale live detail');
    assert.strictEqual(provider('gemini').detail, '', 'manual card must still clear stale detail when live is off');
  }

  // Case 6: prevMode='unofficial-api' with unofficial=false must still gate to manual.
  {
    const { provider } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
      providers: {
        claude: {
          remaining: 50, resetAt: null, mode: 'live', prevMode: 'unofficial-api',
          samples: [], sampleResetAt: null, detail: 'agy usage', liveError: '',
        },
      },
    }, { live: false });
    await flush();
    assert.strictEqual(provider('claude').mode, 'manual', 'prevMode=unofficial-api without opt-in must restore manual');
    assert.strictEqual(provider('claude').prevMode, 'manual', 'prevMode=unofficial-api without opt-in must be gated to manual');
    assert.strictEqual(provider('claude').detail, '', 'stale live detail must be cleared when falling back to manual');
  }

  // Case 7: Stale live-quota readings update remaining/resetAt/detail and mark
  // stale state + rendering without polluting samples or sampleResetAt; a
  // subsequent fresh reading (stale: false or omitted) clears stale and
  // resumes sampling normally. Demo mode remains unaffected.
  {
    const initialResetAt = Date.now() + 3 * 3600e3;
    const seedSample = { t: Date.now() - 3600e3, r: 90 };
    const { els, handlers, pendingFetches, read, provider, liveError, card } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: {
          remaining: 90, resetAt: initialResetAt, mode: 'live', prevMode: 'manual',
          samples: [seedSample], sampleResetAt: initialResetAt, detail: 'Codex 5h', liveError: '',
        },
      },
    });
    pendingFetches.shift()(1);
    await flush();

    handlers['live-quota']({
      payload: {
        gen: 1,
        partial: false,
        providers: {
          codex: {
            remaining: 20,
            resetAtMs: initialResetAt + 3600e3,
            detail: 'Codex 5h · stale (8h ago)',
            stale: true,
          },
        },
        errors: {},
      },
    });
    assert.strictEqual(provider('codex').remaining, 20, 'stale payload must still update remaining');
    assert.strictEqual(provider('codex').detail, 'Codex 5h · stale (8h ago)', 'stale payload must still update detail');
    assert.strictEqual(provider('codex').stale, true, 'stale payload must mark provider stale=true');
    assert.strictEqual(read().providers.codex.stale, true, 'stale=true must be persisted');
    assert.strictEqual(provider('codex').samples.length, 1, 'stale payload must not append a sample');
    assert.strictEqual(provider('codex').sampleResetAt, initialResetAt, 'stale payload must not overwrite sampleResetAt');
    assert.strictEqual(read().providers.codex.samples.length, 1, 'persisted samples must remain unchanged on stale payload');
    assert.strictEqual(card('codex').pct.textContent, '20%', 'stale card must still show remaining percentage');
    assert.strictEqual(card('codex').badge.textContent, 'Live · stale', 'stale live card must show Live · stale badge');
    assert.strictEqual(card('codex').badge.className, 'badge stale', 'stale live badge must use stale class');
    assert.strictEqual(card('codex').el.classList.contains('stale'), true, 'stale live card must carry stale class');

    // Demo mode must not inherit stale live styling; turning demo off restores stale state.
    els.demoToggle.onchange({ target: { checked: true } });
    assert.strictEqual(card('codex').badge.textContent, 'Demo', 'demo mode must still show Demo badge');
    assert.strictEqual(card('codex').el.classList.contains('stale'), false, 'demo card must not have stale class');
    els.demoToggle.onchange({ target: { checked: false } });
    assert.strictEqual(card('codex').badge.textContent, 'Live · stale', 'exiting demo must restore Live · stale badge');
    assert.strictEqual(card('codex').el.classList.contains('stale'), true, 'exiting demo must restore stale class');

    // A refresh error keeps persisted stale=true while still stripping transient liveError on disk.
    handlers['live-quota']({
      payload: { gen: 2, partial: false, providers: {}, errors: { codex: 'read failed' } },
    });
    assert.strictEqual(liveError('codex'), 'read failed', 'liveError must remain in memory');
    assert.strictEqual(read().providers.codex.liveError, '', 'save must still strip liveError');
    assert.strictEqual(read().providers.codex.stale, true, 'error-only payload must keep persisted stale=true');
    assert.strictEqual(card('codex').badge.textContent, 'Live · refresh failed', 'refresh error must show Live · refresh failed on the badge');
    assert.strictEqual(card('codex').badge.className, 'badge warn', 'refresh error badge must use warn class');
    assert.strictEqual(card('codex').el.classList.contains('stale'), true, 'refresh error must mark the card stale');
    assert.ok(card('codex').sub.textContent.startsWith('Refresh failed · '), 'refresh error must prepend Refresh failed so it cannot ellipsis away');
    assert.ok(card('codex').sub.title.includes('Last error: read failed'), 'full refresh error must stay in the footer title');

    handlers['live-quota']({
      payload: {
        gen: 3,
        partial: false,
        providers: {
          codex: {
            remaining: 80,
            resetAtMs: initialResetAt,
            detail: 'Codex 5h',
            stale: false,
          },
        },
        errors: {},
      },
    });
    assert.strictEqual(provider('codex').remaining, 80, 'fresh payload must update remaining');
    assert.strictEqual(provider('codex').detail, 'Codex 5h', 'fresh payload must update detail');
    assert.strictEqual(provider('codex').stale, false, 'fresh payload (stale: false) must clear stale');
    assert.strictEqual(read().providers.codex.stale, false, 'cleared stale must be persisted as false');
    assert.strictEqual(card('codex').badge.textContent, 'Live', 'fresh live card must restore Live badge');
    assert.strictEqual(card('codex').badge.className, 'badge ok', 'fresh live badge must restore ok class');
    assert.strictEqual(card('codex').el.classList.contains('stale'), false, 'fresh live card must remove stale class');
    assert.strictEqual(provider('codex').samples.length, 2, 'fresh payload (stale: false) must append a sample');
    assert.strictEqual(provider('codex').samples[1].r, 80, 'appended fresh sample must record new remaining');

    // Missing stale field in live-quota payload must default to false.
    handlers['live-quota']({
      payload: { gen: 4, partial: false, providers: { codex: { remaining: 25, detail: 'Codex 5h · stale', stale: true } }, errors: {} },
    });
    assert.strictEqual(provider('codex').stale, true);
    handlers['live-quota']({
      payload: { gen: 5, partial: false, providers: { codex: { remaining: 75, detail: 'Codex 5h' } }, errors: {} },
    });
    assert.strictEqual(provider('codex').stale, false, 'missing q.stale must be treated as false');
    assert.strictEqual(read().providers.codex.stale, false);
    assert.strictEqual(card('codex').badge.textContent, 'Live');
    assert.strictEqual(card('codex').el.classList.contains('stale'), false);
  }

  // Case 8: quota-update local push, saveForm manual calibration (both staying
  // live and switching mode), and setLive(false) must all clear stale to false.
  {
    const seedStaleLive = (prevMode = 'manual') => ({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: {
          remaining: 30, resetAt: null, mode: 'live', prevMode,
          samples: [], sampleResetAt: null, detail: 'Codex 5h · stale (9h ago)', liveError: '', stale: true,
        },
      },
    });

    // 8a: quota-update clears stale and switches to Local log.
    {
      const { els, handlers, read, provider, card } = bootWithSeed(seedStaleLive());
      assert.strictEqual(provider('codex').stale, true);
      assert.strictEqual(card('codex').badge.textContent, 'Live · stale');
      handlers['quota-update']({ payload: { provider: 'codex', remaining: 66 } });
      assert.strictEqual(provider('codex').mode, 'local-log');
      assert.strictEqual(provider('codex').stale, false, 'quota-update must clear stale');
      assert.strictEqual(read().providers.codex.stale, false, 'quota-update must persist stale=false');
      assert.strictEqual(card('codex').badge.textContent, 'Local log');
      assert.strictEqual(card('codex').el.classList.contains('stale'), false, 'quota-update must remove stale class');
      els.optLive.onchange({ target: { checked: false } });
    }

    // 8b: saveForm manual calibration clears stale even when mode stays live,
    // and when mode switches to manual.
    {
      const { els, read, provider, card } = bootWithSeed(seedStaleLive());
      const f = card('codex').form.elements;
      f.remaining.value = '62';
      f.resetAt.value = '';
      f.mode.value = 'live';
      card('codex').form.onsubmit({ preventDefault() {} });
      assert.strictEqual(provider('codex').mode, 'live');
      assert.strictEqual(provider('codex').stale, false, 'manual calibration keeping live mode must clear stale');
      assert.strictEqual(read().providers.codex.stale, false, 'manual calibration must persist stale=false');
      assert.strictEqual(card('codex').badge.textContent, 'Live');
      assert.strictEqual(card('codex').el.classList.contains('stale'), false);
      els.optLive.onchange({ target: { checked: false } });
    }
    {
      const { els, read, provider, card } = bootWithSeed(seedStaleLive());
      const f = card('codex').form.elements;
      f.remaining.value = '58';
      f.resetAt.value = '';
      f.mode.value = 'manual';
      card('codex').form.onsubmit({ preventDefault() {} });
      assert.strictEqual(provider('codex').mode, 'manual');
      assert.strictEqual(provider('codex').stale, false, 'manual calibration switching to manual must clear stale');
      assert.strictEqual(read().providers.codex.stale, false);
      assert.strictEqual(card('codex').badge.textContent, 'Manual');
      assert.strictEqual(card('codex').el.classList.contains('stale'), false);
      els.optLive.onchange({ target: { checked: false } });
    }

    // 8c: setLive(false) restores prevMode and clears stale.
    {
      const { els, read, provider, card } = bootWithSeed(seedStaleLive('local-log'));
      els.optLive.onchange({ target: { checked: false } });
      assert.strictEqual(provider('codex').mode, 'local-log');
      assert.strictEqual(provider('codex').stale, false, 'turning Live off must clear stale');
      assert.strictEqual(read().providers.codex.stale, false, 'turning Live off must persist stale=false');
      assert.strictEqual(card('codex').badge.textContent, 'Local log');
      assert.strictEqual(card('codex').el.classList.contains('stale'), false);
    }
  }

  // Case 9: load() preserves persisted stale=true only for active live cards
  // and resets stale to false for all non-live cards and defaults.
  {
    const fresh = bootWithSeed(null);
    assert.strictEqual(fresh.provider('codex').stale, false, 'defaults must initialize stale=false');
    assert.strictEqual(fresh.card('codex').el.classList.contains('stale'), false);

    const mixed = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: {
          remaining: 25, resetAt: null, mode: 'live', prevMode: 'manual',
          samples: [], sampleResetAt: null, detail: 'Codex 5h · stale (8h ago)', liveError: '', stale: true,
        },
        gemini: {
          remaining: 70, resetAt: null, mode: 'manual', prevMode: 'manual',
          samples: [], sampleResetAt: null, detail: '', liveError: '', stale: true,
        },
        claude: {
          remaining: 60, resetAt: null, mode: 'local-log', prevMode: 'local-log',
          samples: [], sampleResetAt: null, detail: '', liveError: '', stale: true,
        },
      },
    });
    assert.strictEqual(mixed.provider('codex').stale, true, 'load must preserve stale=true when mode is live');
    assert.strictEqual(mixed.card('codex').badge.textContent, 'Live · stale', 'persisted stale live card must render Live · stale on boot');
    assert.strictEqual(mixed.card('codex').el.classList.contains('stale'), true);
    assert.strictEqual(mixed.provider('gemini').stale, false, 'load must clear persisted stale for manual card');
    assert.strictEqual(mixed.card('gemini').badge.textContent, 'Manual');
    assert.strictEqual(mixed.card('gemini').el.classList.contains('stale'), false);
    assert.strictEqual(mixed.provider('claude').stale, false, 'load must clear persisted stale for local-log card');
    assert.strictEqual(mixed.card('claude').badge.textContent, 'Local log');
    assert.strictEqual(mixed.card('claude').el.classList.contains('stale'), false);
    mixed.els.optLive.onchange({ target: { checked: false } });

    const liveOff = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
      providers: {
        codex: {
          remaining: 25, resetAt: null, mode: 'live', prevMode: 'local-log',
          samples: [], sampleResetAt: null, detail: 'Codex 5h · stale (8h ago)', liveError: '', stale: true,
        },
      },
    });
    assert.strictEqual(liveOff.provider('codex').mode, 'local-log');
    assert.strictEqual(liveOff.provider('codex').stale, false, 'load with settings.live=false must reset stale to false');
    assert.strictEqual(liveOff.card('codex').badge.textContent, 'Local log');
    assert.strictEqual(liveOff.card('codex').el.classList.contains('stale'), false);
  }

  // Case 10: Manual calibration on a Live card keeping mode='live' must clear
  // stale detail and liveError (both in memory, DOM subtitle, and persisted state)
  // while leaving prevMode intact.
  {
    const { els, handlers, pendingFetches, read, provider, liveError, card } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: {
          remaining: 30, resetAt: null, mode: 'live', prevMode: 'local-log',
          samples: [], sampleResetAt: null, detail: 'Codex 5h · stale (9h ago)', liveError: '', stale: true,
        },
      },
    });
    pendingFetches.shift()(1);
    await flush();
    handlers['live-quota']({
      payload: { gen: 1, partial: false, providers: {}, errors: { codex: 'read failed' } },
    });
    assert.strictEqual(provider('codex').stale, true);
    assert.strictEqual(provider('codex').detail, 'Codex 5h · stale (9h ago)');
    assert.strictEqual(liveError('codex'), 'read failed');
    assert.ok(card('codex').sub.textContent.includes('stale'), 'precondition: subtitle shows stale detail');
    assert.ok(card('codex').sub.textContent.startsWith('Refresh failed · '), 'precondition: subtitle prepends Refresh failed');
    assert.strictEqual(card('codex').badge.textContent, 'Live · refresh failed', 'precondition: badge shows Live · refresh failed');

    const f = card('codex').form.elements;
    f.remaining.value = '64';
    f.resetAt.value = '';
    f.mode.value = 'live';
    card('codex').form.onsubmit({ preventDefault() {} });

    assert.strictEqual(provider('codex').remaining, 64, 'manual calibration must save new remaining %');
    assert.strictEqual(provider('codex').mode, 'live', 'mode must stay live');
    assert.strictEqual(provider('codex').prevMode, 'local-log', 'prevMode must remain unchanged when saving as live');
    assert.strictEqual(provider('codex').stale, false, 'manual calibration must clear stale');
    assert.strictEqual(provider('codex').detail, '', 'manual calibration keeping live must clear stale detail');
    assert.strictEqual(liveError('codex'), '', 'manual calibration keeping live must clear liveError');
    assert.strictEqual(read().providers.codex.remaining, 64, 'persisted remaining must update');
    assert.strictEqual(read().providers.codex.stale, false, 'persisted stale must be false');
    assert.strictEqual(read().providers.codex.detail, '', 'persisted detail must be empty');
    assert.strictEqual(card('codex').badge.textContent, 'Live');
    assert.ok(!card('codex').sub.textContent.includes('stale'), 'subtitle must not keep old stale detail');
    assert.ok(!card('codex').sub.textContent.includes('Refresh failed'), 'subtitle must not keep old refresh failed notice');
    assert.strictEqual(card('codex').badge.textContent, 'Live', 'manual calibration must restore Live badge');
    els.optLive.onchange({ target: { checked: false } });
  }

  // Case 11: A refresh error on a previously fresh live card must mark the
  // card stale, show Live · refresh failed on the badge, and prepend the
  // failure notice so it stays visible at 380px width.
  {
    const { els, handlers, pendingFetches, read, provider, liveError, card } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        gemini: {
          remaining: 81, resetAt: Date.now() + 3 * 3600e3, mode: 'live', prevMode: 'manual',
          samples: [{ t: Date.now() - 60e3, r: 81 }], sampleResetAt: Date.now() + 3 * 3600e3,
          detail: 'Gemini weekly · 5h 95% left · agy usage', liveError: '', stale: false,
        },
      },
    });
    pendingFetches.shift()(1);
    await flush();
    handlers['live-quota']({
      payload: {
        gen: 1, partial: false,
        providers: { gemini: { remaining: 81, detail: 'Gemini weekly · 5h 95% left · agy usage', stale: false } },
        errors: {},
      },
    });
    assert.strictEqual(card('gemini').badge.textContent, 'Live');
    assert.strictEqual(provider('gemini').stale, false);

    handlers['live-quota']({
      payload: { gen: 2, partial: false, providers: {}, errors: { gemini: 'agy usage timed out after 45s' } },
    });
    assert.strictEqual(liveError('gemini'), 'agy usage timed out after 45s');
    assert.strictEqual(provider('gemini').remaining, 81, 'refresh error must keep previous remaining');
    assert.strictEqual(provider('gemini').stale, true, 'refresh error must mark provider stale');
    assert.strictEqual(read().providers.gemini.stale, true, 'refresh-error stale must persist');
    assert.strictEqual(card('gemini').badge.textContent, 'Live · refresh failed');
    assert.strictEqual(card('gemini').badge.className, 'badge warn');
    assert.strictEqual(card('gemini').el.classList.contains('stale'), true);
    assert.ok(card('gemini').sub.textContent.startsWith('Refresh failed · '), `footer must prepend Refresh failed, got: ${card('gemini').sub.textContent}`);
    assert.ok(card('gemini').badge.title.includes('agy usage timed out after 45s'), 'badge title must keep the full error');
    assert.ok(card('gemini').sub.title.includes('Last error: agy usage timed out after 45s'));
    els.optLive.onchange({ target: { checked: false } });
  }

  // Case 12: invoke('fetch_quota') failure (null) must show Refresh failed,
  // not Refresh already in progress. gen === 0 remains the in-progress path.
  // Invoke failure must also re-enable Refresh immediately and clear the 50s
  // timeout so it cannot later overwrite the status with Refresh timed out.
  {
    const { els, pendingFetches, timeouts } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: { remaining: 80, resetAt: null, mode: 'live', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      },
    }, null, { captureTimeouts: true });
    pendingFetches.shift()(null);
    await flush();
    assert.strictEqual(els.liveStatus.textContent, 'Refresh failed', 'invoke failure must show Refresh failed');
    assert.notStrictEqual(els.liveStatus.textContent, 'Refresh already in progress...');
    assert.strictEqual(els.refreshLive.disabled, false, 'invoke failure must re-enable Refresh immediately');
    const timeout = timeouts.find((x) => x.ms === 50000);
    assert.ok(timeout, 'fetchLive must arm the 50s timeout');
    assert.strictEqual(timeout.cleared, true, 'invoke failure must clear liveTimeout so it cannot overwrite Refresh failed');
    els.optLive.onchange({ target: { checked: false } });
  }
  {
    const { els, pendingFetches, timeouts } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: { remaining: 80, resetAt: null, mode: 'live', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      },
    }, null, { captureTimeouts: true });
    pendingFetches.shift()(0);
    await flush();
    assert.strictEqual(els.liveStatus.textContent, 'Refresh already in progress...', 'gen === 0 must keep already-in-progress status');
    assert.strictEqual(els.refreshLive.disabled, true, 'gen === 0 must leave Refresh disabled');
    const timeout = timeouts.find((x) => x.ms === 50000);
    assert.ok(timeout && !timeout.cleared, 'gen === 0 must leave liveTimeout armed');
    els.optLive.onchange({ target: { checked: false } });
  }
  {
    const { els, timeouts } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: { remaining: 80, resetAt: null, mode: 'live', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      },
    }, null, { captureTimeouts: true, fetchQuota: () => Promise.reject(new Error('ipc down')) });
    await flush();
    assert.strictEqual(els.liveStatus.textContent, 'Refresh failed', 'rejected invoke must show Refresh failed');
    assert.strictEqual(els.refreshLive.disabled, false, 'rejected invoke must re-enable Refresh immediately');
    const timeout = timeouts.find((x) => x.ms === 50000);
    assert.ok(timeout && timeout.cleared, 'rejected invoke must clear liveTimeout so it cannot overwrite Refresh failed');
    els.optLive.onchange({ target: { checked: false } });
  }

  // Case 13: the 50s UI timeout must replace Refreshing... with Refresh timed out.
  {
    const { els, pendingFetches, fireTimeout } = bootWithSeed({
      settings: { demo: false, unofficial: false, capsule: true, live: true, pinned: false },
      providers: {
        codex: { remaining: 80, resetAt: null, mode: 'live', prevMode: 'manual', samples: [], sampleResetAt: null, detail: '', liveError: '' },
      },
    }, null, { captureTimeouts: true });
    pendingFetches.shift()(1);
    await flush();
    assert.strictEqual(els.liveStatus.textContent, 'Refreshing...');
    fireTimeout(50000);
    assert.strictEqual(els.liveStatus.textContent, 'Refresh timed out', '50s timeout must update liveStatus');
    assert.strictEqual(els.refreshLive.disabled, false, 'timeout must re-enable Refresh');
    els.optLive.onchange({ target: { checked: false } });
  }

  // Case 14: Per-gen sampling deduplication for partial + final live-quota:
  // - partial (codex 55) + final (codex 55 + gemini 60) on same gen records only 1 codex sample (55)
  //   while still updating remaining/detail/stale on final and sampling gemini once.
  // - next gen (codex 50) appends a 2nd sample, proving cross-gen sampling is not blocked.
  // - partial stale=true does not record gen, so final stale=false on the same gen still samples.
  // - missing or <= 0 gen bypasses deduplication (backward compatibility with legacy payloads).
  {
    const { els, handlers, pendingFetches, read, provider } = bootLive(true);
    pendingFetches.shift()(1);
    await flush();

    handlers['live-quota']({
      payload: { gen: 1, partial: true, providers: { codex: { remaining: 55, detail: 'Codex 5h' } }, errors: {} },
    });
    assert.strictEqual(provider('codex').samples.length, 1);
    assert.strictEqual(provider('codex').samples[0].r, 55);

    handlers['live-quota']({
      payload: {
        gen: 1,
        partial: false,
        providers: {
          codex: { remaining: 55, detail: 'Codex 5h (final)' },
          gemini: { remaining: 60, detail: 'Gemini weekly' },
        },
        errors: {},
      },
    });
    assert.strictEqual(provider('codex').samples.length, 1, 'final with same gen must not double-sample codex');
    assert.strictEqual(provider('codex').samples[0].r, 55);
    assert.strictEqual(read().providers.codex.samples.length, 1);
    assert.strictEqual(provider('codex').detail, 'Codex 5h (final)', 'final display fields must still update');
    assert.strictEqual(provider('gemini').samples.length, 1, 'provider only in final must still be sampled');
    assert.strictEqual(provider('gemini').samples[0].r, 60);

    // Next gen with a new reading must append normally.
    handlers['live-quota']({
      payload: { gen: 2, partial: false, providers: { codex: { remaining: 50, detail: 'Codex 5h' } }, errors: {} },
    });
    assert.strictEqual(provider('codex').samples.length, 2, 'incremented gen must not be blocked by previous gen');
    assert.deepStrictEqual(Array.from(provider('codex').samples, (s) => s.r), [55, 50]);

    // Stale partial must not record gen, so a fresh final in the same gen still samples.
    handlers['live-quota']({
      payload: { gen: 3, partial: true, providers: { codex: { remaining: 48, detail: 'Codex 5h · stale', stale: true } }, errors: {} },
    });
    assert.strictEqual(provider('codex').samples.length, 2, 'stale partial must not sample');
    handlers['live-quota']({
      payload: { gen: 3, partial: false, providers: { codex: { remaining: 46, detail: 'Codex 5h', stale: false } }, errors: {} },
    });
    assert.strictEqual(provider('codex').samples.length, 3, 'fresh final after stale partial on same gen must sample');
    assert.strictEqual(provider('codex').samples[2].r, 46);

    // Legacy payloads without gen or with gen <= 0 must sample without deduplication.
    handlers['live-quota']({
      payload: { partial: false, providers: { codex: { remaining: 45, detail: 'legacy' } }, errors: {} },
    });
    handlers['live-quota']({
      payload: { gen: 0, partial: false, providers: { codex: { remaining: 44, detail: 'legacy 0' } }, errors: {} },
    });
    handlers['live-quota']({
      payload: { gen: -1, partial: false, providers: { codex: { remaining: 43, detail: 'legacy -1' } }, errors: {} },
    });
    assert.deepStrictEqual(
      Array.from(provider('codex').samples, (s) => s.r),
      [55, 50, 46, 45, 44, 43],
      'missing or <= 0 gen must not deduplicate samples',
    );
    els.optLive.onchange({ target: { checked: false } });
  }

  console.log('test_live_quota: ok');
})();
