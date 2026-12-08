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
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent};

const HOOK_PORT: u16 = 47831;
const MAX_BODY: usize = 16 * 1024;
const PROVIDERS: [&str; 4] = ["gemini", "antigravity", "claude", "codex"];
const STATUSES: [&str; 3] = ["running", "completed", "waiting_approval"];

static HOOK_OK: AtomicBool = AtomicBool::new(false);
static PINNED: AtomicBool = AtomicBool::new(false);
static LAST_HIDE: AtomicU64 = AtomicU64::new(0);
static SUPPRESS_BLUR_UNTIL: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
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
    reset_at: Option<u64>,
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
        413 => "Payload Too Large",
        _ => "Error",
    };
    write!(
        s,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()
}

fn route(method: &str, path: &str, body: &[u8], app: &AppHandle) -> (u16, String) {
    let bad = |m: &str| (400, format!(r#"{{"error":"{m}"}}"#));
    match (method, path) {
        ("GET", "/health") => (200, r#"{"ok":true}"#.into()),
        ("POST", "/task") => {
            let Ok(t) = serde_json::from_slice::<TaskIn>(body) else {
                return bad("invalid JSON, expected {source,title,status,progress}");
            };
            let Some(task) = t.sanitize() else {
                return bad("status must be running, completed or waiting_approval");
            };
            let _ = app.emit("task-update", &task);
            (200, r#"{"ok":true}"#.into())
        }
        ("POST", "/quota") => {
            let Ok(q) = serde_json::from_slice::<QuotaIn>(body) else {
                return bad("invalid JSON, expected {provider,remaining,resetAt}");
            };
            let provider = q.provider.trim().to_ascii_lowercase();
            if !PROVIDERS.contains(&provider.as_str()) || !q.remaining.is_finite() {
                return bad("provider must be gemini, antigravity, claude or codex; remaining must be a number");
            }
            let out = Quota { provider, remaining: q.remaining.clamp(0.0, 100.0), reset_at: q.reset_at, ts: now_ms() };
            let _ = app.emit("quota-update", &out);
            (200, r#"{"ok":true}"#.into())
        }
        _ => (404, r#"{"error":"not found"}"#.into()),
    }
}

fn handle_conn(mut s: TcpStream, app: &AppHandle) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 8192 {
            return respond(&mut s, 413, r#"{"error":"headers too large"}"#);
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut req = lines.next().unwrap_or_default().split_whitespace();
    let (method, path) = (req.next().unwrap_or_default(), req.next().unwrap_or_default());
    let (mut len, mut origin) = (0usize, false);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().unwrap_or(usize::MAX),
                "origin" => origin = true,
                _ => {}
            }
        }
    }
    // Browsers always send Origin on POST: reject them so web pages can't drive the capsule.
    if origin {
        return respond(&mut s, 403, r#"{"error":"browser requests are rejected"}"#);
    }
    if len > MAX_BODY {
        return respond(&mut s, 413, r#"{"error":"body too large"}"#);
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    let (code, msg) = route(method, path, &body, app);
    respond(&mut s, code, &msg)
}

fn serve(listener: TcpListener, app: AppHandle) {
    for stream in listener.incoming().flatten() {
        let app = app.clone();
        std::thread::spawn(move || {
            let _ = handle_conn(stream, &app);
        });
    }
}

// ---------- Window helpers ----------
fn place_near(w: &WebviewWindow, p: PhysicalPosition<f64>) {
    let (ww, wh) = w.outer_size().map(|s| (s.width as i32, s.height as i32)).unwrap_or((380, 580));
    let (px, py) = (p.x as i32, p.y as i32);
    let (mut x, mut y) = (px - ww / 2, py - wh - 12);
    if let Ok(mons) = w.available_monitors() {
        let hit = mons.iter().find(|m| {
            let (mp, ms) = (m.position(), m.size());
            px >= mp.x && px < mp.x + ms.width as i32 && py >= mp.y && py < mp.y + ms.height as i32
        });
        if let Some(m) = hit {
            let (mp, ms) = (m.position(), m.size());
            x = x.min(mp.x + ms.width as i32 - ww - 8).max(mp.x + 8);
            if y < mp.y {
                y = py + 12; // taskbar at the top
            }
        }
    }
    let _ = w.set_position(PhysicalPosition::new(x, y));
}

fn show_main_at(app: &AppHandle, pos: Option<PhysicalPosition<f64>>) {
    let Some(w) = app.get_webview_window("main") else { return };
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
// 2. Codex CLI session logs (~/.codex/sessions/**/*.jsonl) — read-only local files;
//    the last `rate_limits` event carries used_percent + resets_at.
// No browser cookies, no key/token reading, nothing leaves the device from here.

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct LiveQuota {
    remaining: f64,
    reset_at: Option<String>, // ISO string (agy) — parsed by the frontend
    reset_at_ms: Option<u64>, // epoch ms (Codex log)
    detail: String,
    source: String,
    stale: bool,
}

fn agy_candidates() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("QB_AGY") {
        v.push(p);
    }
    v.push("agy".into());
    v.push(r"D:\Programs\AntigravityCLI\agy.EXE".into());
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        v.push(format!(r"{local}\Programs\Antigravity\agy.exe"));
        v.push(format!(r"{local}\Programs\AntigravityCLI\agy.exe"));
    }
    v
}

fn run_agy_usage() -> Result<String, String> {
    let mut last_err = String::from("agy not found");
    for cand in agy_candidates() {
        let mut cmd = std::process::Command::new(&cand);
        cmd.arg("usage");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match cmd.output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                if out.status.success() && text.contains("Limit Remaining") {
                    return Ok(text);
                }
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_err = if err.is_empty() { text.trim().to_string() } else { err };
                if last_err.contains("sign in") {
                    return Err("agy not signed in (open Antigravity CLI once to sign in)".into());
                }
            }
            Err(e) => last_err = format!("{cand}: {e}"),
        }
    }
    Err(last_err)
}

// Parse lines like:
// Gemini Models\tWeekly Limit Remaining\t81%\t2026-12-12T23:53:58Z
fn parse_agy_usage(text: &str) -> serde_json::Map<String, serde_json::Value> {
    // (group, window) -> (remaining, reset_iso)
    let mut pools: std::collections::HashMap<(String, String), (f64, String)> = Default::default();
    for line in text.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 4 {
            continue;
        }
        let group = cols[0].trim().to_ascii_lowercase();
        let window = if cols[1].contains("Weekly") {
            "weekly"
        } else if cols[1].contains("Five Hour") {
            "5h"
        } else {
            continue;
        };
        let pct: f64 = cols[2].trim().trim_end_matches('%').parse().unwrap_or(f64::NAN);
        if !pct.is_finite() {
            continue;
        }
        let reset = cols[3].trim().to_string();
        let reset = if reset.starts_with("1970-") { String::new() } else { reset };
        pools.insert((group, window.into()), (pct.clamp(0.0, 100.0), reset));
    }
    let get = |group: &str, window: &str| pools.get(&(group.into(), window.into())).cloned();
    let mut out = serde_json::Map::new();
    // Gemini card: Gemini Models 5h ring, weekly in the detail line.
    if let Some((rem, reset)) = get("gemini models", "5h") {
        let weekly = get("gemini models", "weekly")
            .map(|(w, _)| format!("Weekly {w:.0}% left · "))
            .unwrap_or_default();
        out.insert("gemini".into(), serde_json::to_value(LiveQuota {
            remaining: rem,
            reset_at: if reset.is_empty() { None } else { Some(reset) },
            reset_at_ms: None,
            detail: format!("{weekly}Gemini Models 5h · agy usage"),
            source: "agy usage".into(),
            stale: false,
        }).unwrap());
    }
    // Antigravity card: Claude/GPT pool 5h ring (the other Antigravity pool).
    if let Some((rem, reset)) = get("claude and gpt models", "5h") {
        let weekly = get("claude and gpt models", "weekly")
            .map(|(w, _)| format!("Weekly {w:.0}% left · "))
            .unwrap_or_default();
        out.insert("antigravity".into(), serde_json::to_value(LiveQuota {
            remaining: rem,
            reset_at: if reset.is_empty() { None } else { Some(reset) },
            reset_at_ms: None,
            detail: format!("{weekly}Claude/GPT 5h · agy usage"),
            source: "agy usage".into(),
            stale: false,
        }).unwrap());
    }
    // Claude card: Claude/GPT weekly ring (native Claude Code has no local quota
    // file; this is the Claude pool she actually spends through Antigravity).
    if let Some((rem, reset)) = get("claude and gpt models", "weekly") {
        let five = get("claude and gpt models", "5h")
            .map(|(w, _)| format!("5h {w:.0}% left · "))
            .unwrap_or_default();
        out.insert("claude".into(), serde_json::to_value(LiveQuota {
            remaining: rem,
            reset_at: if reset.is_empty() { None } else { Some(reset) },
            reset_at_ms: None,
            detail: format!("{five}Claude/GPT weekly · agy usage"),
            source: "agy usage".into(),
            stale: false,
        }).unwrap());
    }
    out
}

fn codex_live_quota() -> Result<LiveQuota, String> {
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        .map_err(|_| "no home dir".to_string())?;
    let root = std::path::Path::new(&home).join(".codex").join("sessions");
    let mut files: Vec<(SystemTime, std::path::PathBuf)> = Vec::new();
    fn walk(dir: &std::path::Path, depth: usize, out: &mut Vec<(SystemTime, std::path::PathBuf)>) {
        if depth > 4 {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, depth + 1, out);
                } else if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                    if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                        out.push((m, p));
                    }
                }
            }
        }
    }
    walk(&root, 0, &mut files);
    files.sort_by(|a, b| b.0.cmp(&a.0));
    if files.is_empty() {
        return Err("no Codex session logs found".into());
    }
    for (mtime, path) in files.iter().take(20) {
        // Read only the tail: session files can be large, rate_limits repeats.
        let Ok(mut f) = std::fs::File::open(path) else { continue };
        use std::io::{Seek, SeekFrom};
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(2 * 1024 * 1024);
        if f.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        for line in text.lines().rev() {
            if !line.contains("\"rate_limits\"") || !line.contains("\"primary\":{") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            let rl = &v["payload"]["rate_limits"];
            let primary = &rl["primary"];
            let Some(used) = primary["used_percent"].as_f64() else { continue };
            let resets_s = primary["resets_at"].as_u64().unwrap_or(0);
            let weekly = rl["secondary"]["used_percent"].as_f64()
                .map(|u| format!("Weekly {:.0}% left · ", (100.0 - u).clamp(0.0, 100.0)))
                .unwrap_or_default();
            let seen = mtime.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let stale = resets_s > 0 && resets_s * 1000 < now_ms();
            return Ok(LiveQuota {
                remaining: (100.0 - used).clamp(0.0, 100.0),
                reset_at: None,
                reset_at_ms: if resets_s > 0 { Some(resets_s * 1000) } else { None },
                detail: format!("{weekly}Codex 5h · session log{}", if stale { " (stale, run Codex to refresh)" } else { "" }),
                source: "codex log".into(),
                stale: stale || seen + 6 * 3600 < now_ms() / 1000,
            });
        }
    }
    Err("no rate_limits in recent Codex session logs".into())
}

#[tauri::command]
fn fetch_quota(app: AppHandle) {
    std::thread::spawn(move || {
        let mut providers = serde_json::Map::new();
        let mut errors = serde_json::Map::new();
        match run_agy_usage() {
            Ok(text) => providers.extend(parse_agy_usage(&text)),
            Err(e) => {
                for id in ["gemini", "antigravity", "claude"] {
                    errors.insert(id.into(), e.clone().into());
                }
            }
        }
        match codex_live_quota() {
            Ok(q) => {
                providers.insert("codex".into(), serde_json::to_value(q).unwrap());
            }
            Err(e) => {
                errors.insert("codex".into(), e.into());
            }
        }
        let _ = app.emit("live-quota", serde_json::json!({
            "providers": providers, "errors": errors, "ts": now_ms()
        }));
    });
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
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![hook_status, show_capsule, hide_capsule, show_main, hide_main, set_pinned, fetch_quota, launch_flags])
        .setup(|app| {
            // Hook server: bind synchronously so hook_status is accurate from the start.
            match TcpListener::bind(("127.0.0.1", HOOK_PORT)) {
                Ok(listener) => {
                    HOOK_OK.store(true, Ordering::Relaxed);
                    let handle = app.handle().clone();
                    std::thread::spawn(move || serve(listener, handle));
                }
                Err(e) => eprintln!("hook server disabled: {e}"),
            }

            // Tray
            let show_i = MenuItem::with_id(app, "show", "Show Board", true, None::<&str>)?;
            let cap_i = MenuItem::with_id(app, "capsule", "Show Capsule", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &cap_i, &sep, &quit_i])?;
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("missing app icon"))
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
