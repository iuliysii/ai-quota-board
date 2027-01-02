'use strict';
// Regression tests for ETA staleness and expired-window gates in src/app.js:
// 1. Fresh samples still project "empty in ~..." and "lasts until reset".
// 2. Stale samples (stopped updating for 5h, or age > evidence span) suppress
//    ETA instead of counting down to "likely exhausted" or reporting "idle".
// 3. Exact boundary age === span is preserved; age > span by a few minutes is
//    suppressed.
// 4. An expired resetAt (<= now) suppresses ETA even when remaining is 0
//    (must not report "Quota exhausted" for a past window).
// 5. Suppression reuses existing copy for manual vs non-manual modes without
//    mutating stored samples.
// 9. Downward jump gate (remaining < last sample - 1, e.g. stale live drop)
//    suppresses fake ETA / "likely exhausted" while keeping <= 1 drops.
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const appJs = fs.readFileSync(path.join(__dirname, '..', 'src', 'app.js'), 'utf8');

const MIN = 60e3;
const HOUR = 60 * MIN;
const COLLECTING = { text: 'Burn rate: collecting samples...', cls: '' };
const CALIBRATE = { text: 'Burn rate: calibrate again later for an ETA', cls: '' };

function assertEta(actual, expected, msg) {
  assert.strictEqual(actual.text, expected.text, `${msg} (text: got "${actual.text}", expected "${expected.text}")`);
  assert.strictEqual(actual.cls, expected.cls, `${msg} (cls: got "${actual.cls}", expected "${expected.cls}")`);
}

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

function boot(seed = null) {
  const store = seed ? { 'qb.v1': JSON.stringify(seed) } : {};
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
        event: { emit() {}, listen() {} },
      },
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(appJs, sandbox);
  const setNow = vm.runInContext(`
    (() => {
      const origNow = Date.now;
      return (t) => { Date.now = t == null ? origNow : () => t; };
    })()
  `, sandbox);
  return {
    etaText: sandbox.etaText,
    withFrozenNow(anchor, fn) {
      setNow(anchor);
      try { return fn(); } finally { setNow(null); }
    },
    cardEta: (id) => vm.runInContext(`cards.${id}.eta.textContent`, sandbox),
    samplesOf: (id) => vm.runInContext(`state.providers.${id}.samples`, sandbox),
  };
}

const { etaText, withFrozenNow } = boot();

// 1. Fresh samples still project "empty in ~...".
{
  const now = Date.now();
  const samples = [
    { t: now - 35 * MIN, r: 60 },
    { t: now - 5 * MIN, r: 50 },
  ];
  const res = etaText({ remaining: 50, resetAt: now + 10 * HOUR, samples }, 'live');
  assert.strictEqual(res.cls, 'warn');
  assert.match(res.text, /^Burn 20\.0%\/h · empty in ~/, `fresh samples must project empty in, got: ${res.text}`);
  assert.strictEqual(samples.length, 2, 'etaText must not mutate samples');
}

// 2. Stale 5h samples with remaining=50 -> suppressed (must not report "likely exhausted").
//    Verifies both live and manual suppression copy.
{
  const now = Date.now();
  const samples = [
    { t: now - 330 * MIN, r: 55 },
    { t: now - 300 * MIN, r: 50 },
  ];
  const liveRes = etaText({ remaining: 50, resetAt: now + 10 * HOUR, samples }, 'live');
  assertEta(liveRes, COLLECTING, '5h stale samples in live mode must be suppressed');
  assert.ok(!liveRes.text.includes('likely exhausted'), 'stale samples must not report likely exhausted');

  const manualRes = etaText({ remaining: 50, resetAt: now + 10 * HOUR, samples }, 'manual');
  assertEta(manualRes, CALIBRATE, '5h stale samples in manual mode must use calibrate copy');
  assert.ok(!manualRes.text.includes('likely exhausted'), 'stale samples in manual mode must not report likely exhausted');
  assert.strictEqual(samples.length, 2, 'stale suppression must not delete samples');
}

// 2b. Samples older than 6h must not inflate the evidence span of stale recent samples.
{
  const now = Date.now();
  const samples = [
    { t: now - 11 * HOUR, r: 95 },
    { t: now - 330 * MIN, r: 55 },
    { t: now - 300 * MIN, r: 50 },
  ];
  const res = etaText({ remaining: 50, resetAt: now + 10 * HOUR, samples }, 'live');
  assertEta(res, COLLECTING, '>6h sample must not inflate span to bypass staleness gate');
  assert.strictEqual(samples.length, 3, 'filtering >6h samples in etaText must not mutate stored samples');
}

// 3. Freshness boundary: age === span kept; age > span by several minutes suppressed.
{
  const anchor = Date.now();
  const resExact = withFrozenNow(anchor, () => etaText({
    remaining: 50,
    resetAt: anchor + 10 * HOUR,
    samples: [
      { t: anchor - 60 * MIN, r: 60 },
      { t: anchor - 30 * MIN, r: 50 },
    ],
  }, 'live'));
  assert.strictEqual(resExact.cls, 'warn');
  assert.match(resExact.text, /^Burn 20\.0%\/h · empty in ~/, `age === span must be kept, got: ${resExact.text}`);

  const now = Date.now();
  const resOver = etaText({
    remaining: 50,
    resetAt: now + 10 * HOUR,
    samples: [
      { t: now - 65 * MIN, r: 60 },
      { t: now - 35 * MIN, r: 50 },
    ],
  }, 'live');
  assertEta(resOver, COLLECTING, 'age exceeding span by 5m must be suppressed');
}

// 4. Expired resetAt suppresses projection, including remaining === 0 (must not report exhausted).
{
  const now = Date.now();
  const freshSamples = [
    { t: now - 35 * MIN, r: 60 },
    { t: now - 5 * MIN, r: 50 },
  ];
  const passedLive = etaText({ remaining: 50, resetAt: now - 60 * MIN, samples: freshSamples }, 'live');
  assertEta(passedLive, COLLECTING, 'expired resetAt must suppress projection in live mode');

  const passedManual = etaText({ remaining: 50, resetAt: now - 60 * MIN, samples: freshSamples }, 'manual');
  assertEta(passedManual, CALIBRATE, 'expired resetAt must suppress projection in manual mode');

  const zeroExpiredLive = etaText({ remaining: 0, resetAt: now - 10 * MIN, samples: freshSamples }, 'live');
  assertEta(zeroExpiredLive, COLLECTING, 'remaining=0 with expired resetAt must not report Quota exhausted');
  assert.ok(!zeroExpiredLive.text.toLowerCase().includes('exhausted'));

  const zeroExpiredManual = etaText({ remaining: 0, resetAt: now - 10 * MIN, samples: freshSamples }, 'manual');
  assertEta(zeroExpiredManual, CALIBRATE, 'remaining=0 with expired resetAt in manual mode must use calibrate copy');

  const anchor = Date.now();
  const zeroAtReset = withFrozenNow(anchor, () => etaText({
    remaining: 0, resetAt: anchor, samples: [],
  }, 'live'));
  assertEta(zeroAtReset, COLLECTING, 'resetAt === now must be treated as expired');

  // Future resetAt with remaining === 0 still reports Quota exhausted.
  const zeroActive = etaText({ remaining: 0, resetAt: now + 60 * MIN, samples: [] }, 'live');
  assertEta(zeroActive, { text: 'Quota exhausted', cls: 'warn' }, 'remaining=0 in active window must still report Quota exhausted');
}

// 5. Future resetAt still projects "lasts until reset".
{
  const now = Date.now();
  const res = etaText({
    remaining: 50,
    resetAt: now + 60 * MIN,
    samples: [
      { t: now - 35 * MIN, r: 60 },
      { t: now - 5 * MIN, r: 50 },
    ],
  }, 'live');
  assert.strictEqual(res.cls, 'ok');
  assert.strictEqual(res.text, 'Burn 20.0%/h · lasts until reset', `future resetAt must still report lasts until reset, got: ${res.text}`);
}

// 6. Flat stale samples must not report "idle"; expired resetAt also suppresses "idle".
{
  const now = Date.now();
  const staleFlat = [
    { t: now - 330 * MIN, r: 80 },
    { t: now - 300 * MIN, r: 80 },
  ];
  const resStaleLive = etaText({ remaining: 80, resetAt: now + 10 * HOUR, samples: staleFlat }, 'live');
  assertEta(resStaleLive, COLLECTING, 'stale flat samples must not report idle');
  assert.ok(!resStaleLive.text.includes('idle'));

  const resStaleManual = etaText({ remaining: 80, resetAt: now + 10 * HOUR, samples: staleFlat }, 'manual');
  assertEta(resStaleManual, CALIBRATE, 'stale flat samples in manual mode must use calibrate copy');

  const freshFlat = [
    { t: now - 35 * MIN, r: 80 },
    { t: now - 5 * MIN, r: 80 },
  ];
  const resExpiredFlat = etaText({ remaining: 80, resetAt: now - 10 * MIN, samples: freshFlat }, 'live');
  assertEta(resExpiredFlat, COLLECTING, 'expired resetAt with flat samples must not report idle');

  const resFreshFlat = etaText({ remaining: 80, resetAt: now + 10 * HOUR, samples: freshFlat }, 'live');
  assertEta(resFreshFlat, { text: 'Burn ~0%/h · idle', cls: 'ok' }, 'fresh flat samples in active window must still report idle');
}

// 7. Rendered card integration: stale manual samples keep stored samples intact
//    while showing the suppressed copy on the card.
{
  const now = Date.now();
  const { cardEta, samplesOf } = boot({
    settings: { demo: false, unofficial: false, capsule: true, live: false, pinned: false },
    providers: {
      claude: {
        remaining: 50,
        resetAt: now + 10 * HOUR,
        mode: 'manual',
        prevMode: 'manual',
        samples: [
          { t: now - 330 * MIN, r: 55 },
          { t: now - 300 * MIN, r: 50 },
        ],
        sampleResetAt: now + 10 * HOUR,
        detail: '',
        liveError: '',
      },
    },
  });
  assert.strictEqual(cardEta('claude'), CALIBRATE.text);
  assert.strictEqual(samplesOf('claude').length, 2, 'rendering card must not drop stale samples');
}

// 8. Quota jump gate (e.g. stale live reading jumped to 100% after window reset
//    without calling addSample): suppress pre-reset projection when remaining
//    exceeds the last sample by > 1, while preserving projection for <= +1 jitter.
{
  const now = Date.now();
  const samples = [
    { t: now - 35 * MIN, r: 60 },
    { t: now - 5 * MIN, r: 50 },
  ];

  const jumped = etaText({ remaining: 100, resetAt: null, samples }, 'live');
  assertEta(jumped, COLLECTING, 'remaining jumping to 100 over 60->50 samples with resetAt=null must be suppressed');
  assert.ok(!jumped.cls.includes('warn'), `jumped remaining must not carry warn class, got: "${jumped.cls}"`);
  assert.strictEqual(samples.length, 2, 'jump gate must not mutate stored samples');

  const justOver = etaText({ remaining: 51.1, resetAt: null, samples }, 'live');
  assertEta(justOver, COLLECTING, 'remaining > last.r + 1 must be suppressed');
  assert.ok(!justOver.cls.includes('warn'), `just-over jump must not carry warn class, got: "${justOver.cls}"`);

  const atBoundary = etaText({ remaining: 51, resetAt: null, samples }, 'live');
  assert.strictEqual(atBoundary.cls, 'warn', 'remaining === last.r + 1 must still project');
  assert.match(atBoundary.text, /^Burn 20\.0%\/h · empty in ~/, `remaining === last.r + 1 must project empty in, got: ${atBoundary.text}`);

  const withinOne = etaText({ remaining: 50.5, resetAt: null, samples }, 'live');
  assert.strictEqual(withinOne.cls, 'warn', 'remaining within +1 of last sample must still project');
  assert.match(withinOne.text, /^Burn 20\.0%\/h · empty in ~/, `remaining within +1 must project empty in, got: ${withinOne.text}`);
}

// 9. Downward jump gate (e.g. stale live reading dropped below the last sample
//    without calling addSample): suppress fake ETA / "likely exhausted" when
//    remaining falls below last.r - 1, while preserving projection for <= 1 drop.
{
  const now = Date.now();
  const samples = [
    { t: now - 90 * MIN, r: 80 },
    { t: now - 30 * MIN, r: 50 },
  ];
  const snapshot = samples.map((s) => ({ ...s }));

  const dropped20 = etaText({ remaining: 20, resetAt: now + 10 * HOUR, samples }, 'live');
  assertEta(dropped20, COLLECTING, 'remaining dropping to 20 below 80->50 samples must be suppressed');
  assert.ok(!dropped20.text.includes('likely exhausted'), 'dropped remaining=20 must not report likely exhausted');

  const dropped10 = etaText({ remaining: 10, resetAt: now + 10 * HOUR, samples }, 'live');
  assertEta(dropped10, COLLECTING, 'remaining dropping to 10 below 80->50 samples must be suppressed');
  assert.ok(!dropped10.text.includes('likely exhausted'), 'dropped remaining=10 must not report likely exhausted');

  const atBoundary = etaText({ remaining: 49, resetAt: now + 10 * HOUR, samples }, 'live');
  assert.strictEqual(atBoundary.cls, 'warn', 'remaining === last.r - 1 must still project');
  assert.match(atBoundary.text, /^Burn 30\.0%\/h · empty in ~/, `remaining === last.r - 1 must project Burn 30.0%/h, got: ${atBoundary.text}`);

  const withinOne = etaText({ remaining: 49.5, resetAt: now + 10 * HOUR, samples }, 'live');
  assert.strictEqual(withinOne.cls, 'warn', 'remaining within -1 of last sample must still project');
  assert.match(withinOne.text, /^Burn 30\.0%\/h · empty in ~/, `remaining within -1 must project Burn 30.0%/h, got: ${withinOne.text}`);

  assert.deepStrictEqual(samples, snapshot, 'downward jump gate must not mutate stored samples');
}

console.log('test_eta_stale: ok');
