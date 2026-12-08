// AI Quota Board: minimal Tauri v2 backend.
// - Tray icon + popover window + floating task capsule
// - Local hook server on 127.0.0.1:47831 (loopback only, browser requests rejected)
// - No cookie extraction, no key/token collection, no outbound network, zero telemetry
//
// Example (PowerShell):
//   Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/task -ContentType 'application/json' `
//     -Body '{"source":"claude","title":"Refactor auth","status":"waiting_approval","progress":60}'
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent};

const APP_TAG: &str = "ai-quota-board";
const HOOK_PORT: u16 = 47831;
const MAX_HEAD: usize = 8 * 1024;
const MAX_BODY: usize = 16 * 1024;
const MAX_CONNS: usize = 16;
const CONN_DEADLINE: Duration = Duration::from_secs(10);
const AGY_TIMEOUT: Duration = Duration::from_secs(45);
const PROVIDERS: [&str; 4] = ["gemini", "antigravity", "claude", "codex"];
const STATUSES: [&str; 3] = ["running", "completed", "waiting_approval"];

static HOOK_OK: AtomicBool = AtomicBool::new(false);
static PINNED: AtomicBool = AtomicBool::new(false);
static FETCHING: AtomicBool = AtomicBool::new(false);
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
static LAST_HIDE: AtomicU64 = AtomicU64::new(0);
static SUPPRESS_BLUR_UNTIL: AtomicU64 = AtomicU64::new(0);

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
    // Reject epoch-zero placeholders and absurd far-future values.
    (ms > 31_536_000_000.0 && ms < 32_503_680_000_000.0).then_some(ms as u64)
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
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        _ => "Error",
    };
    write!(
        s,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()
}

fn route(method: &str, path: &str, body: &[u8], app: &AppHandle) -> (u16, String) {
    let bad = |m: &str| (400, format!(r#"{{"error":"{m}"}}"#));
    let ok = || (200, r#"{"ok":true}"#.to_string());
    match (method, path) {
        ("GET", "/health") => (
            200,
            format!(r#"{{"ok":true,"app":"{APP_TAG}","version":"{}"}}"#, env!("CARGO_PKG_VERSION")),
        ),
        ("POST", "/task") => {
            let Ok(t) = serde_json::from_slice::<TaskIn>(body) else {
                return bad("invalid JSON, expected {source,title,status,progress}");
            };
            let Some(task) = t.sanitize() else {
                return bad("status must be running, completed or waiting_approval");
            };
            let _ = app.emit("task-update", &task);
            ok()
        }
        ("POST", "/quota") => {
            let Ok(q) = serde_json::from_slice::<QuotaIn>(body) else {
                return bad("invalid JSON, expected {provider,remaining,resetAt}");
            };
            let provider = q.provider.trim().to_ascii_lowercase();
            if !PROVIDERS.contains(&provider.as_str()) || !q.remaining.is_finite() {
                return bad("provider must be gemini, antigravity, claude or codex; remaining must be a number");
            }
            let reset_at = q.reset_at.as_ref().and_then(normalize_reset);
            let out = Quota { provider, remaining: q.remaining.clamp(0.0, 100.0), reset_at, ts: now_ms() };
            let _ = app.emit("quota-update", &out);
            ok()
        }
        // Used by a second app instance to surface the running one (single instance).
        ("POST", "/show") => {
            show_main_at(app, None);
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
            len: 0,
            browser: false,
            host_ok: true,
            host_missing: false,
            bad_request: Some("unsupported HTTP request line"),
            chunked: false,
        };
    }
    let path = raw_path.split(['?', '#']).next().unwrap_or_default();
    let (mut len, mut has_len, mut browser, mut host_ok, mut host_count, mut chunked) = (0usize, false, false, true, 0usize, false);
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
            _ => {}
        }
    }

    if bad_request.is_none() && (host_count > 1 || (version == "HTTP/1.1" && host_count == 0)) {
        bad_request = Some("missing or duplicate Host header");
    }

    ParsedHeaders {
        method,
        path,
        len,
        browser,
        host_ok,
        host_missing: version == "HTTP/1.1" && host_count == 0,
        bad_request,
        chunked,
    }
}

fn handle_conn(mut s: TcpStream, app: &AppHandle) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let started = Instant::now();
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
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
    let (code, msg) = route(h.method, h.path, &body, app);
    respond(&mut s, code, &msg)
}

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve(listener: TcpListener, app: AppHandle) {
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
        let app = app.clone();
        let _ = std::thread::Builder::new().name("hook-conn".into()).spawn(move || {
            let _guard = guard;
            let _ = handle_conn(stream, &app);
        });
    }
}

/// Tiny HTTP client for talking to an already-running instance on the hook port.
fn hook_client(method: &str, path: &str) -> Option<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], HOOK_PORT));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{HOOK_PORT}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").ok()?;
    let mut out = Vec::new();
    s.take(8192).read_to_end(&mut out).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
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
//    local files; the last `rate_limits` event carries used_percent + reset time.
// No browser cookies, no key/token reading, nothing leaves the device from here.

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

fn agy_candidates() -> Vec<String> {
    let mut v: Vec<String> = vec!["agy".into(), "agy.cmd".into()];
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
    stdout: String,
    stderr: String,
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_with_timeout(cmd: &mut std::process::Command, timeout: Duration) -> std::io::Result<CmdOut> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let so = spawn_reader(child.stdout.take());
    let se = spawn_reader(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let (status, timed_out) = loop {
        match child.try_wait()? {
            Some(st) => break (Some(st), false),
            None if Instant::now() >= deadline => {
                kill_process_tree(&mut child);
                break (None, true);
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    // Give the reader threads a moment to drain; don't block forever on inherited pipes.
    let grace = Instant::now() + Duration::from_secs(1);
    while (Arc::strong_count(&so) > 1 || Arc::strong_count(&se) > 1) && Instant::now() < grace {
        std::thread::sleep(Duration::from_millis(20));
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    Ok(CmdOut { success: status.map(|s| s.success()).unwrap_or(false), timed_out, stdout: take(&so), stderr: take(&se) })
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
            let out = exec_agy_bin(custom).map_err(|e| format!("QB_AGY ({custom}) failed to start: {e}"))?;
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
fn split_cols(line: &str) -> Vec<String> {
    let raw: Vec<&str> = if line.contains('\t') {
        line.split('\t').collect()
    } else if line.contains('|') || line.contains('│') {
        line.split(['|', '│']).collect()
    } else {
        line.split("  ").collect()
    };
    raw.into_iter().map(str::trim).filter(|c| !c.is_empty()).map(String::from).collect()
}

fn window_kind(label: &str) -> Option<&'static str> {
    let l = label.to_ascii_lowercase();
    if l.contains("week") || l.contains("7 day") || l.contains("7-day") {
        Some("weekly")
    } else if ["five hour", "five-hour", "5 hour", "5-hour", "5h"].iter().any(|k| l.contains(k)) {
        Some("5h")
    } else {
        None
    }
}

fn extract_trailing_pct(col: &str) -> Option<(&str, f64)> {
    let trimmed = col.trim();
    let without_pct = trimmed.strip_suffix('%')?.trim_end();
    let split_idx = without_pct.rfind(|c: char| c.is_whitespace()).map(|i| i + 1).unwrap_or(0);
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
        let reset_ms = cols.get(pi + 1).and_then(|r| parse_reset_col(r));
        let label = if window == "weekly" { "weekly" } else { "5h" };
        let remaining = pct.clamp(0.0, 100.0);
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
    // Antigravity card: Claude/GPT pool 5h ring (falls back to weekly).
    let ag = get("claude_gpt", "5h").map(|r| (r, get("claude_gpt", "weekly"))).or_else(|| get("claude_gpt", "weekly").map(|r| (r, None)));
    put(
        "antigravity",
        ag.map(|(r, o)| live_card("Claude/GPT", r, &o.into_iter().collect::<Vec<_>>(), "agy usage", false)),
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

fn parse_codex_line_with_ts(line: &str, file_mtime_ms: u64, now: u64) -> Option<(u64, LiveQuota)> {
    let line = line.trim_start_matches('\u{feff}');
    if !line.contains("\"rate_limits\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let rl = [&v["payload"]["rate_limits"], &v["rate_limits"], &v["payload"]["info"]["rate_limits"]]
        .into_iter()
        .find(|x| x.is_object())?;
    let event_ms = v["timestamp"].as_str().and_then(parse_rfc3339_ms).unwrap_or(file_mtime_ms);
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

fn codex_live_quota() -> Result<LiveQuota, String> {
    let root = codex_sessions_root().ok_or_else(|| "no home dir".to_string())?;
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
                        out.push((m, p));
                    }
                }
            }
        }
    }
    walk(&root, 0, &mut files);
    if files.is_empty() {
        return Err(format!("no Codex session logs in {}", root.display()));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let now = now_ms();
    let mut best: Option<(u64, LiveQuota)> = None;
    let mut hits = 0usize;
    for (mtime, path) in files.iter().take(20) {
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
        if let Some((event_ms, q)) = text.lines().rev().find_map(|l| parse_codex_line_with_ts(l, mtime_ms, now)) {
            hits += 1;
            if best.as_ref().is_none_or(|(best_ts, _)| event_ms > *best_ts) {
                best = Some((event_ms, q));
            }
            if hits >= 5 {
                break;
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

#[tauri::command]
fn fetch_quota(app: AppHandle) -> bool {
    // agy can be slow; never stack overlapping refreshes.
    if FETCHING.swap(true, Ordering::SeqCst) {
        return false;
    }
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
        let _ = app.emit(
            "live-quota",
            serde_json::json!({
                "providers": providers,
                "errors": errors,
                "partial": false,
                "ts": now_ms()
            }),
        );
    });
    true
}

#[tauri::command]
fn launch_flags() -> serde_json::Value {
    serde_json::json!({ "live": std::env::args().any(|a| a == "--live") })
}

// ---------- Commands ----------
#[tauri::command]
fn hook_status() -> serde_json::Value {
    serde_json::json!({
        "listening": HOOK_OK.load(Ordering::Relaxed),
        "address": format!("127.0.0.1:{HOOK_PORT}")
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
    // Bind before starting Tauri: if the port is held by another AI Quota Board instance,
    // bring that one to the front and exit instead of creating a second tray icon.
    let listener = match TcpListener::bind(("127.0.0.1", HOOK_PORT)) {
        Ok(l) => Some(l),
        Err(e) => {
            if hook_client("GET", "/health").is_some_and(|r| {
                r.starts_with("HTTP/1.") && r.contains(" 200 ") && r.contains(&format!(r#""app":"{APP_TAG}""#))
            }) {
                let _ = hook_client("POST", "/show");
                return;
            }
            eprintln!("hook server disabled: {e}");
            None
        }
    };

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![hook_status, show_capsule, hide_capsule, show_main, hide_main, set_pinned, fetch_quota, launch_flags])
        .setup(move |app| {
            if let Some(listener) = listener {
                HOOK_OK.store(true, Ordering::Relaxed);
                let handle = app.handle().clone();
                std::thread::spawn(move || serve(listener, handle));
            }

            // Tray
            let show_i = MenuItem::with_id(app, "show", "Show Board", true, None::<&str>)?;
            let cap_i = MenuItem::with_id(app, "capsule", "Show Capsule", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &cap_i, &sep, &quit_i])?;
            let icon = app.default_window_icon().cloned().ok_or("missing app icon (src-tauri/icons/icon.ico)")?;
            TrayIconBuilder::with_id("main")
                .icon(icon)
                .tooltip("AI Quota Board")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "show" => show_main_at(app, None),
                    "capsule" => show_capsule_window(app),
                    "quit" => app.exit(0),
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
        assert_eq!(p["antigravity"]["remaining"], 60.5);
        assert_eq!(p["claude"]["remaining"], 30.0);
        let (p, e) = agy_cards("nothing useful");
        assert!(p.is_empty() && e.len() == 3);
    }

    #[test]
    fn agy_parse_variants() {
        let ansi_pipes = "\x1b[36mGemini Models\x1b[0m | Weekly Limit Remaining 42% | 2026-12-12T23:53:58Z (in 3d)\n\
                          Gemini Models | Weekly Limit Remaining 88% | 2026-12-12T23:53:58Z\n\
                          Claude and GPT Models | Five Hour Limit | 75% | 2026-12-09T03:00:00Z\n";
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
    }
}
