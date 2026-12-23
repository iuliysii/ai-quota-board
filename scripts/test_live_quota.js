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

function bootWithSeed(seed, launchFlags = null) {
  const store = seed == null ? {} : { 'qb.v1': JSON.stringify(seed) };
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
    assert.ok(card('codex').sub.textContent.includes('refresh failed'), 'precondition: subtitle shows refresh failed');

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
    assert.ok(!card('codex').sub.textContent.includes('refresh failed'), 'subtitle must not keep old refresh failed notice');
    els.optLive.onchange({ target: { checked: false } });
  }

  console.log('test_live_quota: ok');
})();
