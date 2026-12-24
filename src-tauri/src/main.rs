// AI Quota Board: minimal Tauri v2 backend.
// - Tray icon + popover window + floating task capsule
// - Local hook server on 127.0.0.1:47831 (loopback only, browser requests rejected,
//   POSTs require the per-launch token from the hook-token file, see docs/HOOKS_SETUP.md)
// - No cookie extraction, no provider key/token collection, no outbound network, zero telemetry
//
// Example (PowerShell):
//   $t = Get-Content "$env:LOCALAPPDATA\AIQuotaBoard\hook-token.txt"
//   Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/task -ContentType 'application/json' `
//     -Headers @{'X-QB-Token'=$t} -Body '{"source":"claude","title":"Refactor auth","status":"waiting_approval","progress":60}'
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_notification::NotificationExt;

const APP_TAG: &str = "ai-quota-board";
const HOOK_PORT: u16 = 47831;
const MAX_HEAD: usize = 8 * 1024;
const MAX_BODY: usize = 16 * 1024;
const MAX_CONNS: usize = 8;
const CONN_DEADLINE: Duration = Duration::from_secs(5);
const RATE_LIMIT_PER_MIN: usize = 600;
const AGY_TIMEOUT: Duration = Duration::from_secs(45);
const PROVIDERS: [&str; 4] = ["gemini", "antigravity", "claude", "codex"];
const STATUSES: [&str; 3] = ["running", "completed", "waiting_approval"];

static HOOK_OK: AtomicBool = AtomicBool::new(false);
static PINNED: AtomicBool = AtomicBool::new(false);
static FETCHING: AtomicBool = AtomicBool::new(false);
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
static LAST_HIDE: AtomicU64 = AtomicU64::new(0);
static SUPPRESS_BLUR_UNTIL: AtomicU64 = AtomicU64::new(0);
static CANCEL_FETCH: AtomicBool = AtomicBool::new(false);
static FETCH_GEN: AtomicU64 = AtomicU64::new(0);
static AGY_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RATE_WINDOW_START: AtomicU64 = AtomicU64::new(0);
static RATE_COUNT: AtomicUsize = AtomicUsize::new(0);
static HOOK_TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();
static PENDING_SHOW: AtomicBool = AtomicBool::new(false);
static INSTANCE_LOCK: OnceLock<std::fs::File> = OnceLock::new();
static FETCH_LOCK: Mutex<()> = Mutex::new(());
/// Where hooks can read the token from. FileWriteFailed and the EnvTooShort*
/// variants must stay distinct from EnvVar and File: collapsing them made the
/// UI misreport the active token source while hooks got 401.
enum HookTokenSource {
    EnvVar,
    File(PathBuf),
    FileWriteFailed(Option<PathBuf>),
    EnvTooShortFile(PathBuf),
    EnvTooShortFileWriteFailed(Option<PathBuf>),
}

static HOOK_TOKEN_FILE: std::sync::OnceLock<HookTokenSource> = std::sync::OnceLock::new();

// ---------- Hook token auth ----------
// A random per-launch token gates every POST. It is written to a file under the
// user's own profile (LOCALAPPDATA on Windows, which is ACL'd to the user), or
// taken from QB_HOOK_TOKEN if set (then no file is written). This stops other
// users / sandboxed processes / accidental local clients from forging tasks or
// quota; a malicious process already running as the same user can read the
// file, which is the same trust boundary as Jupyter-style token files.
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(n: usize) -> Option<String> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).ok()?;
    Some(hex_encode(&buf))
}

/// SHA-256 (FIPS 180-4), hand-rolled to avoid a crypto dependency for the
/// single-instance challenge proof. Verified against test vectors below.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (hi, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *hi = hi.wrapping_add(v);
        }
    }
    hex_encode(&h.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>())
}

fn token_eq(a: &str, b: &str) -> bool {
    // Constant-time over the longer length; length itself is not secret.
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0 && !a.is_empty()
}

fn hook_token_file_path() -> Option<PathBuf> {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return Some(Path::new(local.trim()).join("AIQuotaBoard").join("hook-token.txt"));
        }
    }
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).ok()?;
    Some(Path::new(&home).join(".ai-quota-board").join("hook-token.txt"))
}

fn app_data_dir() -> Option<PathBuf> {
    hook_token_file_path().and_then(|p| p.parent().map(Path::to_path_buf))
}

fn instance_lock_path() -> PathBuf {
    app_data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("instance.lock")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstanceLock {
    HeldByOther,
    Unavailable,
}

/// Exclusive process lock so a second launch cannot bind, rewrite the hook
/// token, or start a second tray while the first instance is still coming up.
fn open_instance_lock(path: &Path) -> Result<std::fs::File, InstanceLock> {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return Err(InstanceLock::Unavailable);
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| InstanceLock::Unavailable)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(InstanceLock::HeldByOther),
        Err(std::fs::TryLockError::Error(_)) => Err(InstanceLock::Unavailable),
    }
}

fn current_app() -> Option<AppHandle> {
    APP.get().cloned()
}

fn wait_for_app(budget: Duration) -> Option<AppHandle> {
    let start = Instant::now();
    loop {
        if let Some(app) = current_app() {
            return Some(app);
        }
        if start.elapsed() >= budget {
            return None;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn prefs_path() -> Option<PathBuf> {
    app_data_dir().map(|d| d.join("prefs.json"))
}

const LOW_QUOTA_PCT: f64 = 20.0;
const LOW_QUOTA_COOLDOWN_MS: u64 = 60 * 60 * 1000;
/// Dedupe window for repeated waiting_approval POSTs on the same source+title
/// key. Heartbeats within this window refresh last_seen_ms and stay suppressed;
/// a fresh waiting_approval after silence >= this window notifies again even if
/// the hook setup does not post an intermediate running status.
const WAITING_NOTIFY_DEDUPE_MS: u64 = 60 * 1000;
const NOTIFY_TEXT_MAX: usize = 80;
/// Cap the waiting-approval edge-trigger map. Hook titles are attacker-controlled
/// (any local process with the token) and were previously retained forever.
const MAX_WAITING_NOTIFY_KEYS: usize = 256;
/// Codex session scan: keep a bounded newest-file set, always inspect this many
/// newest logs, and keep going up to the hard cap if none of those had rate_limits.
const CODEX_KEEP_FILES: usize = 256;
const CODEX_SCAN_FILES: usize = 64;
const CODEX_SCAN_HARD_CAP: usize = 256;

/// Local tray prefs. Notifications default ON; missing or corrupt files keep that default.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Prefs {
    #[serde(default = "default_notifications_enabled")]
    notifications: bool,
}

fn default_notifications_enabled() -> bool {
    true
}

impl Default for Prefs {
    fn default() -> Self {
        Self { notifications: true }
    }
}

/// UTF-8 BOM is not whitespace in Rust, so `trim()` leaves it in place.
/// Windows Notepad and PowerShell 5 `Set-Content -Encoding UTF8` write one.
fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn parse_prefs(raw: &str) -> Prefs {
    serde_json::from_str::<Prefs>(strip_utf8_bom(raw)).unwrap_or_default()
}

/// Windows ERROR_ACCESS_DENIED (5), SHARING_VIOLATION (32), LOCK_VIOLATION (33)
/// and DELETE_PENDING (303) are typically transient: Defender, the search
/// indexer, or another reader opened the file without FILE_SHARE_DELETE.
#[cfg(windows)]
fn is_transient_file_lock(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32 | 33 | 303))
}

fn retry_transient_io<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(not(windows))]
    {
        op()
    }
    #[cfg(windows)]
    {
        let mut delay_ms = 10u64;
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) if is_transient_file_lock(&e) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    delay_ms = (delay_ms * 2).min(80);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn read_to_string_retry(path: &Path) -> std::io::Result<String> {
    retry_transient_io(|| std::fs::read_to_string(path))
}

fn load_prefs() -> Prefs {
    prefs_path()
        .and_then(|p| read_to_string_retry(&p).ok())
        .map(|s| parse_prefs(&s))
        .unwrap_or_default()
}

/// Write `body` to `path` via a sibling temp file, fsync, then rename over the
/// destination. Used for prefs.json and the hook-token file so a crash cannot
/// leave a half-written file, and so a later rewrite still replaces the old one.
fn atomic_write_file(path: &Path, body: &[u8]) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let tmp = path.with_file_name(format!("{name}.tmp"));
    let wrote = retry_transient_io(|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        Ok(())
    });
    if wrote.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if retry_transient_io(|| std::fs::rename(&tmp, path)).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

fn save_prefs(prefs: &Prefs) -> bool {
    let Some(path) = prefs_path() else { return false };
    let Some(parent) = path.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(body) = serde_json::to_string_pretty(prefs) else { return false };
    atomic_write_file(&path, body.as_bytes())
}

fn notify_clip(s: &str, max: usize) -> String {
    let clipped: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    let clipped = clipped.trim();
    if clipped.is_empty() { "Untitled".into() } else { clipped.into() }
}

fn provider_label(id: &str) -> &'static str {
    match id {
        "gemini" => "Gemini",
        "antigravity" => "Antigravity",
        "claude" => "Claude",
        "codex" => "Codex",
        _ => "Provider",
    }
}

fn task_notify_key(source: &str, title: &str) -> String {
    format!("{source}\0{title}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WaitingState {
    status: String,
    last_seen_ms: u64,
}

/// Edge-trigger with a dedupe window: notify when a task enters
/// waiting_approval, or when it posts waiting_approval again after being silent
/// for at least WAITING_NOTIFY_DEDUPE_MS.
fn should_notify_waiting(prev: Option<&WaitingState>, status: &str, now_ms: u64) -> bool {
    if status != "waiting_approval" {
        return false;
    }
    match prev {
        Some(p) if p.status == "waiting_approval" => {
            now_ms.saturating_sub(p.last_seen_ms) >= WAITING_NOTIFY_DEDUPE_MS
        }
        _ => true,
    }
}

/// Low-quota notify: skip the first observation, fire only on a drop through
/// 20%, and at most once per provider per cooldown window.
fn should_notify_low_quota(prev: Option<f64>, remaining: f64, last_notify_ms: Option<u64>, now: u64) -> bool {
    if !remaining.is_finite() || remaining > LOW_QUOTA_PCT {
        return false;
    }
    let Some(prev) = prev.filter(|p| p.is_finite()) else {
        return false;
    };
    if prev <= LOW_QUOTA_PCT {
        return false;
    }
    match last_notify_ms {
        Some(t) if now.saturating_sub(t) < LOW_QUOTA_COOLDOWN_MS => false,
        _ => true,
    }
}

struct NotifyRuntime {
    prefs: Prefs,
    waiting: HashMap<String, WaitingState>,
    quota_prev: HashMap<String, f64>,
    quota_last_notify: HashMap<String, u64>,
}

impl NotifyRuntime {
    fn load() -> Self {
        Self {
            prefs: load_prefs(),
            waiting: HashMap::new(),
            quota_prev: HashMap::new(),
            quota_last_notify: HashMap::new(),
        }
    }
}

static NOTIFY: OnceLock<Mutex<NotifyRuntime>> = OnceLock::new();

fn notify_runtime() -> &'static Mutex<NotifyRuntime> {
    NOTIFY.get_or_init(|| Mutex::new(NotifyRuntime::load()))
}

fn notifications_enabled() -> bool {
    notify_runtime()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .prefs
        .notifications
}

fn set_notifications_enabled(on: bool) -> bool {
    let mut st = notify_runtime().lock().unwrap_or_else(|e| e.into_inner());
    let prev = st.prefs.notifications;
    st.prefs.notifications = on;
    if save_prefs(&st.prefs) {
        on
    } else {
        // Disk write failed: keep the tray checkmark aligned with prefs.json.
        st.prefs.notifications = prev;
        prev
    }
}

/// Record the latest status and timestamp for a source+title key, evicting a
/// non-waiting entry first so a flood of unique titles cannot grow without bound.
fn remember_waiting_status(
    waiting: &mut HashMap<String, WaitingState>,
    key: String,
    status: String,
    now_ms: u64,
) {
    if !waiting.contains_key(&key) && waiting.len() >= MAX_WAITING_NOTIFY_KEYS {
        let victim = waiting
            .iter()
            .find(|(_, s)| s.status != "waiting_approval")
            .map(|(k, _)| k.clone())
            .or_else(|| {
                waiting
                    .iter()
                    .min_by_key(|(_, s)| s.last_seen_ms)
                    .map(|(k, _)| k.clone())
            });
        if let Some(v) = victim {
            waiting.remove(&v);
        }
    }
    waiting.insert(key, WaitingState { status, last_seen_ms: now_ms });
}

fn show_notification(app: &AppHandle, title: &str, body: &str) {
    let title = notify_clip(title, NOTIFY_TEXT_MAX);
    let body = notify_clip(body, 160);
    let _ = app.notification().builder().title(title).body(body).show();
}

fn maybe_notify_waiting(app: &AppHandle, task: &Task) {
    let key = task_notify_key(&task.source, &task.title);
    let now = now_ms();
    let fire = {
        let mut st = notify_runtime().lock().unwrap_or_else(|e| e.into_inner());
        let fire = st.prefs.notifications
            && should_notify_waiting(st.waiting.get(&key), &task.status, now);
        remember_waiting_status(&mut st.waiting, key, task.status.clone(), now);
        fire
    };
    if fire {
        let body = format!("{}: {}", notify_clip(&task.source, 32), notify_clip(&task.title, 120));
        show_notification(app, "Waiting for approval", &body);
    }
}

fn maybe_notify_low_quota(app: &AppHandle, provider: &str, remaining: f64) {
    if !PROVIDERS.contains(&provider) {
        return;
    }
    let fire = {
        let mut st = notify_runtime().lock().unwrap_or_else(|e| e.into_inner());
        let prev = st.quota_prev.get(provider).copied();
        let last = st.quota_last_notify.get(provider).copied();
        let fire = st.prefs.notifications && should_notify_low_quota(prev, remaining, last, now_ms());
        if remaining.is_finite() {
            st.quota_prev.insert(provider.to_string(), remaining);
        }
        if fire {
            st.quota_last_notify.insert(provider.to_string(), now_ms());
        }
        fire
    };
    if fire {
        let body = format!("{} is at {:.0}% remaining", provider_label(provider), remaining.clamp(0.0, 100.0));
        show_notification(app, "Low quota", &body);
    }
}

fn autostart_enabled(app: &AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

fn toggle_autostart(app: &AppHandle) -> bool {
    let currently = autostart_enabled(app);
    let result = if currently {
        app.autolaunch().disable()
    } else {
        app.autolaunch().enable()
    };
    if let Err(e) = result {
        eprintln!("autostart toggle failed: {e}");
    }
    autostart_enabled(app)
}

const MIN_HOOK_TOKEN_LEN: usize = 16;

#[derive(Debug, PartialEq, Eq)]
enum EnvHookToken {
    UnsetOrEmpty,
    TooShort,
    Valid(String),
}

impl EnvHookToken {
    fn into_valid(self) -> Option<String> {
        match self {
            Self::Valid(t) => Some(t),
            Self::UnsetOrEmpty | Self::TooShort => None,
        }
    }
}

fn classify_env_hook_token(raw: Option<&str>) -> EnvHookToken {
    let Some(trimmed) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return EnvHookToken::UnsetOrEmpty;
    };
    if trimmed.len() >= MIN_HOOK_TOKEN_LEN {
        EnvHookToken::Valid(trimmed.to_string())
    } else {
        EnvHookToken::TooShort
    }
}

fn env_hook_token() -> EnvHookToken {
    classify_env_hook_token(std::env::var("QB_HOOK_TOKEN").ok().as_deref())
}

fn normalize_token_text(raw: &str) -> Option<String> {
    let t = strip_utf8_bom(raw).trim();
    (t.len() >= MIN_HOOK_TOKEN_LEN).then_some(t.to_string())
}

fn read_token_file() -> Option<String> {
    let path = hook_token_file_path()?;
    let t = read_to_string_retry(&path).ok()?;
    normalize_token_text(&t)
}

/// Called only after this instance successfully bound the hook port, so a
/// second instance never clobbers the running instance's token file.
fn init_hook_token() {
    let env_too_short = match env_hook_token() {
        EnvHookToken::Valid(t) => {
            let _ = HOOK_TOKEN.set(t);
            // Env-managed token: remove any stale file so hooks don't read a dead token.
            if let Some(path) = hook_token_file_path() {
                let _ = std::fs::remove_file(path);
            }
            let _ = HOOK_TOKEN_FILE.set(HookTokenSource::EnvVar);
            return;
        }
        EnvHookToken::TooShort => true,
        EnvHookToken::UnsetOrEmpty => false,
    };
    let token = random_hex(32).unwrap_or_else(|| {
        // OS RNG failure is near-impossible; fall back to a hashed pid/time mix
        // rather than running unauthenticated.
        sha256_hex(format!("{}-{}-{:p}", std::process::id(), now_ms(), &HOOK_TOKEN).as_bytes())
    });
    let target = hook_token_file_path();
    let written = target.as_ref().is_some_and(|path| {
        let Some(parent) = path.parent() else { return false };
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
        // Write via temp + rename so a hook never reads a half-written token.
        atomic_write_file(path, token.as_bytes())
    });
    let source = match (env_too_short, written) {
        (false, true) => HookTokenSource::File(target.expect("written implies a target path")),
        (false, false) => HookTokenSource::FileWriteFailed(target),
        (true, true) => HookTokenSource::EnvTooShortFile(target.expect("written implies a target path")),
        (true, false) => HookTokenSource::EnvTooShortFileWriteFailed(target),
    };
    let _ = HOOK_TOKEN.set(token);
    let _ = HOOK_TOKEN_FILE.set(source);
}

fn cleanup_hook_token() {
    let path = match HOOK_TOKEN_FILE.get() {
        Some(HookTokenSource::File(p) | HookTokenSource::EnvTooShortFile(p)) => Some(p),
        _ => None,
    };
    if let (Some(path), Some(token)) = (path, HOOK_TOKEN.get()) {
        if read_to_string_retry(path)
            .ok()
            .and_then(|t| normalize_token_text(&t))
            .is_some_and(|t| token_eq(&t, token))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Fixed-window rate limit for hook POSTs (loopback only, so one bucket).
fn rate_limit_ok() -> bool {
    let now = now_ms();
    let start = RATE_WINDOW_START.load(Ordering::Relaxed);
    if now.saturating_sub(start) >= 60_000 {
        if RATE_WINDOW_START.compare_exchange(start, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            RATE_COUNT.store(0, Ordering::Relaxed);
        }
    }
    RATE_COUNT.fetch_add(1, Ordering::Relaxed) < RATE_LIMIT_PER_MIN
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn max_day_in_month(y: i64, mo: i64) -> i64 {
    match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses RFC 3339 / ISO 8601 UTC-offset timestamps ("2026-12-12T23:53:58Z",
/// "2026-12-12T23:53:58.123+08:00") into epoch milliseconds. No chrono dependency.
fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> {
        let slice = s.get(a..z)?;
        if !slice.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1970..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=max_day_in_month(y, mo)).contains(&d)
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=60).contains(&se)
    {
        return None;
    }
    let mut rest = &s[19..];
    let mut ms = 0i64;
    if let Some(r) = rest.strip_prefix('.') {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        ms = format!("{:0<3}", &r[..n.min(3)]).parse().ok()?;
        rest = &r[n..];
    }
    let offset_min: i64 = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits = rest[1..].replace(':', "");
            if digits.len() != 4 || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let oh = digits[..2].parse::<i64>().ok()?;
            let om = digits[2..].parse::<i64>().ok()?;
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 60 + om)
        }
    };
    // days_from_civil (H. Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = (if y2 >= 0 { y2 } else { y2 - 399 }) / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3_600 + mi * 60 + se - offset_min * 60;
    if secs <= 0 {
        return None;
    }
    Some(secs as u64 * 1000 + ms as u64)
}

/// Accepts epoch seconds, epoch milliseconds or an RFC 3339 string; returns epoch ms.
fn normalize_reset(v: &serde_json::Value) -> Option<u64> {
    let ms = match v {
        serde_json::Value::Number(n) => {
            let x = n.as_f64()?;
            if !x.is_finite() || x <= 0.0 {
                return None;
            }
            // < 1e11 can only be seconds (1e11 ms is 1973; 1e11 s is year 5138).
            if x < 1e11 { x * 1000.0 } else { x }
        }
        serde_json::Value::String(s) => parse_rfc3339_ms(s)? as f64,
        _ => return None,
    };
    // Reject epoch-zero placeholders and absurd far-future values (a quota
    // reset more than ~400 days out is a parse error, not a real window).
    let max_ms = now_ms() as f64 + 400.0 * 86_400_000.0;
    (ms > 31_536_000_000.0 && ms < max_ms).then_some(ms as u64)
}

/// Hook POST bodies are JSON. Windows Notepad / PowerShell 5 can prefix a UTF-8
/// BOM when the payload is saved to a file and then posted; serde_json rejects it.
fn parse_hook_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, serde_json::Error> {
    let body = body.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(body);
    serde_json::from_slice(body)
}

// ---------- Hook payloads ----------
#[derive(Deserialize)]
struct TaskIn {
    source: Option<String>,
    title: Option<String>,
    status: String,
    progress: Option<f64>,
}

#[derive(Serialize, Clone)]
struct Task {
    source: String,
    title: String,
    status: String,
    progress: Option<f64>,
    ts: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaIn {
    provider: String,
    remaining: f64,
    #[serde(default, alias = "reset_at")]
    reset_at: Option<serde_json::Value>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Quota {
    provider: String,
    remaining: f64,
    reset_at: Option<u64>,
    ts: u64,
}

fn clip(s: Option<String>, fallback: &str, max: usize) -> String {
    let s: String = s.unwrap_or_default().chars().filter(|c| !c.is_control()).take(max).collect();
    let s = s.trim();
    if s.is_empty() { fallback.into() } else { s.into() }
}

impl TaskIn {
    fn sanitize(self) -> Option<Task> {
        let status = self.status.trim().to_ascii_lowercase();
        if !STATUSES.contains(&status.as_str()) {
            return None;
        }
        Some(Task {
            source: clip(self.source, "hook", 32),
            title: clip(self.title, "Untitled task", 120),
            status,
            progress: self.progress.filter(|p| p.is_finite()).map(|p| p.clamp(0.0, 100.0)),
            ts: now_ms(),
        })
    }
}

// ---------- Hook server (std only, loopback) ----------
fn respond(s: &mut TcpStream, code: u16, body: &str) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write!(
        s,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()
}

fn route(method: &str, path: &str, query: &str, token: Option<&str>, body: &[u8], app: Option<&AppHandle>) -> (u16, String) {
    let bad = |m: &str| (400, format!(r#"{{"error":"{m}"}}"#));
    let ok = || (200, r#"{"ok":true}"#.to_string());
    // Every POST requires the per-launch hook token. GET /health stays open so
    // clients can probe, but reveals nothing beyond app/version and an optional
    // challenge proof (SHA-256 of token+nonce) for single-instance verification.
    if method == "POST" {
        let expected = HOOK_TOKEN.get().map(String::as_str).unwrap_or("");
        if !token.is_some_and(|t| token_eq(t, expected)) {
            return (401, r#"{"error":"missing or invalid X-QB-Token header (see docs/HOOKS_SETUP.md)"}"#.into());
        }
        if !rate_limit_ok() {
            return (429, r#"{"error":"rate limit exceeded"}"#.into());
        }
    }
    match (method, path) {
        ("GET", "/health") => {
            let nonce = query.split('&').find_map(|kv| kv.strip_prefix("nonce=")).unwrap_or("");
            let proof = if (16..=64).contains(&nonce.len()) && nonce.bytes().all(|c| c.is_ascii_alphanumeric()) {
                let token = HOOK_TOKEN.get().map(String::as_str).unwrap_or("");
                format!(r#","proof":"{}""#, sha256_hex(format!("{token}:{nonce}").as_bytes()))
            } else {
                String::new()
            };
            (
                200,
                format!(r#"{{"ok":true,"app":"{APP_TAG}","version":"{}"{proof}}}"#, env!("CARGO_PKG_VERSION")),
            )
        }
        ("POST", "/task") => {
            let Ok(t) = parse_hook_json::<TaskIn>(body) else {
                return bad("invalid JSON, expected {source,title,status,progress}");
            };
            let Some(task) = t.sanitize() else {
                return bad("status must be running, completed or waiting_approval");
            };
            let Some(app) = app else {
                return (503, r#"{"error":"app is still starting"}"#.into());
            };
            maybe_notify_waiting(app, &task);
            let _ = app.emit("task-update", &task);
            ok()
        }
        ("POST", "/quota") => {
            let Ok(q) = parse_hook_json::<QuotaIn>(body) else {
                return bad("invalid JSON, expected {provider,remaining,resetAt}");
            };
            let provider = q.provider.trim().to_ascii_lowercase();
            if !PROVIDERS.contains(&provider.as_str()) || !q.remaining.is_finite() {
                return bad("provider must be gemini, antigravity, claude or codex; remaining must be a number");
            }
            let Some(app) = app else {
                return (503, r#"{"error":"app is still starting"}"#.into());
            };
            let reset_at = q.reset_at.as_ref().and_then(normalize_reset);
            let out = Quota { provider, remaining: q.remaining.clamp(0.0, 100.0), reset_at, ts: now_ms() };
            let _ = app.emit("quota-update", &out);
            ok()
        }
        // Used by a second app instance to surface the running one (single instance).
        ("POST", "/show") => {
            if let Some(app) = app {
                show_main_at(app, None);
            } else {
                PENDING_SHOW.store(true, Ordering::SeqCst);
            }
            ok()
        }
        (_, "/health" | "/task" | "/quota" | "/show") => (405, r#"{"error":"method not allowed"}"#.into()),
        _ => (404, r#"{"error":"not found"}"#.into()),
    }
}

fn host_allowed(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let name = h.strip_suffix(&format!(":{HOOK_PORT}")).unwrap_or(&h);
    matches!(name, "127.0.0.1" | "localhost")
}

fn is_browser_header(name_lower: &str) -> bool {
    matches!(name_lower, "origin" | "referer")
        || name_lower.starts_with("sec-fetch-")
        || name_lower.starts_with("sec-ch-ua")
        || name_lower.starts_with("access-control-request-")
}

struct ParsedHeaders<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    token: Option<&'a str>,
    len: usize,
    browser: bool,
    host_ok: bool,
    host_missing: bool,
    bad_request: Option<&'static str>,
    chunked: bool,
}

fn parse_http_headers(head: &str) -> ParsedHeaders<'_> {
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let mut req = req_line.split(' ');
    let (Some(method), Some(raw_path), Some(version), None) = (req.next(), req.next(), req.next(), req.next()) else {
        return ParsedHeaders {
            method: "",
            path: "",
            query: "",
            token: None,
            len: 0,
            browser: false,
            host_ok: true,
            host_missing: false,
            bad_request: Some("malformed HTTP request line"),
            chunked: false,
        };
    };
    if method.is_empty() || !raw_path.starts_with('/') || !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return ParsedHeaders {
            method: "",
            path: "",
            query: "",
            token: None,
            len: 0,
            browser: false,
            host_ok: true,
            host_missing: false,
            bad_request: Some("unsupported HTTP request line"),
            chunked: false,
        };
    }
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or_default()),
        None => (raw_path.split('#').next().unwrap_or_default(), ""),
    };
    let (mut len, mut has_len, mut browser, mut host_ok, mut host_count, mut chunked) = (0usize, false, false, true, 0usize, false);
    let mut token: Option<&str> = None;
    let mut bad_request = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            bad_request = Some("malformed HTTP header");
            break;
        };
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            bad_request = Some("empty HTTP header name");
            break;
        }
        if is_browser_header(&key) {
            browser = true;
        }
        match key.as_str() {
            "content-length" => {
                if has_len {
                    bad_request = Some("duplicate Content-Length header");
                    break;
                }
                has_len = true;
                let Ok(n) = v.trim().parse::<usize>() else {
                    bad_request = Some("invalid Content-Length header");
                    break;
                };
                len = n;
            }
            "transfer-encoding" => {
                chunked |= !v.trim().eq_ignore_ascii_case("identity");
            }
            "host" => {
                host_count += 1;
                host_ok &= host_allowed(v);
            }
            "x-qb-token" => {
                if token.is_some() {
                    bad_request = Some("duplicate X-QB-Token header");
                    break;
                }
                token = Some(v.trim());
            }
            _ => {}
        }
    }

    if bad_request.is_none() && (host_count > 1 || (version == "HTTP/1.1" && host_count == 0)) {
        bad_request = Some("missing or duplicate Host header");
    }

    ParsedHeaders {
        method,
        path,
        query,
        token,
        len,
        browser,
        host_ok,
        host_missing: version == "HTTP/1.1" && host_count == 0,
        bad_request,
        chunked,
    }
}

fn handle_conn(mut s: TcpStream) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let started = Instant::now();
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if started.elapsed() > CONN_DEADLINE {
            return respond(&mut s, 408, r#"{"error":"request timeout"}"#);
        }
        let n = match s.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return respond(&mut s, 408, r#"{"error":"request timeout"}"#);
            }
            Err(e) => return Err(e),
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let end = i + 4;
            if end > MAX_HEAD {
                return respond(&mut s, 413, r#"{"error":"headers too large"}"#);
            }
            break end;
        }
        if buf.len() > MAX_HEAD {
            return respond(&mut s, 413, r#"{"error":"headers too large"}"#);
        }
    };
    let Ok(head) = std::str::from_utf8(&buf[..head_end - 4]) else {
        return respond(&mut s, 400, r#"{"error":"invalid header encoding"}"#);
    };
    let h = parse_http_headers(head);
    if h.browser || !h.host_ok {
        return respond(&mut s, 403, r#"{"error":"browser requests are rejected"}"#);
    }
    if let Some(msg) = h.bad_request {
        let _ = h.host_missing;
        return respond(&mut s, 400, &format!(r#"{{"error":"{msg}"}}"#));
    }
    if h.chunked {
        return respond(&mut s, 411, r#"{"error":"chunked bodies are not supported, send Content-Length"}"#);
    }
    if h.len > MAX_BODY {
        return respond(&mut s, 413, r#"{"error":"body too large"}"#);
    }
    let mut body = buf[head_end..].to_vec();
    if body.len() > h.len {
        body.truncate(h.len);
    }
    while body.len() < h.len {
        if started.elapsed() > CONN_DEADLINE {
            return respond(&mut s, 408, r#"{"error":"request timeout"}"#);
        }
        let need = (h.len - body.len()).min(chunk.len());
        let n = match s.read(&mut chunk[..need]) {
            Ok(0) => return respond(&mut s, 400, r#"{"error":"incomplete request body"}"#),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return respond(&mut s, 408, r#"{"error":"request timeout"}"#);
            }
            Err(e) => return Err(e),
        };
        body.extend_from_slice(&chunk[..n]);
    }
    // Health can be answered as soon as the token exists. /show during setup
    // records PENDING_SHOW instead of waiting, so a second instance is not
    // blocked for the whole connection deadline. Other POSTs wait briefly.
    let app = if h.method == "POST" && h.path != "/show" {
        wait_for_app(CONN_DEADLINE.saturating_sub(started.elapsed()))
    } else {
        current_app()
    };
    let (code, msg) = route(h.method, h.path, h.query, h.token, &body, app.as_ref());
    respond(&mut s, code, &msg)
}

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve(listener: TcpListener) {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(_) => {
                // Avoid a hot loop if accept() keeps failing.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        // Cap concurrent connections so a misbehaving local client can't spawn unbounded threads.
        if ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
            ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            continue;
        }
        let guard = ConnGuard;
        let _ = std::thread::Builder::new().name("hook-conn".into()).spawn(move || {
            let _guard = guard;
            let _ = handle_conn(stream);
        });
    }
}

/// Tiny HTTP client for talking to an already-running instance on the hook port.
fn hook_client(method: &str, path: &str, token: Option<&str>) -> Option<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], HOOK_PORT));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    let auth = token.map(|t| format!("X-QB-Token: {t}\r\n")).unwrap_or_default();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{HOOK_PORT}\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n").ok()?;
    let mut out = Vec::new();
    s.take(8192).read_to_end(&mut out).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Single-instance check that cannot be spoofed by whatever process happens to
/// hold the port: the peer must prove it holds the hook token (challenge
/// response) before we send the token itself in POST /show. Returns true only
/// if a verified instance was asked to show itself.
fn show_verified_peer() -> bool {
    let Some(token) = env_hook_token().into_valid().or_else(read_token_file) else { return false };
    let Some(nonce) = random_hex(16) else { return false };
    let Some(resp) = hook_client("GET", &format!("/health?nonce={nonce}"), None) else { return false };
    let expected = format!(r#""proof":"{}""#, sha256_hex(format!("{token}:{nonce}").as_bytes()));
    if !(resp.starts_with("HTTP/1.") && resp.contains(" 200 ") && resp.contains(&expected)) {
        return false;
    }
    hook_client("POST", "/show", Some(&token)).is_some_and(|r| r.contains(" 200 "))
}

/// Retry the challenge while the first instance is still writing its token or
/// starting the accept loop. A single attempt used to miss that window and let
/// the second process continue into Tauri.
fn wait_for_verified_peer(attempts: u32, delay: Duration) -> bool {
    for i in 0..attempts {
        if show_verified_peer() {
            return true;
        }
        if i + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    false
}

// ---------- Window helpers ----------
fn place_near(w: &WebviewWindow, p: PhysicalPosition<f64>) {
    let (ww, wh) = w.outer_size().map(|s| (s.width as i32, s.height as i32)).unwrap_or((380, 580));
    let (px, py) = (p.x as i32, p.y as i32);
    let (mut x, mut y) = (px - ww / 2, py - wh - 12);
    if let Ok(mons) = w.available_monitors() {
        let hit = mons
            .iter()
            .find(|m| {
                let (mp, ms) = (m.position(), m.size());
                px >= mp.x && px < mp.x + ms.width as i32 && py >= mp.y && py < mp.y + ms.height as i32
            })
            .cloned()
            .or_else(|| w.primary_monitor().ok().flatten())
            .or_else(|| mons.into_iter().next());
        if let Some(m) = hit {
            let (mp, ms) = (m.position(), m.size());
            let (mw, mh) = (ms.width as i32, ms.height as i32);
            x = x.min(mp.x + mw - ww - 8).max(mp.x + 8);
            if y < mp.y {
                y = py + 12; // taskbar at the top
            }
            // Keep the whole popover on this monitor (left/right taskbars, small screens).
            y = y.min(mp.y + mh - wh - 8).max(mp.y + 8);
        }
    }
    let _ = w.set_position(PhysicalPosition::new(x, y));
}

fn show_main_at(app: &AppHandle, pos: Option<PhysicalPosition<f64>>) {
    let Some(w) = app.get_webview_window("main") else { return };
    SUPPRESS_BLUR_UNTIL.store(now_ms() + 300, Ordering::Relaxed);
    match pos {
        Some(p) => place_near(&w, p),
        None => {
            let _ = w.center();
        }
    }
    let _ = w.show();
    let _ = w.unminimize();
    let _ = w.set_focus();
}

fn hide_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
        LAST_HIDE.store(now_ms(), Ordering::Relaxed);
    }
}

fn toggle_main(app: &AppHandle, pos: PhysicalPosition<f64>) {
    let Some(w) = app.get_webview_window("main") else { return };
    if w.is_visible().unwrap_or(false) {
        hide_main_window(app);
    } else if now_ms().saturating_sub(LAST_HIDE.load(Ordering::Relaxed)) > 300 {
        // Skip if the popover was just hidden by the blur caused by this same tray click.
        show_main_at(app, Some(pos));
    }
}

fn show_capsule_window(app: &AppHandle) {
    let Some(c) = app.get_webview_window("capsule") else { return };
    if c.is_visible().unwrap_or(false) {
        return;
    }
    let main = app.get_webview_window("main");
    let main_visible = main.as_ref().map(|m| m.is_visible().unwrap_or(false)).unwrap_or(false);
    SUPPRESS_BLUR_UNTIL.store(now_ms() + 400, Ordering::Relaxed);
    let _ = c.show();
    if main_visible {
        if let Some(m) = main {
            let _ = m.set_focus();
        }
    }
}

// ---------- Live quota (opt-in, off by default in the UI) ----------
// Sources, safest first:
// 1. `agy usage` — the official Antigravity CLI quota command, run locally in the
//    user's own signed-in session. The app itself makes no network requests and
//    never sees credentials; agy talks to Google on its own behalf.
// 2. Codex CLI session logs ($CODEX_HOME or ~/.codex/sessions/**/*.jsonl) — read-only
//    local files; the last account-level `rate_limits` event (`limit_id` missing or
//    `"codex"`) carries used_percent + reset time. Per-model buckets are ignored.
// No browser cookies, no provider key/token reading, nothing leaves the device from here.

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct LiveQuota {
    remaining: f64,
    reset_at_ms: Option<u64>,
    detail: String,
    source: String,
    stale: bool,
}

/// One quota window (e.g. 5h or weekly) of one pool.
#[derive(Clone, Debug)]
struct Win {
    label: String,
    remaining: f64,
    reset_ms: Option<u64>,
    note: &'static str,
}

/// Builds a card from the window shown on the ring plus the other windows listed in the detail line.
fn live_card(name: &str, ring: &Win, others: &[&Win], source: &str, stale: bool) -> LiveQuota {
    let mut parts = vec![format!("{name} {}{}", ring.label, ring.note)];
    for o in others {
        parts.push(format!("{} {:.0}% left{}", o.label, o.remaining, o.note));
    }
    parts.push(source.to_string());
    LiveQuota { remaining: ring.remaining, reset_at_ms: ring.reset_ms, detail: parts.join(" · "), source: source.into(), stale }
}

/// The window that actually limits usage (lowest remaining), and the rest.
fn binding<'a>(a: Option<&'a Win>, b: Option<&'a Win>) -> Option<(&'a Win, Vec<&'a Win>)> {
    match (a, b) {
        (Some(a), Some(b)) if b.remaining < a.remaining => Some((b, vec![a])),
        (Some(a), Some(b)) => Some((a, vec![b])),
        (Some(x), None) | (None, Some(x)) => Some((x, vec![])),
        (None, None) => None,
    }
}

/// Resolution order: QB_AGY env (handled by caller), then known absolute
/// install paths, and only finally the bare `agy` name via PATH — a bare name
/// first would let any writable PATH directory shadow the real CLI.
fn agy_candidates() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        v.push(format!(r"{local}\Programs\Antigravity\agy.exe"));
        v.push(format!(r"{local}\Programs\Antigravity\bin\agy.exe"));
        v.push(format!(r"{local}\Programs\AntigravityCLI\agy.exe"));
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        v.push(format!(r"{pf}\AntigravityCLI\agy.exe"));
        v.push(format!(r"{pf}\Antigravity\agy.exe"));
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        v.push(format!(r"{home}\.local\bin\agy.exe"));
    }
    v.push("agy".into());
    v.push("agy.cmd".into());
    let mut seen = std::collections::HashSet::new();
    v.retain(|c| seen.insert(c.to_ascii_lowercase()));
    v
}

/// Collects a pipe incrementally so partial output survives even if a grandchild
/// process keeps the pipe open after the direct child exits.
fn spawn_reader<R: Read + Send + 'static>(r: Option<R>) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut r) = r {
        let b = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut g = b.lock().unwrap_or_else(|e| e.into_inner());
                        if g.len() < 1 << 20 {
                            g.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
        });
    }
    buf
}

struct CmdOut {
    success: bool,
    timed_out: bool,
    cancelled: bool,
    stdout: String,
    stderr: String,
}

/// Absolute path to Windows `taskkill.exe`. A bare `taskkill` would search
/// PATH and could run a planted binary; SystemRoot is preferred, with
/// `C:\Windows` when the env var is unset or empty.
fn taskkill_exe_from(system_root: Option<&str>) -> String {
    let root = system_root
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(r"C:\Windows")
        .trim_end_matches(['\\', '/']);
    format!(r"{root}\System32\taskkill.exe")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn taskkill_exe() -> String {
    taskkill_exe_from(std::env::var("SystemRoot").ok().as_deref())
}

/// Kills a process tree by PID. taskkill itself gets a hard 3s budget so a
/// hung taskkill cannot wedge the fetch thread (or app shutdown) forever.
fn kill_pid_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        if let Ok(mut tk) = std::process::Command::new(taskkill_exe())
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match tk.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = tk.kill();
                        let _ = tk.wait();
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pid;
}

fn kill_process_tree(child: &mut std::process::Child) {
    kill_pid_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Cancels an in-flight quota fetch: flags the worker and kills the agy tree.
fn cancel_fetch_now() {
    let pid = {
        let _guard = FETCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        CANCEL_FETCH.store(true, Ordering::SeqCst);
        AGY_PID.load(Ordering::SeqCst)
    };
    if pid != 0 {
        kill_pid_tree(pid);
    }
}

fn run_with_timeout(cmd: &mut std::process::Command, timeout: Duration) -> std::io::Result<CmdOut> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    AGY_PID.store(child.id(), Ordering::SeqCst);
    let so = spawn_reader(child.stdout.take());
    let se = spawn_reader(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let (status, timed_out, cancelled) = loop {
        match child.try_wait()? {
            Some(st) => break (Some(st), false, false),
            None if CANCEL_FETCH.load(Ordering::SeqCst) => {
                kill_process_tree(&mut child);
                break (None, false, true);
            }
            None if Instant::now() >= deadline => {
                kill_process_tree(&mut child);
                break (None, true, false);
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    AGY_PID.store(0, Ordering::SeqCst);
    // Give the reader threads a moment to drain; don't block forever on inherited pipes.
    let grace = Instant::now() + Duration::from_secs(1);
    while (Arc::strong_count(&so) > 1 || Arc::strong_count(&se) > 1) && Instant::now() < grace {
        std::thread::sleep(Duration::from_millis(20));
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    Ok(CmdOut { success: status.map(|s| s.success()).unwrap_or(false), timed_out, cancelled, stdout: take(&so), stderr: take(&se) })
}

/// Strips ANSI CSI (`\x1b[...`) and OSC (`\x1b]...`) escape sequences from CLI output.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.peek().copied() {
            Some('[') => {
                it.next();
                for ch in it.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                while let Some(ch) = it.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            Some(_) => {
                it.next();
            }
            None => {}
        }
    }
    out
}

/// True for Windows drive paths (`C:\...` / `C:/...`), UNC, and Unix home paths.
/// Drive letter and `Users`/`Home` matching is case-insensitive so
/// `c:/users/name/...` is redacted the same way as `C:\Users\name\...`.
fn looks_like_fs_path(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if lower.starts_with('/') || token.starts_with("\\\\") || lower.starts_with("//") {
        return true;
    }
    let b = token.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') {
        return true;
    }
    lower.contains("/home/")
        || lower.contains("/users/")
        || lower.contains("\\home\\")
        || lower.contains("\\users\\")
        || lower.contains("/users\\")
        || lower.contains("\\users/")
}

/// Replaces path-looking tokens with <path> so error text that gets shown and
/// persisted in localStorage never carries the user's directory layout.
fn redact_paths(line: &str) -> String {
    line.split_whitespace()
        .map(|tok| {
            let t = tok.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | ','));
            if looks_like_fs_path(t) { "<path>" } else { tok }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Picks one human-readable line out of noisy CLI output (agy prints glog lines on stderr).
fn summarize_error(stdout: &str, stderr: &str) -> String {
    let is_noise = |l: &str| {
        let b = l.as_bytes();
        let glog = b.len() > 5 && matches!(b[0], b'I' | b'W' | b'E' | b'F') && b[1..5].iter().all(u8::is_ascii_digit);
        glog || l.starts_with('|') || l.starts_with("Wraps:") || l.starts_with("Error types:") || l.starts_with("(1)") || l.starts_with("--")
    };
    let all: Vec<&str> = stderr.lines().chain(stdout.lines()).map(str::trim).filter(|l| !l.is_empty() && !is_noise(l)).collect();
    let line = all
        .iter()
        .rev()
        .find(|l| {
            let l = l.to_ascii_lowercase();
            l.starts_with("error") || l.starts_with("failed") || l.contains("error:")
        })
        .or(all.last())
        .copied()
        .unwrap_or("no output");
    let line = redact_paths(line);
    let mut out: String = line.chars().take(160).collect();
    if line.chars().count() > 160 {
        out.push('…');
    }
    out
}

fn exec_agy_bin(bin: &str) -> Result<CmdOut, std::io::Error> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("usage");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    run_with_timeout(&mut cmd, AGY_TIMEOUT)
}

fn eval_agy_output(out: CmdOut) -> Result<String, String> {
    if out.cancelled {
        return Err("cancelled".into());
    }
    if out.timed_out {
        return Err(format!("agy usage timed out after {}s", AGY_TIMEOUT.as_secs()));
    }
    let clean_stdout = strip_ansi(&out.stdout);
    let clean_stderr = strip_ansi(&out.stderr);
    if out.success && !parse_agy_pools(&clean_stdout).is_empty() {
        return Ok(clean_stdout);
    }
    let lower = format!("{clean_stdout}\n{clean_stderr}").to_ascii_lowercase();
    if ["sign in", "sign-in", "signin", "log in", "not logged in", "unauthenticated", "not authenticated"]
        .iter()
        .any(|k| lower.contains(k))
    {
        return Err("agy not signed in (open Antigravity CLI once to sign in)".into());
    }
    if out.success {
        return Err(format!("unrecognized `agy usage` output: {}", summarize_error(&clean_stdout, &clean_stderr)));
    }
    Err(format!("agy usage failed: {}", summarize_error(&clean_stdout, &clean_stderr)))
}

fn run_agy_usage() -> Result<String, String> {
    if let Ok(p) = std::env::var("QB_AGY") {
        let custom = p.trim();
        if !custom.is_empty() {
            let out = exec_agy_bin(custom).map_err(|e| format!("QB_AGY failed to start: {}", redact_paths(&e.to_string())))?;
            return eval_agy_output(out);
        }
    }
    for cand in agy_candidates() {
        if (cand.contains('\\') || cand.contains('/')) && !Path::new(&cand).is_file() {
            continue;
        }
        let out = match exec_agy_bin(&cand) {
            Ok(o) => o,
            // Not installed at this location: try the next candidate.
            Err(_) => continue,
        };
        // The first candidate that actually ran decides the result; don't re-run agy N times.
        return eval_agy_output(out);
    }
    Err("agy CLI not found (install Antigravity CLI, add it to PATH or set QB_AGY)".into())
}

/// Splits a table row on tabs, pipe delimiters (`|` / `│`), or runs of 2+ spaces.
/// Unicode spaces (NBSP etc.) are normalized first so localized CLI output parses.
fn split_cols(line: &str) -> Vec<String> {
    let normalized: String = line
        .chars()
        .map(|c| if matches!(c, '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}') { ' ' } else { c })
        .collect();
    let line = normalized.as_str();
    let raw: Vec<&str> = if line.contains('\t') {
        line.split('\t').collect()
    } else if line.contains('|') || line.contains('│') {
        line.split(['|', '│']).collect()
    } else {
        line.split("  ").collect()
    };
    raw.into_iter().map(str::trim).filter(|c| !c.is_empty()).map(String::from).collect()
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// Substring match that requires non-alphanumeric boundaries, so `5h` does not
/// hit `15h` / `5hr` and `7 day` does not hit `17 day`.
fn has_bounded_token(hay: &str, needle: &str) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    let mut i = 0;
    while i + n.len() <= h.len() {
        if h[i..i + n.len()] == *n {
            let before_ok = i == 0 || !is_token_byte(h[i - 1]);
            let after = i + n.len();
            let after_ok = after == h.len() || !is_token_byte(h[after]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn window_kind(label: &str) -> Option<&'static str> {
    let l = label.to_ascii_lowercase();
    if has_bounded_token(&l, "weekly")
        || has_bounded_token(&l, "week")
        || has_bounded_token(&l, "7 days")
        || has_bounded_token(&l, "7 day")
        || has_bounded_token(&l, "7-days")
        || has_bounded_token(&l, "7-day")
    {
        Some("weekly")
    } else if [
        "five hours",
        "five hour",
        "five-hours",
        "five-hour",
        "5 hours",
        "5 hour",
        "5-hours",
        "5-hour",
        "5hrs",
        "5hr",
        "5h",
    ]
    .iter()
    .any(|k| has_bounded_token(&l, k))
    {
        Some("5h")
    } else {
        None
    }
}

fn extract_trailing_pct(col: &str) -> Option<(&str, f64)> {
    let trimmed = col.trim();
    let without_pct = trimmed.strip_suffix('%')?.trim_end();
    // char_indices + len_utf8: a byte offset +1 would slice inside a multi-byte
    // whitespace char (e.g. NBSP) and panic.
    let split_idx = without_pct
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let prefix = without_pct[..split_idx].trim();
    let num_str = without_pct[split_idx..].trim();
    let pct = num_str.parse::<f64>().ok().filter(|x| x.is_finite())?;
    Some((prefix, pct))
}

fn parse_reset_col(col: &str) -> Option<u64> {
    normalize_reset(&serde_json::Value::String(col.to_string()))
        .or_else(|| col.split_whitespace().next().and_then(|tok| normalize_reset(&serde_json::Value::String(tok.to_string()))))
}

type Pools = std::collections::HashMap<(&'static str, &'static str), Win>;

// Parse lines like:
// Gemini Models\tWeekly Limit Remaining\t81%\t2026-12-12T23:53:58Z
// Claude and GPT Models\tFive Hour Limit Remaining\t40%\t2026-12-09T03:10:00Z
fn parse_agy_pools(text: &str) -> Pools {
    let clean = strip_ansi(text);
    let clean = strip_utf8_bom(&clean);
    let mut pools = Pools::new();
    for line in clean.lines() {
        let cols = split_cols(line);
        // Locate the percentage column (either standalone "81%" or trailing "Remaining 81%").
        let Some((pi, prefix, pct)) = cols.iter().enumerate().find_map(|(i, c)| {
            let (pref, pct) = extract_trailing_pct(c)?;
            Some((i, pref, pct))
        }) else {
            continue;
        };
        if pi < 1 || (pi < 2 && prefix.is_empty()) {
            continue;
        }
        let g = cols[0].to_ascii_lowercase();
        let group = if g.contains("gemini") {
            "gemini"
        } else if g.contains("claude") || g.contains("gpt") {
            "claude_gpt"
        } else {
            continue;
        };
        let mut label_parts: Vec<&str> = cols[1..pi].iter().map(String::as_str).collect();
        if !prefix.is_empty() {
            label_parts.push(prefix);
        }
        let Some(window) = window_kind(&label_parts.join(" ")) else { continue };
        // Semantic check: "Used 19%" must become 81% remaining, never silently
        // read as 19% remaining. A label with neither (or both) keywords is
        // rejected outright instead of guessed.
        let label_lc = label_parts.join(" ").to_ascii_lowercase();
        // Bounded tokens: `contains("used")` matched `unused`, and `left` matched `leftover`.
        let is_used = has_bounded_token(&label_lc, "used") || has_bounded_token(&label_lc, "usage");
        let is_remaining = ["remaining", "left", "available"].iter().any(|k| has_bounded_token(&label_lc, k));
        let remaining = match (is_used, is_remaining) {
            (true, false) => 100.0 - pct.clamp(0.0, 100.0),
            (false, true) => pct.clamp(0.0, 100.0),
            _ => continue,
        };
        let reset_ms = cols.get(pi + 1).and_then(|r| parse_reset_col(r));
        let label = if window == "weekly" { "weekly" } else { "5h" };
        let cand = Win { label: label.into(), remaining, reset_ms, note: "" };
        match pools.get(&(group, window)) {
            Some(prev) if prev.remaining <= cand.remaining => {}
            _ => {
                pools.insert((group, window), cand);
            }
        }
    }
    pools
}

fn agy_cards(text: &str) -> (serde_json::Map<String, serde_json::Value>, serde_json::Map<String, serde_json::Value>) {
    let pools = parse_agy_pools(text);
    let get = |g: &'static str, w: &'static str| pools.get(&(g, w));
    let mut out = serde_json::Map::new();
    let mut errors = serde_json::Map::new();
    let mut put = |id: &str, card: Option<LiveQuota>, missing: &str| match card {
        Some(c) => {
            out.insert(id.into(), serde_json::to_value(c).unwrap_or_default());
        }
        None => {
            errors.insert(id.into(), missing.into());
        }
    };
    // Gemini card: whichever Gemini Models window is lower is the real limit.
    put(
        "gemini",
        binding(get("gemini", "5h"), get("gemini", "weekly")).map(|(r, o)| live_card("Gemini", r, &o, "agy usage", false)),
        "no Gemini Models rows in `agy usage` output",
    );
    // Antigravity card: whichever Claude/GPT window is lower is the real limit.
    put(
        "antigravity",
        binding(get("claude_gpt", "5h"), get("claude_gpt", "weekly"))
            .map(|(r, o)| live_card("Claude/GPT", r, &o, "agy usage", false)),
        "no Claude/GPT rows in `agy usage` output",
    );
    // Claude card: Claude/GPT weekly ring (native Claude Code has no local quota file;
    // this is the Claude pool spent through Antigravity).
    put(
        "claude",
        get("claude_gpt", "weekly").map(|r| live_card("Claude/GPT", r, &get("claude_gpt", "5h").into_iter().collect::<Vec<_>>(), "agy usage", false)),
        "no Claude/GPT weekly row in `agy usage` output",
    );
    (out, errors)
}

fn codex_sessions_root() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("CODEX_HOME") {
        if !h.trim().is_empty() {
            return Some(PathBuf::from(h.trim()).join("sessions"));
        }
    }
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).ok()?;
    Some(Path::new(&home).join(".codex").join("sessions"))
}

fn codex_window_label(w: &serde_json::Value) -> String {
    match w["window_minutes"].as_u64() {
        Some(300) => "5h".into(),
        Some(10080) => "weekly".into(),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m}m"),
        _ => "window".into(),
    }
}

/// One Codex rate-limit window. Supports both `resets_at` (epoch seconds, newer CLI)
/// and `resets_in_seconds` (relative to the event timestamp, older CLI).
fn codex_window(w: &serde_json::Value, event_ms: u64, now: u64) -> Option<Win> {
    let used = w["used_percent"].as_f64().filter(|u| u.is_finite())?;
    let reset_ms = w.get("resets_at").and_then(normalize_reset).or_else(|| {
        if event_ms == 0 {
            return None;
        }
        w["resets_in_seconds"]
            .as_f64()
            .filter(|s| s.is_finite() && *s >= 0.0 && *s <= 365.0 * 86_400.0)
            .and_then(|s| event_ms.checked_add((s * 1000.0) as u64))
    });
    let label = codex_window_label(w);
    match reset_ms {
        // The window has rolled over since the last Codex run: the quota is full again.
        Some(r) if r <= now => Some(Win { label, remaining: 100.0, reset_ms: None, note: " (reset since last run)" }),
        _ => Some(Win { label, remaining: (100.0 - used).clamp(0.0, 100.0), reset_ms, note: "" }),
    }
}

/// Older Codex logs omit `limit_id`; current account snapshots use `"codex"`.
/// Other families (`codex_bengalfox`, `codex_other`, `premium`, …) are separate
/// buckets and can sit at 0% used while the account window is nearly exhausted.
fn codex_is_account_rate_limit(rl: &serde_json::Value) -> bool {
    match rl.get("limit_id") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(id)) => {
            let id = id.trim();
            id.is_empty() || id.eq_ignore_ascii_case("codex")
        }
        _ => false,
    }
}

fn parse_codex_line_with_ts(line: &str, file_mtime_ms: u64, now: u64) -> Option<(u64, LiveQuota)> {
    let line = line.trim_start_matches('\u{feff}');
    if !line.contains("\"rate_limits\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let rl = [&v["payload"]["rate_limits"], &v["rate_limits"], &v["payload"]["info"]["rate_limits"]]
        .into_iter()
        .find(|x| x.is_object())?;
    if !codex_is_account_rate_limit(rl) {
        return None;
    }
    // A future event timestamp (clock skew, copied file, forged log) must not
    // win "newest" forever: fall back to the file mtime, clamped to now.
    let event_ms = v["timestamp"]
        .as_str()
        .and_then(parse_rfc3339_ms)
        .filter(|ts| *ts <= now + 300_000)
        .unwrap_or_else(|| file_mtime_ms.min(now));
    let primary = codex_window(&rl["primary"], event_ms, now);
    let secondary = codex_window(&rl["secondary"], event_ms, now);
    let (ring, others) = binding(primary.as_ref(), secondary.as_ref())?;
    // Older than 6h: other clients may have spent quota since.
    let stale = now.saturating_sub(event_ms) > 6 * 3_600_000;
    let source = if stale { "Codex session log (stale, run Codex to refresh)" } else { "Codex session log" };
    Some((event_ms, live_card("Codex", ring, &others, source, stale)))
}

#[cfg(test)]
fn parse_codex_line(line: &str, file_mtime_ms: u64, now: u64) -> Option<LiveQuota> {
    parse_codex_line_with_ts(line, file_mtime_ms, now).map(|(_, q)| q)
}

fn remember_session_file(out: &mut Vec<(SystemTime, PathBuf)>, modified: SystemTime, path: PathBuf) {
    out.push((modified, path));
    if out.len() >= CODEX_KEEP_FILES * 2 {
        out.sort_by_key(|a| std::cmp::Reverse(a.0));
        out.truncate(CODEX_KEEP_FILES);
    }
}

fn codex_live_quota() -> Result<LiveQuota, String> {
    let root = codex_sessions_root().ok_or_else(|| "no home dir".to_string())?;
    codex_live_quota_from_root(&root)
}

fn codex_live_quota_from_root(root: &Path) -> Result<LiveQuota, String> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
        if depth > 6 {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue }; // does not follow symlinks
                let p = e.path();
                if ft.is_dir() {
                    walk(&p, depth + 1, out);
                } else if ft.is_file() && p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                    if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                        remember_session_file(out, m, p);
                    }
                }
            }
        }
    }
    walk(root, 0, &mut files);
    if files.is_empty() {
        return Err("no Codex session logs found".into());
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    files.truncate(CODEX_KEEP_FILES);
    let now = now_ms();
    let mut best: Option<(u64, LiveQuota)> = None;
    for (i, (mtime, path)) in files.iter().enumerate() {
        // Always inspect the newest CODEX_SCAN_FILES logs so a burst of empty
        // sessions cannot hide the last rate_limits event. If those are empty,
        // keep going up to CODEX_SCAN_HARD_CAP rather than giving up at 20.
        if i >= CODEX_SCAN_HARD_CAP || (i >= CODEX_SCAN_FILES && best.is_some()) {
            break;
        }
        // Read only the tail: session files can be large, rate_limits repeats.
        use std::io::{Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(path) else { continue };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(2 * 1024 * 1024);
        if f.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if f.take(2 * 1024 * 1024 + 64 * 1024).read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        let mtime_ms = mtime.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        // Walk backward to the last *account-level* snapshot. The last
        // `rate_limits` line is often a per-model bucket at 0% used.
        if let Some((event_ms, q)) = text.lines().rev().find_map(|l| parse_codex_line_with_ts(l, mtime_ms, now)) {
            if best.as_ref().is_none_or(|(best_ts, _)| event_ms > *best_ts) {
                best = Some((event_ms, q));
            }
        }
    }
    best.map(|(_, q)| q).ok_or_else(|| "no rate_limits in recent Codex session logs".into())
}

struct FetchGuard;
impl Drop for FetchGuard {
    fn drop(&mut self) {
        FETCHING.store(false, Ordering::SeqCst);
    }
}

/// Claims the fetch slot. Returns false if a fetch is already running.
///
/// The mutex serializes begin vs cancel so a losing overlapping `fetch_quota`
/// cannot clear `CANCEL_FETCH` after the winner has started and the user has
/// cancelled. Leftover cancel from the previous fetch is cleared only by the
/// caller that actually claims the slot.
fn try_begin_fetch() -> bool {
    // agy can be slow; never stack overlapping refreshes.
    let _guard = FETCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if FETCHING.load(Ordering::SeqCst) {
        return false;
    }
    CANCEL_FETCH.store(false, Ordering::SeqCst);
    FETCHING.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
fn cancel_fetch() {
    cancel_fetch_now();
}

/// Returns a generation id (>0) for the started fetch, or 0 if one is already
/// running. The frontend ignores live-quota events from older generations.
#[tauri::command]
fn fetch_quota(app: AppHandle) -> u64 {
    if !try_begin_fetch() {
        return 0;
    }
    let gen = FETCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let _guard = FetchGuard;
        let mut providers = serde_json::Map::new();
        let mut errors = serde_json::Map::new();

        // Codex reads local session logs in milliseconds; emit partial update first.
        match codex_live_quota() {
            Ok(q) => {
                providers.insert("codex".into(), serde_json::to_value(q).unwrap_or_default());
            }
            Err(e) => {
                errors.insert("codex".into(), e.into());
            }
        }
        let _ = app.emit(
            "live-quota",
            serde_json::json!({
                "providers": providers.clone(),
                "errors": errors.clone(),
                "partial": true,
                "gen": gen,
                "ts": now_ms()
            }),
        );

        match run_agy_usage() {
            Ok(text) => {
                let (p, e) = agy_cards(&text);
                providers.extend(p);
                errors.extend(e);
            }
            Err(e) => {
                for id in ["gemini", "antigravity", "claude"] {
                    errors.insert(id.into(), e.clone().into());
                }
            }
        }
        // A cancelled fetch is an opted-out Live session (toggle off, reset, quit).
        // Do not toast low quota from a reading the user just asked us to drop.
        if !CANCEL_FETCH.load(Ordering::SeqCst) {
            for id in PROVIDERS {
                if let Some(remaining) = providers.get(id).and_then(|q| q.get("remaining")).and_then(|v| v.as_f64()) {
                    maybe_notify_low_quota(&app, id, remaining);
                }
            }
        }
        let _ = app.emit(
            "live-quota",
            serde_json::json!({
                "providers": providers,
                "errors": errors,
                "partial": false,
                "gen": gen,
                "ts": now_ms()
            }),
        );
    });
    gen
}

#[tauri::command]
fn launch_flags() -> serde_json::Value {
    serde_json::json!({ "live": std::env::args().any(|a| a == "--live") })
}

// ---------- Commands ----------
/// Human-readable token location for the UI. Pure so the write-failed state
/// is unit-testable without touching the global OnceLock.
fn hook_token_source_label(source: Option<&HookTokenSource>) -> String {
    match source {
        Some(HookTokenSource::File(path)) => path.display().to_string(),
        Some(HookTokenSource::EnvVar) => "QB_HOOK_TOKEN environment variable".to_string(),
        Some(HookTokenSource::FileWriteFailed(Some(path))) => format!(
            "unavailable (failed to write {}; set QB_HOOK_TOKEN)",
            path.display()
        ),
        Some(HookTokenSource::FileWriteFailed(None)) => {
            "unavailable (no token file path; set QB_HOOK_TOKEN)".to_string()
        }
        Some(HookTokenSource::EnvTooShortFile(path)) => format!(
            "{} (QB_HOOK_TOKEN ignored: must be at least {MIN_HOOK_TOKEN_LEN} characters)",
            path.display()
        ),
        Some(HookTokenSource::EnvTooShortFileWriteFailed(Some(path))) => format!(
            "unavailable (QB_HOOK_TOKEN ignored: must be at least {MIN_HOOK_TOKEN_LEN} characters; failed to write {})",
            path.display()
        ),
        Some(HookTokenSource::EnvTooShortFileWriteFailed(None)) => format!(
            "unavailable (QB_HOOK_TOKEN ignored: must be at least {MIN_HOOK_TOKEN_LEN} characters; no token file path)"
        ),
        None => hook_token_file_path().map(|p| p.display().to_string()).unwrap_or_default(),
    }
}

#[tauri::command]
fn hook_status() -> serde_json::Value {
    // The token itself is never handed to the frontend; only where to read it.
    let token_file = hook_token_source_label(HOOK_TOKEN_FILE.get());
    serde_json::json!({
        "listening": HOOK_OK.load(Ordering::Relaxed),
        "address": format!("127.0.0.1:{HOOK_PORT}"),
        "tokenFile": token_file
    })
}

#[tauri::command]
fn show_capsule(app: AppHandle) {
    show_capsule_window(&app);
}

#[tauri::command]
fn hide_capsule(app: AppHandle) {
    if let Some(c) = app.get_webview_window("capsule") {
        let _ = c.hide();
    }
}

#[tauri::command]
fn show_main(app: AppHandle) {
    show_main_at(&app, None);
}

#[tauri::command]
fn hide_main(app: AppHandle) {
    hide_main_window(&app);
}

#[tauri::command]
fn set_pinned(pinned: bool) {
    PINNED.store(pinned, Ordering::Relaxed);
}

fn main() {
    // Take the instance lock before bind/token/Tauri. A second launch must exit
    // here: previously it could lose the bind race, fail a one-shot health
    // check (token not written yet, or accept loop not started), then continue
    // as a second tray process with hooks disabled.
    match open_instance_lock(&instance_lock_path()) {
        Ok(file) => {
            let _ = INSTANCE_LOCK.set(file);
        }
        Err(InstanceLock::HeldByOther) => {
            let _ = wait_for_verified_peer(50, Duration::from_millis(100));
            return;
        }
        Err(InstanceLock::Unavailable) => {
            // Lock file could not be created; fall back to the port check.
        }
    }

    // Bind before starting Tauri: if the port is held by another AI Quota Board instance,
    // bring that one to the front and exit instead of creating a second tray icon.
    let listener = match TcpListener::bind(("127.0.0.1", HOOK_PORT)) {
        Ok(l) => {
            init_hook_token();
            Some(l)
        }
        Err(e) => {
            // Port held: only treat it as our other instance if the holder
            // proves it owns the hook token (a random process squatting the
            // port cannot fake the proof). Retry while that instance starts.
            if wait_for_verified_peer(20, Duration::from_millis(100)) {
                return;
            }
            eprintln!("hook server disabled: {e}");
            None
        }
    };

    // Accept immediately so /health and /show work during Tauri setup. Waiting
    // until setup used to leave the listen backlog unanswered, so a second
    // instance timed out and started its own UI.
    if let Some(listener) = listener {
        HOOK_OK.store(true, Ordering::Relaxed);
        std::thread::spawn(move || serve(listener));
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_notification::init())
        .invoke_handler(tauri::generate_handler![hook_status, show_capsule, hide_capsule, show_main, hide_main, set_pinned, fetch_quota, cancel_fetch, launch_flags])
        .setup(move |app| {
            let _ = APP.set(app.handle().clone());
            if PENDING_SHOW.swap(false, Ordering::SeqCst) {
                show_main_at(app.handle(), None);
            }

            // Load prefs once at startup so the tray checkmark matches disk.
            let _ = notify_runtime();

            // Tray
            let show_i = MenuItem::with_id(app, "show", "Show Board", true, None::<&str>)?;
            let cap_i = MenuItem::with_id(app, "capsule", "Show Capsule", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let autostart_i = CheckMenuItem::with_id(
                app,
                "autostart",
                "Start at login",
                true,
                autostart_enabled(app.handle()),
                None::<&str>,
            )?;
            let notify_i = CheckMenuItem::with_id(
                app,
                "notifications",
                "Notifications",
                true,
                notifications_enabled(),
                None::<&str>,
            )?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &cap_i, &sep, &autostart_i, &notify_i, &sep2, &quit_i])?;
            let autostart_item = autostart_i.clone();
            let notify_item = notify_i.clone();
            let icon = app.default_window_icon().cloned().ok_or("missing app icon (src-tauri/icons/icon.ico)")?;
            TrayIconBuilder::with_id("main")
                .icon(icon)
                .tooltip("AI Quota Board")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, e| match e.id.as_ref() {
                    "show" => show_main_at(app, None),
                    "capsule" => show_capsule_window(app),
                    "autostart" => {
                        let enabled = toggle_autostart(app);
                        let _ = autostart_item.set_checked(enabled);
                    }
                    "notifications" => {
                        let next = !notifications_enabled();
                        let saved = set_notifications_enabled(next);
                        let _ = notify_item.set_checked(saved);
                    }
                    "quit" => {
                        cancel_fetch_now();
                        cleanup_hook_token();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, position, .. } = e {
                        toggle_main(tray.app_handle(), position);
                    }
                })
                .build(app)?;

            // Capsule: top-center of the primary monitor.
            if let Some(c) = app.get_webview_window("capsule") {
                if let Ok(Some(m)) = c.primary_monitor() {
                    let w = c.outer_size().map(|s| s.width as i32).unwrap_or(320);
                    let x = m.position().x + (m.size().width as i32 - w) / 2;
                    let _ = c.set_position(PhysicalPosition::new(x, m.position().y + 16));
                }
            }

            // Show the board once at launch for discoverability; afterwards it lives in the tray.
            show_main_at(app.handle(), None);
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
                if window.label() == "main" {
                    LAST_HIDE.store(now_ms(), Ordering::Relaxed);
                }
            }
            WindowEvent::Focused(false) if window.label() == "main" => {
                let now = now_ms();
                if !PINNED.load(Ordering::Relaxed) && now > SUPPRESS_BLUR_UNTIL.load(Ordering::Relaxed) {
                    let _ = window.hide();
                    LAST_HIDE.store(now, Ordering::Relaxed);
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running AI Quota Board");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339_ms("1970-01-02T00:00:00Z"), Some(86_400_000));
        assert_eq!(parse_rfc3339_ms("2026-12-12T23:53:58Z"), Some(1_797_119_638_000));
        assert_eq!(parse_rfc3339_ms("2026-12-13T07:53:58.5+08:00"), Some(1_797_119_638_500));
        assert_eq!(parse_rfc3339_ms("garbage"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-12T-1:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-12T00:00:00+99:00"), None);
        assert_eq!(normalize_reset(&serde_json::json!("1970-01-01T00:00:00Z")), None);
        assert_eq!(normalize_reset(&serde_json::json!(1_796_946_838u64)), Some(1_796_946_838_000));
        assert_eq!(normalize_reset(&serde_json::json!(1_796_946_838_000u64)), Some(1_796_946_838_000));
    }

    #[test]
    fn agy_parse() {
        let text = "Pool\tLimit\tRemaining\tResets\n\
                    Gemini Models\tWeekly Limit Remaining\t81%\t2026-12-12T23:53:58Z\n\
                    Gemini Models\tFive Hour Limit Remaining\t95%\t1970-01-01T00:00:00Z\n\
                    Claude and GPT Models   Weekly Limit Remaining   30%   2026-12-12T23:53:58Z\n\
                    Claude and GPT Models   Five Hour Limit Remaining   60.5%   2026-12-09T03:00:00Z\n";
        let (p, e) = agy_cards(text);
        assert!(e.is_empty(), "{e:?}");
        assert_eq!(p["gemini"]["remaining"], 81.0); // weekly is the binding limit
        assert!(p["gemini"]["resetAtMs"].is_u64());
        assert_eq!(p["antigravity"]["remaining"], 30.0); // weekly 30% binds over 5h 60.5%
        assert_eq!(p["claude"]["remaining"], 30.0);
        let (p, e) = agy_cards("nothing useful");
        assert!(p.is_empty() && e.len() == 3);
    }

    #[test]
    fn agy_parse_variants() {
        let ansi_pipes = "\x1b[36mGemini Models\x1b[0m | Weekly Limit Remaining 42% | 2026-12-12T23:53:58Z (in 3d)\n\
                          Gemini Models | Weekly Limit Remaining 88% | 2026-12-12T23:53:58Z\n\
                          Claude and GPT Models | Five Hour Limit Remaining | 75% | 2026-12-09T03:00:00Z\n";
        let pools = parse_agy_pools(ansi_pipes);
        assert_eq!(pools[&("gemini", "weekly")].remaining, 42.0); // keeps lowest binding value
        assert_eq!(pools[&("gemini", "weekly")].reset_ms, Some(1_797_119_638_000));
        assert_eq!(pools[&("claude_gpt", "5h")].remaining, 75.0);
    }

    #[test]
    fn codex_parse() {
        let now = 1_796_125_000_000u64;
        let line = "\u{feff}{\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":20.0,\"window_minutes\":300,\"resets_at\":1796135000},\"secondary\":{\"used_percent\":90.0,\"window_minutes\":10080,\"resets_in_seconds\":3600}}}}";
        let q = parse_codex_line(line, now, now).expect("parsed");
        assert_eq!(q.remaining, 80.0); // secondary reset (event + 1h) already passed -> 100%
        assert_eq!(q.reset_at_ms, Some(1_796_135_000_000));
        let line2 = r#"{"payload":{"rate_limits":{"primary": {"used_percent": 75, "window_minutes": 300}}}}"#;
        assert_eq!(parse_codex_line(line2, now, now).map(|q| q.remaining), Some(25.0));
        let huge_reset = r#"{"timestamp":"2026-12-01T10:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":10,"window_minutes":300,"resets_in_seconds":1e20}}}}"#;
        let q3 = parse_codex_line(huge_reset, now, now).expect("parsed huge");
        assert_eq!(q3.remaining, 90.0);
        assert_eq!(q3.reset_at_ms, None);
        assert!(parse_codex_line(r#"{"payload":{"rate_limits":null}}"#, now, now).is_none());
    }

    #[test]
    fn hosts_and_headers() {
        assert!(host_allowed("127.0.0.1:47831"));
        assert!(host_allowed("localhost"));
        assert!(!host_allowed("evil.example:47831"));

        let ok_req = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nContent-Length: 2");
        assert!(ok_req.bad_request.is_none() && ok_req.host_ok && !ok_req.browser && ok_req.len == 2);

        let dup_len = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nContent-Length: 2\r\nContent-Length: 5");
        assert!(dup_len.bad_request.is_some());

        let te_smuggle = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: identity");
        assert!(te_smuggle.chunked);

        let browser_req = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nSec-CH-UA: \"Chromium\"");
        assert!(browser_req.browser);

        let missing_host = parse_http_headers("POST /task HTTP/1.1\r\nContent-Length: 0");
        assert!(missing_host.bad_request.is_some());

        let with_token = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nX-QB-Token: abc123\r\nContent-Length: 2");
        assert_eq!(with_token.token, Some("abc123"));
        let dup_token = parse_http_headers("POST /task HTTP/1.1\r\nHost: 127.0.0.1:47831\r\nX-QB-Token: a\r\nX-QB-Token: b");
        assert!(dup_token.bad_request.is_some());
        let health = parse_http_headers("GET /health?nonce=0123456789abcdef HTTP/1.1\r\nHost: 127.0.0.1:47831");
        assert_eq!(health.path, "/health");
        assert_eq!(health.query, "nonce=0123456789abcdef");
    }

    #[test]
    fn sha256_and_token() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert!(token_eq("secret-token", "secret-token"));
        assert!(!token_eq("secret-token", "secret-tokeX"));
        assert!(!token_eq("", ""));
        assert!(!token_eq("short", "shorter"));
    }

    #[test]
    fn agy_used_semantics_and_nbsp() {
        // "Used 19%" is 81% remaining, never 19% remaining.
        let pools = parse_agy_pools("Gemini Models\tWeekly Limit Used\t19%\t2026-12-12T23:53:58Z\n");
        assert_eq!(pools[&("gemini", "weekly")].remaining, 81.0);
        // No used/remaining keyword: fail closed instead of guessing.
        assert!(parse_agy_pools("Gemini Models\tWeekly Limit\t19%\t2026-12-12T23:53:58Z\n").is_empty());
        // Both keywords: ambiguous, rejected.
        assert!(parse_agy_pools("Gemini Models\tWeekly Used Remaining\t19%\t2026-12-12T23:53:58Z\n").is_empty());
        // NBSP between label and percent must not panic on slicing.
        let nbsp = "Gemini Models | Weekly Limit Remaining\u{a0}42% | 2026-12-12T23:53:58Z\n";
        assert_eq!(parse_agy_pools(nbsp)[&("gemini", "weekly")].remaining, 42.0);
        assert_eq!(extract_trailing_pct("Remaining\u{a0}42%").map(|(_, p)| p), Some(42.0));
    }

    #[test]
    fn agy_path_order_and_redaction() {
        let cands = agy_candidates();
        assert_eq!(cands.last().map(String::as_str), Some("agy.cmd"));
        assert_eq!(cands.get(cands.len() - 2).map(String::as_str), Some("agy"));
        assert_eq!(redact_paths(r"failed at C:\Users\someone\agy.exe badly"), "failed at <path> badly");
        assert_eq!(redact_paths("see /home/someone/.codex/log"), "see <path>");
        assert_eq!(redact_paths("failed at C:/Users/someone/agy.exe badly"), "failed at <path> badly");
        assert_eq!(redact_paths("failed at c:/users/someone/agy.exe badly"), "failed at <path> badly");
        assert_eq!(redact_paths(r"failed at C:\Users/someone\agy.exe badly"), "failed at <path> badly");
        assert_eq!(redact_paths("see /Users/someone/.codex/log"), "see <path>");
        assert_eq!(redact_paths("see /users/someone/.codex/log"), "see <path>");
        assert_eq!(redact_paths(r"unc \\server\share\agy.exe"), "unc <path>");
        assert!(!redact_paths("plain error without a path").contains("<path>"));
    }

    #[test]
    fn window_kind_requires_token_boundaries() {
        assert_eq!(window_kind("Five Hour Limit Remaining"), Some("5h"));
        assert_eq!(window_kind("5-hour limit"), Some("5h"));
        assert_eq!(window_kind("5h"), Some("5h"));
        assert_eq!(window_kind("5hr remaining"), Some("5h"));
        assert_eq!(window_kind("5hrs remaining"), Some("5h"));
        assert_eq!(window_kind("5 hours left"), Some("5h"));
        // Substring collisions that used to classify as 5h / weekly.
        assert_eq!(window_kind("15h Limit Remaining"), None);
        assert_eq!(window_kind("15hr Limit Remaining"), None);
        assert_eq!(window_kind("25 hour Limit Remaining"), None);
        assert_eq!(window_kind("15 hours left"), None);
        assert_eq!(window_kind("Weekly Limit Remaining"), Some("weekly"));
        assert_eq!(window_kind("7-day Limit Remaining"), Some("weekly"));
        assert_eq!(window_kind("7 days left"), Some("weekly"));
        assert_eq!(window_kind("17 day Limit Remaining"), None);
        assert_eq!(window_kind("17-day Limit Remaining"), None);
        let pools = parse_agy_pools("Gemini Models\t15h Limit Remaining\t40%\t2026-12-09T03:00:00Z\n");
        assert!(pools.is_empty(), "15h must not be parsed as the 5h window: {pools:?}");
        let pools = parse_agy_pools("Gemini Models\t5h Limit Remaining\t40%\t2026-12-09T03:00:00Z\n");
        assert_eq!(pools[&("gemini", "5h")].remaining, 40.0);
    }

    #[test]
    fn instance_lock_is_exclusive_across_handles() {
        let dir = std::env::temp_dir().join(format!("aqb-lock-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("instance.lock");
        let first = open_instance_lock(&path).expect("first instance acquires the lock");
        match open_instance_lock(&path) {
            Err(InstanceLock::HeldByOther) => {}
            other => panic!("second handle must observe HeldByOther, got {other:?}"),
        }
        drop(first);
        let again = open_instance_lock(&path).expect("lock is released when the first handle drops");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_future_timestamp() {
        let now = 1_796_125_000_000u64;
        // Event timestamp a year in the future: falls back to file mtime (= now),
        // so it is not treated as eternally newest / never stale.
        let line = r#"{"timestamp":"2027-12-01T10:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":10,"window_minutes":300}}}}"#;
        let (ts, q) = parse_codex_line_with_ts(line, now, now).expect("parsed");
        assert_eq!(ts, now);
        assert_eq!(q.remaining, 90.0);
        assert!(!q.stale);
    }

    #[test]
    fn hook_token_source_label_distinguishes_write_failure() {
        // Regression: a failed token-file write used to be reported as
        // "QB_HOOK_TOKEN environment variable", sending users to check an
        // env var they never set while hooks could read no token at all.
        let path = PathBuf::from("hook-token.txt");
        let file_label = hook_token_source_label(Some(&HookTokenSource::File(path.clone())));
        let env_label = hook_token_source_label(Some(&HookTokenSource::EnvVar));
        assert_eq!(file_label, "hook-token.txt");
        assert_eq!(env_label, "QB_HOOK_TOKEN environment variable");
        let failed = hook_token_source_label(Some(&HookTokenSource::FileWriteFailed(Some(path.clone()))));
        assert!(failed.contains("failed to write"), "{failed}");
        assert!(!failed.contains("environment variable"), "{failed}");
        let no_path = hook_token_source_label(Some(&HookTokenSource::FileWriteFailed(None)));
        assert!(no_path.contains("unavailable"), "{no_path}");

        // Regression: a short QB_HOOK_TOKEN (< 16 chars) falls back to the
        // random token file; the UI must say the env var was ignored and show
        // the actual file path instead of silently looking like normal File.
        let short_file = hook_token_source_label(Some(&HookTokenSource::EnvTooShortFile(path.clone())));
        assert!(short_file.contains("QB_HOOK_TOKEN") && short_file.contains("ignored"), "{short_file}");
        assert!(short_file.contains("16"), "{short_file}");
        assert!(short_file.contains("hook-token.txt"), "{short_file}");
        assert_ne!(short_file, file_label);
        assert_ne!(short_file, env_label);

        let short_failed = hook_token_source_label(Some(&HookTokenSource::EnvTooShortFileWriteFailed(Some(path))));
        assert!(short_failed.contains("unavailable"), "{short_failed}");
        assert!(short_failed.contains("QB_HOOK_TOKEN") && short_failed.contains("ignored"), "{short_failed}");
        assert!(short_failed.contains("16"), "{short_failed}");
        assert!(short_failed.contains("failed to write") && short_failed.contains("hook-token.txt"), "{short_failed}");

        let short_no_path = hook_token_source_label(Some(&HookTokenSource::EnvTooShortFileWriteFailed(None)));
        assert!(short_no_path.contains("unavailable"), "{short_no_path}");
        assert!(short_no_path.contains("QB_HOOK_TOKEN") && short_no_path.contains("ignored"), "{short_no_path}");
        assert!(short_no_path.contains("no token file path"), "{short_no_path}");
    }

    #[test]
    fn classify_env_hook_token_three_states() {
        assert_eq!(classify_env_hook_token(None), EnvHookToken::UnsetOrEmpty);
        assert_eq!(classify_env_hook_token(Some("")), EnvHookToken::UnsetOrEmpty);
        assert_eq!(classify_env_hook_token(Some("   \t\r\n ")), EnvHookToken::UnsetOrEmpty);

        assert_eq!(classify_env_hook_token(Some("short")), EnvHookToken::TooShort);
        assert_eq!(classify_env_hook_token(Some("  123456789012345  ")), EnvHookToken::TooShort);

        assert_eq!(
            classify_env_hook_token(Some("1234567890123456")),
            EnvHookToken::Valid("1234567890123456".to_string())
        );
        assert_eq!(
            classify_env_hook_token(Some("  0123456789abcdef  ")),
            EnvHookToken::Valid("0123456789abcdef".to_string())
        );
    }

    #[test]
    fn prefs_default_on_and_corrupt_fallback() {
        assert!(parse_prefs("").notifications);
        assert!(parse_prefs("not-json").notifications);
        assert!(parse_prefs("{}").notifications);
        assert!(parse_prefs(r#"{"notifications":true}"#).notifications);
        assert!(!parse_prefs(r#"{"notifications":false}"#).notifications);
        let encoded = serde_json::to_string(&Prefs { notifications: false }).unwrap();
        assert_eq!(parse_prefs(&encoded), Prefs { notifications: false });
        assert_eq!(Prefs::default(), Prefs { notifications: true });
        // Windows Notepad / PowerShell 5 UTF-8 writes a BOM. serde_json rejects
        // it, and the old fallback silently turned notifications back on.
        let bom = format!("\u{feff}{}", r#"{"notifications":false}"#);
        assert!(!parse_prefs(&bom).notifications, "UTF-8 BOM must not discard prefs.json");
    }

    #[test]
    fn token_text_strips_utf8_bom() {
        let token = "abcdef0123456789";
        assert_eq!(normalize_token_text(token).as_deref(), Some(token));
        assert_eq!(normalize_token_text(&format!("\u{feff}{token}\n")).as_deref(), Some(token));
        assert_eq!(normalize_token_text("\u{feff}short"), None);
        // Rust trim does not treat BOM as whitespace; a BOM-prefixed file used
        // to keep U+FEFF and fail the single-instance challenge.
        assert!("\u{feff}abcdef0123456789".trim().starts_with('\u{feff}'));
    }

    #[test]
    fn agy_used_keywords_require_token_boundaries() {
        // "unused".contains("used") used to invert 19% unused into 81% remaining.
        assert!(parse_agy_pools("Gemini Models\tWeekly Limit Unused\t19%\t2026-12-12T23:53:58Z\n").is_empty());
        // "leftover".contains("left") used to accept a row with no remaining keyword.
        assert!(parse_agy_pools("Gemini Models\tWeekly leftover\t19%\t2026-12-12T23:53:58Z\n").is_empty());
        let used = parse_agy_pools("Gemini Models\tWeekly Limit Used\t19%\t2026-12-12T23:53:58Z\n");
        assert_eq!(used[&("gemini", "weekly")].remaining, 81.0);
        let left = parse_agy_pools("Gemini Models\tWeekly Limit Left\t19%\t2026-12-12T23:53:58Z\n");
        assert_eq!(left[&("gemini", "weekly")].remaining, 19.0);
        let bom = parse_agy_pools("\u{feff}Gemini Models\tWeekly Limit Remaining\t42%\t2026-12-12T23:53:58Z\n");
        assert_eq!(bom[&("gemini", "weekly")].remaining, 42.0);
    }

    #[test]
    fn waiting_approval_is_edge_triggered() {
        let t0 = 1_000_000;
        let state = |status: &str, last_seen_ms: u64| WaitingState {
            status: status.into(),
            last_seen_ms,
        };
        assert!(should_notify_waiting(None, "waiting_approval", t0));
        assert!(should_notify_waiting(Some(&state("running", t0)), "waiting_approval", t0 + 1));
        assert!(should_notify_waiting(Some(&state("completed", t0)), "waiting_approval", t0 + 1));
        assert!(!should_notify_waiting(
            Some(&state("waiting_approval", t0)),
            "waiting_approval",
            t0 + WAITING_NOTIFY_DEDUPE_MS - 1
        ));
        assert!(!should_notify_waiting(Some(&state("waiting_approval", t0)), "running", t0 + 1));
        assert!(!should_notify_waiting(None, "running", t0));
        assert_eq!(task_notify_key("claude", "Review PR"), "claude\0Review PR");
    }

    #[test]
    fn waiting_approval_renotifies_after_dedupe_window_without_intermediate_status() {
        let mut waiting = HashMap::new();
        let key = task_notify_key("claude", "Claude Code");
        let t0 = 1_000_000;

        // First approval prompt notifies.
        assert!(should_notify_waiting(waiting.get(&key), "waiting_approval", t0));
        remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t0);

        // Repeat within dedupe window stays suppressed.
        let t_dup = t0 + 10_000;
        assert!(!should_notify_waiting(waiting.get(&key), "waiting_approval", t_dup));
        remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t_dup);

        // Regression: user approves, agent continues without posting running, then
        // hits a second approval prompt after more than WAITING_NOTIFY_DEDUPE_MS.
        let t_second = t_dup + WAITING_NOTIFY_DEDUPE_MS;
        assert!(should_notify_waiting(waiting.get(&key), "waiting_approval", t_second));
        remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t_second);

        // Immediately after that second notification, another duplicate is suppressed again.
        assert!(!should_notify_waiting(
            waiting.get(&key),
            "waiting_approval",
            t_second + WAITING_NOTIFY_DEDUPE_MS - 1
        ));
    }

    #[test]
    fn waiting_approval_heartbeat_within_window_stays_suppressed() {
        let mut waiting = HashMap::new();
        let key = task_notify_key("claude", "Heartbeat task");
        let t0 = 2_000_000;

        assert!(should_notify_waiting(waiting.get(&key), "waiting_approval", t0));
        remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t0);

        // Continuous heartbeats every 30s refresh last_seen_ms and must never re-notify,
        // even after total elapsed time exceeds WAITING_NOTIFY_DEDUPE_MS.
        let mut t = t0;
        for _ in 0..5 {
            t += WAITING_NOTIFY_DEDUPE_MS / 2;
            assert!(!should_notify_waiting(waiting.get(&key), "waiting_approval", t));
            remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t);
        }
        assert!(t - t0 > WAITING_NOTIFY_DEDUPE_MS);

        // Once heartbeats stop for at least the dedupe window, a fresh waiting_approval notifies.
        assert!(should_notify_waiting(
            waiting.get(&key),
            "waiting_approval",
            t + WAITING_NOTIFY_DEDUPE_MS
        ));
    }

    #[test]
    fn waiting_approval_via_running_or_completed_renotifies_immediately() {
        let mut waiting = HashMap::new();
        let t0 = 3_000_000;

        for (title, mid_status) in [("via-running", "running"), ("via-completed", "completed")] {
            let key = task_notify_key("claude", title);
            assert!(should_notify_waiting(waiting.get(&key), "waiting_approval", t0));
            remember_waiting_status(&mut waiting, key.clone(), "waiting_approval".into(), t0);

            assert!(!should_notify_waiting(waiting.get(&key), mid_status, t0 + 1_000));
            remember_waiting_status(&mut waiting, key.clone(), mid_status.into(), t0 + 1_000);

            // Well inside the 60s window, transitioning back from running/completed notifies immediately.
            assert!(should_notify_waiting(waiting.get(&key), "waiting_approval", t0 + 2_000));
            remember_waiting_status(&mut waiting, key, "waiting_approval".into(), t0 + 2_000);
        }
    }

    #[test]
    fn low_quota_threshold_first_launch_and_cooldown() {
        let now = 1_000_000;
        // First observation only records a baseline, even if already low.
        assert!(!should_notify_low_quota(None, 12.0, None, now));
        assert!(!should_notify_low_quota(None, 80.0, None, now));
        // Crossing from above 20% to <= 20% notifies.
        assert!(should_notify_low_quota(Some(21.0), 20.0, None, now));
        assert!(should_notify_low_quota(Some(50.0), 8.0, None, now));
        // Staying low does not retrigger.
        assert!(!should_notify_low_quota(Some(18.0), 10.0, Some(now), now + 1));
        // Recovery above 20% is silent; a later drop is eligible again.
        assert!(!should_notify_low_quota(Some(10.0), 40.0, Some(now), now + 1));
        // Cooldown: a second drop within 60 minutes is suppressed.
        assert!(!should_notify_low_quota(Some(40.0), 15.0, Some(now), now + 30 * 60 * 1000));
        // After the cooldown window, a fresh drop notifies again.
        assert!(should_notify_low_quota(Some(40.0), 15.0, Some(now), now + LOW_QUOTA_COOLDOWN_MS));
        assert!(!should_notify_low_quota(Some(40.0), f64::NAN, None, now));
    }

    #[test]
    fn notify_clip_strips_controls_and_truncates() {
        assert_eq!(notify_clip("  hello\nworld\t  ", 80), "helloworld");
        assert_eq!(notify_clip("abcdef", 3), "abc");
        assert_eq!(notify_clip("\n\t", 10), "Untitled");
        assert_eq!(provider_label("gemini"), "Gemini");
        assert_eq!(provider_label("nope"), "Provider");
    }

    #[test]
    fn antigravity_binds_to_tighter_weekly_window() {
        // 5h still has 80% left, but weekly is down to 10%: the ring must
        // follow the tighter window, matching the Gemini card.
        let text = "Claude and GPT Models\tFive Hour Limit Remaining\t80%\t2026-12-09T03:00:00Z\n\
                    Claude and GPT Models\tWeekly Limit Remaining\t10%\t2026-12-12T23:53:58Z\n";
        let (p, e) = agy_cards(text);
        assert!(e.get("antigravity").is_none(), "{e:?}");
        assert_eq!(p["antigravity"]["remaining"], 10.0);
        let detail = p["antigravity"]["detail"].as_str().unwrap_or("");
        assert!(detail.contains("weekly"), "{detail}");
        assert!(detail.contains("5h 80% left"), "{detail}");
        assert_eq!(p["claude"]["remaining"], 10.0);
    }

    #[test]
    fn taskkill_exe_uses_systemroot_or_windows_fallback() {
        assert_eq!(
            taskkill_exe_from(Some(r"C:\Windows")),
            r"C:\Windows\System32\taskkill.exe"
        );
        assert_eq!(
            taskkill_exe_from(Some(r"D:\WinRoot\")),
            r"D:\WinRoot\System32\taskkill.exe"
        );
        assert_eq!(
            taskkill_exe_from(Some("")),
            r"C:\Windows\System32\taskkill.exe"
        );
        assert_eq!(
            taskkill_exe_from(Some("   ")),
            r"C:\Windows\System32\taskkill.exe"
        );
        assert_eq!(taskkill_exe_from(None), r"C:\Windows\System32\taskkill.exe");
    }

    #[test]
    fn try_begin_fetch_clears_cancel_before_claim_and_preserves_inflight_cancel() {
        FETCHING.store(false, Ordering::SeqCst);
        CANCEL_FETCH.store(true, Ordering::SeqCst);
        assert!(try_begin_fetch(), "idle slot must be claimed");
        assert!(FETCHING.load(Ordering::SeqCst));
        assert!(
            !CANCEL_FETCH.load(Ordering::SeqCst),
            "leftover cancel from the previous fetch must be cleared before the new fetch runs"
        );

        // Concurrent cancel after the claim must stay visible: a second
        // fetch_quota must not wipe it by returning 0.
        CANCEL_FETCH.store(true, Ordering::SeqCst);
        assert!(!try_begin_fetch(), "overlapping fetch must return busy");
        assert!(
            CANCEL_FETCH.load(Ordering::SeqCst),
            "busy fetch_quota must not clear an in-flight cancel"
        );

        FETCHING.store(false, Ordering::SeqCst);
        CANCEL_FETCH.store(false, Ordering::SeqCst);
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("aqb-atomic-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("prefs.json");
        assert!(atomic_write_file(&path, b"{\"notifications\":true}"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"notifications\":true}");
        // Second write must replace the existing destination; prefs toggles
        // rewrite the same path on every Notifications click.
        assert!(atomic_write_file(&path, b"{\"notifications\":false}"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"notifications\":false}");
        assert!(!path.with_file_name("prefs.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiting_notify_map_is_capped_and_prefers_evicting_idle_keys() {
        let mut waiting = HashMap::new();
        let t0 = 1_000_000;
        for i in 0..MAX_WAITING_NOTIFY_KEYS {
            remember_waiting_status(&mut waiting, format!("idle-{i}"), "completed".into(), t0 + i as u64);
        }
        remember_waiting_status(&mut waiting, "keep-waiting".into(), "waiting_approval".into(), t0 + 1_000);
        assert_eq!(waiting.len(), MAX_WAITING_NOTIFY_KEYS);
        assert_eq!(
            waiting.get("keep-waiting"),
            Some(&WaitingState {
                status: "waiting_approval".into(),
                last_seen_ms: t0 + 1_000,
            })
        );
        assert!(waiting.values().any(|s| s.status == "completed"), "an idle key should have been evicted");

        // Updating an existing key must not evict anyone else.
        let before = waiting.len();
        remember_waiting_status(&mut waiting, "keep-waiting".into(), "running".into(), t0 + 2_000);
        assert_eq!(waiting.len(), before);
        assert_eq!(
            waiting.get("keep-waiting"),
            Some(&WaitingState {
                status: "running".into(),
                last_seen_ms: t0 + 2_000,
            })
        );
    }

    #[test]
    fn codex_scan_finds_rate_limits_beyond_twenty_empty_sessions() {
        let dir = std::env::temp_dir().join(format!("aqb-codex-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = older + Duration::from_secs(60);
        let quota_path = dir.join("with-limits.jsonl");
        std::fs::write(
            &quota_path,
            r#"{"timestamp":"2026-12-01T10:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":25,"window_minutes":300}}}}"#,
        )
        .unwrap();
        std::fs::File::options().write(true).open(&quota_path).unwrap().set_modified(older).unwrap();
        // 24 newer sessions with no rate_limits used to hide the older file
        // because the scanner stopped after the 20 newest jsonl files.
        for i in 0..24 {
            let p = dir.join(format!("empty-{i}.jsonl"));
            std::fs::write(&p, "{\"type\":\"session_meta\"}\n").unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(newer).unwrap();
        }
        let q = codex_live_quota_from_root(&dir).expect("should find rate_limits past the old 20-file cap");
        assert_eq!(q.remaining, 75.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hook_json_strips_utf8_bom() {
        // serde_json rejects a leading BOM; Windows editors write one when a
        // hook payload is saved as UTF-8 and then posted.
        let task_raw = b"\xEF\xBB\xBF{\"source\":\"claude\",\"title\":\"t\",\"status\":\"running\"}";
        assert!(serde_json::from_slice::<TaskIn>(task_raw).is_err());
        let task = parse_hook_json::<TaskIn>(task_raw).expect("BOM-prefixed task JSON");
        assert_eq!(task.status, "running");
        assert_eq!(task.source.as_deref(), Some("claude"));

        let quota_raw = b"\xEF\xBB\xBF{\"provider\":\"codex\",\"remaining\":42}";
        assert!(serde_json::from_slice::<QuotaIn>(quota_raw).is_err());
        let quota = parse_hook_json::<QuotaIn>(quota_raw).expect("BOM-prefixed quota JSON");
        assert_eq!(quota.provider, "codex");
        assert_eq!(quota.remaining, 42.0);

        let plain = parse_hook_json::<TaskIn>(br#"{"status":"completed"}"#).expect("plain JSON");
        assert_eq!(plain.status, "completed");
    }

    #[test]
    fn codex_scan_ignores_trailing_per_model_zero_bucket() {
        let now = 1_796_125_000_000u64;
        let account = r#"{"timestamp":"2026-12-01T10:00:00Z","payload":{"rate_limits":{"limit_id":"codex","primary":{"used_percent":80,"window_minutes":300}}}}"#;
        let per_model = r#"{"timestamp":"2026-12-01T10:00:01Z","payload":{"rate_limits":{"limit_id":"codex_bengalfox","limit_name":"GPT-5.3-Codex-Spark","primary":{"used_percent":0.0,"window_minutes":300},"secondary":{"used_percent":0.0,"window_minutes":10080}}}}"#;
        let premium = r#"{"timestamp":"2026-12-01T10:00:02Z","payload":{"rate_limits":{"limit_id":"premium","primary":null,"secondary":null,"credits":{"has_credits":false,"unlimited":false,"balance":"0"}}}}"#;
        // Legacy logs omit limit_id; those remain the account quota.
        assert_eq!(
            parse_codex_line(
                r#"{"payload":{"rate_limits":{"primary":{"used_percent":75,"window_minutes":300}}}}"#,
                now,
                now
            )
            .map(|q| q.remaining),
            Some(25.0)
        );
        assert_eq!(parse_codex_line(account, now, now).map(|q| q.remaining), Some(20.0));
        assert!(parse_codex_line(per_model, now, now).is_none(), "per-model 0% bucket is not the account quota");
        assert!(parse_codex_line(premium, now, now).is_none());

        let dir = std::env::temp_dir().join(format!("aqb-codex-bucket-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(&path, format!("{account}\n{per_model}\n{premium}\n")).unwrap();
        let q = codex_live_quota_from_root(&dir).expect("account-level snapshot should still be readable");
        assert_eq!(q.remaining, 20.0, "scanner must keep the account-level 80% used snapshot, not a trailing 0% per-model bucket");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
