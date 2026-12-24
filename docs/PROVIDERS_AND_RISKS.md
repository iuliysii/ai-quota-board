# Providers and risks

How quota data can (and cannot) be obtained per provider, safest first.

| Provider | Safest source | Exact remaining %? | Risk |
|---|---|---|---|
| Claude | Claude/GPT pool via `agy usage` (opt-in Live mode); native Claude Code has no local quota file, only session logs for burn rate | Yes for the Antigravity Claude pool; native subscription only via unofficial private endpoint (not adopted) | agy route: low. Unofficial endpoint: high — can break anytime, possible ToS / forced-logout risk |
| Codex | **Read-only local Codex CLI session logs** (`~/.codex/sessions`): last account-level `rate_limits` event (`limit_id` missing or `codex`) has primary (5h) + secondary (weekly) used_percent and resets_at (opt-in Live mode). Per-model buckets are ignored. | Yes, as of the last Codex run (marked stale after reset passes) | Local logs: low. Unofficial endpoint: medium-high, not adopted — never trigger token refresh/write-back |
| Gemini | Via `agy usage` Gemini Models pool (opt-in Live mode); manual otherwise | Yes, through Antigravity | Low via official CLI. Scraping Google cookies: **red line, never** |
| Antigravity | **Official `agy usage` CLI** (opt-in Live mode): prints Gemini Models + Claude/GPT pools, weekly + 5h remaining % and reset times | Yes | Low: official CLI in your own signed-in session; the app never sees credentials. Probing private ports / reverse-engineering login state: high, not adopted |

Principles:

- Default zero outbound network: local files + `127.0.0.1` loopback hook only. Hook POSTs require a per-launch token (`%LOCALAPPDATA%\AIQuotaBoard\hook-token.txt` or `QB_HOOK_TOKEN`); this stops other users/sandboxed processes, while a process already running as you can read the token file (same boundary as Jupyter token files).
- `agy` is resolved via `QB_AGY`, then known absolute install paths, then PATH last, so a writable PATH directory cannot shadow the real CLI. `agy usage` rows must say Used or Remaining; ambiguous rows are rejected rather than guessed.
- Any network adapter must show target domain, risk level and data flow before enabling, and stays off until the user explicitly opts in.
- No provider key/token/prompt collection or upload, no third-party analytics SDKs.
- No browser cookie extraction, ever.
