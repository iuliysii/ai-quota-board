'use strict';
// Floating task capsule. Driven by "task-update" events from the local hook server
// (POST /task on 127.0.0.1:47831) or from demo mode in the board window.

const T = window.__TAURI__;
const invoke = (cmd, args) => (T ? T.core.invoke(cmd, args) : Promise.resolve(null)).catch(() => null);
const $ = (id) => document.getElementById(id);

const PRIORITY = { waiting_approval: 3, running: 2, completed: 1 };
const LABEL = { waiting_approval: 'Waiting for approval', running: 'Running', completed: 'Completed' };
const COMPLETED_TTL = 6000;
const RUNNING_TTL = 30 * 60 * 1000; // a running task with no update for 30 min is presumed dead
const WAITING_TTL = 2 * 60 * 60 * 1000; // waiting_approval is kept longest, but not forever
const MAX_TASKS = 32; // bound the table: hook sources are arbitrary strings
const TTL = { completed: COMPLETED_TTL, running: RUNNING_TTL, waiting_approval: WAITING_TTL };
const tasks = new Map(); // (real|demo):source -> task
const dismissed = new Set(); // taskId() snapshots suppressed by closing the capsule
let hideTimer = null;
let nextSeq = 0;

function taskId(t) {
  return JSON.stringify([t.demo ? 'demo' : 'real', t.source, t.status, t.title]);
}

function capsuleEnabled() {
  try { return JSON.parse(localStorage.getItem('qb.v1') || '{}')?.settings?.capsule !== false; } catch { return true; }
}

// Truncate by code point, not UTF-16 code unit: String.slice can split a
// surrogate pair (emoji etc.), leaving a lone surrogate that renders as �
// and making distinct sources collide as Map keys. Matches the backend's
// char-based clip in main.rs.
function clipCodePoints(str, max) {
  const chars = [...str];
  return chars.length <= max ? str : chars.slice(0, max).join('');
}

function maybeShow() {
  if (!tasks.size || !capsuleEnabled()) return;
  if (!dismissed.has(taskId(pick()))) {
    dismissed.clear();
    invoke('show_capsule');
  }
}

function upsert(t) {
  if (!t || !PRIORITY[t.status]) return;
  clearTimeout(hideTimer);
  hideTimer = null;
  const now = Date.now();
  const source = clipCodePoints(String(t.source || 'hook'), 32);
  const title = clipCodePoints(String(t.title || 'Untitled task'), 120);
  const isDemo = Boolean(t.demo);
  const key = `${isDemo ? 'demo' : 'real'}:${source}`; // real and demo namespaces are disjoint for any source
  const prev = tasks.get(key);
  if (!prev && tasks.size >= MAX_TASKS && !evictOne(t.status, isDemo)) return; // table full of higher-priority tasks
  const sameState = Boolean(prev && prev.status === t.status && prev.title === title);
  const since = sameState ? prev.since : now;
  const seq = sameState ? prev.seq : ++nextSeq;
  tasks.set(key, { ...t, demo: isDemo, source, title, since, seq, updatedAt: now });
  maybeShow();
  render();
}

// Make room for a new source: demo newcomers can only evict demo tasks; real
// newcomers evict demo tasks first, then real tasks. Within the same class,
// evict the oldest completed, then running, then waiting task, and a
// non-waiting newcomer never evicts a waiting_approval task.
function evictOne(incomingStatus, incomingDemo) {
  const passes = incomingDemo
    ? [{ demo: true, protectWaiting: true }]
    : [{ demo: true, protectWaiting: false }, { demo: false, protectWaiting: true }];
  for (const { demo, protectWaiting } of passes) {
    for (const status of ['completed', 'running', 'waiting_approval']) {
      if (protectWaiting && status === 'waiting_approval' && incomingStatus !== 'waiting_approval') break;
      let oldest = null;
      for (const [k, t] of tasks) {
        if (Boolean(t.demo) === demo && t.status === status && (!oldest || t.updatedAt < oldest[1].updatedAt)) {
          oldest = [k, t];
        }
      }
      if (oldest) { tasks.delete(oldest[0]); return true; }
    }
  }
  return false;
}

// Show the most urgent task: waiting_approval > running > completed, newest first.
function pick() {
  let best = null;
  for (const t of tasks.values()) {
    const d = best ? PRIORITY[t.status] - PRIORITY[best.status] : 1;
    if (d > 0 || (d === 0 && (t.since > best.since || (t.since === best.since && t.seq > best.seq)))) best = t;
  }
  return best;
}

function render() {
  const t = pick();
  const cap = $('capsule');
  if (!t) {
    cap.className = 'capsule idle';
    $('capTitle').textContent = 'Idle';
    $('capSub').textContent = 'No active tasks';
    $('capBar').style.width = '0%';
    $('capCount').textContent = '';
    return;
  }
  cap.className = `capsule ${t.status}`;
  $('capTitle').textContent = t.title; // textContent: hook input is never parsed as HTML
  const hasPct = typeof t.progress === 'number' && Number.isFinite(t.progress);
  const prog = hasPct ? Math.min(100, Math.max(0, t.progress)) : 0;
  const pct = t.status === 'running' && hasPct ? ` · ${Math.round(prog)}%` : '';
  $('capSub').textContent = `${t.source} · ${LABEL[t.status]}${pct}`;
  $('capBar').style.width = `${t.status === 'completed' ? 100 : prog}%`;
  $('capCount').textContent = tasks.size > 1 ? `+${tasks.size - 1}` : '';
}

function hideIfEmptySoon() {
  clearTimeout(hideTimer);
  hideTimer = setTimeout(() => {
    hideTimer = null;
    if (!tasks.size) invoke('hide_capsule');
  }, 1500);
}

// Expire stale tasks of every status so a crashed agent cannot pin the capsule forever.
setInterval(() => {
  const now = Date.now();
  let changed = false;
  for (const [k, t] of tasks) {
    if (now - (t.updatedAt ?? t.since) > (TTL[t.status] ?? RUNNING_TTL)) { tasks.delete(k); changed = true; }
  }
  if (changed) {
    render();
    if (!tasks.size) { dismissed.clear(); hideIfEmptySoon(); }
    else maybeShow();
  }
}, 1000);

$('capOpen').onclick = () => invoke('show_main');
$('capClose').onclick = () => {
  dismissed.clear();
  for (const t of tasks.values()) dismissed.add(taskId(t));
  invoke('hide_capsule');
};

if (T) {
  T.event.listen('task-update', (e) => upsert(e.payload));
  T.event.listen('task-clear', (e) => {
    for (const [k, t] of tasks) if (!e.payload?.demo || t.demo) tasks.delete(k);
    render();
    if (!tasks.size) { dismissed.clear(); hideIfEmptySoon(); }
    else maybeShow();
  });
  T.event.listen('capsule-visibility', (e) => {
    if (e.payload?.enabled === true) {
      dismissed.clear();
      if (tasks.size) {
        clearTimeout(hideTimer);
        hideTimer = null;
        render();
        invoke('show_capsule');
      }
    }
  });
}
render();
