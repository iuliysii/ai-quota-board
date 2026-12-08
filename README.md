# AI Quota Board for Windows

A lightweight Windows tray board for tracking AI subscription quotas — Gemini, Antigravity, Claude and Codex — with quota rings, reset countdowns, burn-rate estimates and a floating task capsule.

macOS has menu-bar quota tools; Windows was missing one. This fills the gap.

## Features

- **Tray popover board**: one card per provider (Gemini / Antigravity / Claude / Codex) with an SVG quota ring, remaining percent, reset countdown, and an ETA estimate from your recent burn rate ("empty in ~3h" vs "lasts until reset").
- **Floating task capsule**: an always-on-top pill showing agent task state — running, completed, or **waiting for approval (pulsing orange)** — so you notice when an agent is blocked on you.
- **Local hook server**: `POST http://127.0.0.1:47831/task` with `{"source":"claude","title":"...","status":"waiting_approval","progress":60}` drives the capsule from Claude Code hooks, Codex notify, or any script. Loopback only; browser-originated requests are rejected.
- **Demo mode**: simulated data out of the box, so you can see the UI before calibrating anything.
- **Live quota (opt-in, off by default)**: enable in Settings to show real numbers — Gemini + Claude/GPT pools from the official `agy usage` CLI, Codex from its local session log `rate_limits`. Refreshes every 5 minutes. The app itself makes no network requests; `agy` talks to Google in your own signed-in session. Launch with `--live` to enable on start.
- **Manual calibration**: enter remaining percent + reset time per provider; stored locally, burn-rate ETA improves as samples accumulate.

## Privacy & risk model (read this)

- **Zero telemetry, no account, no key/token collection, no cookie extraction.** Data stays on your device.
- Live quota is **opt-in and off by default**. When enabled, the only outbound traffic is the official Antigravity CLI (`agy usage`) running locally in your signed-in session; Codex numbers come from read-only local session logs. No unofficial private endpoints are used — they can break anytime and may violate provider ToS.
- We will never add browser-cookie extraction: it is a security red line and gets open-source binaries flagged as infostealers by antivirus software.
- See [docs/PROVIDERS_AND_RISKS.md](docs/PROVIDERS_AND_RISKS.md) for per-provider data-source feasibility and risk levels.

## Build (Windows)

Prerequisites: [Rust](https://rustup.rs), Node.js, Microsoft Edge WebView2 (preinstalled on Windows 11 and current Windows 10).

```powershell
npm install
npm run tauri build
```

The NSIS installer / portable exe lands in `src-tauri/target/release/`.

For development: `npm run tauri dev`.

> Note: the frontend is plain HTML/CSS/JS (no build step) in `src/`; the backend is Tauri v2 (Rust) in `src-tauri/`. The bundled `icon.ico` is a placeholder — replace it before a public release.

## Capsule hooks

See [docs/HOOKS_SETUP.md](docs/HOOKS_SETUP.md) for Claude Code / generic script examples.

## Roadmap

- v0.1: tray board + capsule + demo/manual data + local hooks (this release)
- v0.2: live quota via official `agy usage` + Codex session log (opt-in) — done; next: history charts
- Later: multi-window quotas (5h + weekly), history charts

## License

MIT
