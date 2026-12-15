'use strict';
// Regression: a demo task (source 'claude', demo:true) must not overwrite or
// clear a real waiting_approval task from the same source in the capsule.
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const src = fs.readFileSync(path.join(__dirname, '..', 'src', 'capsule.js'), 'utf8');
const els = {};
const handlers = {};
const invoked = [];
const sandbox = {
  console,
  setInterval: () => 0,
  clearInterval() {},
  setTimeout: () => 0,
  clearTimeout() {},
  localStorage: { getItem: () => null },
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

handlers['task-update']({ payload: { source: 'claude', title: 'Real task', status: 'waiting_approval' } });
handlers['task-update']({ payload: { source: 'claude', title: 'Demo task', status: 'running', demo: true } });
assert.strictEqual(els.capTitle.textContent, 'Real task', 'demo must not overwrite real waiting task');
assert.strictEqual(els.capCount.textContent, '+1', 'real and demo tasks coexist');

handlers['task-clear']({ payload: { demo: true } });
assert.strictEqual(els.capTitle.textContent, 'Real task', 'demo clear must keep real task');
assert.strictEqual(els.capsule.className, 'capsule waiting_approval');
assert.strictEqual(els.capCount.textContent, '');
console.log('capsule demo isolation ok');
