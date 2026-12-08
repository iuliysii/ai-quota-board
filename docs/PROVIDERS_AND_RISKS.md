# Providers and risks

How quota data can (and cannot) be obtained per provider, safest first.

| Provider | Safest source | Exact remaining %? | Risk |
|---|---|---|---|
| Claude | Read-only local Claude Code session logs (`~/.claude/projects` JSONL) for burn rate; manual calibration for the cap | Only via unofficial private usage endpoint (opt-in, off by default) | Local logs: low. Unofficial endpoint: high — can break anytime, possible ToS / forced-logout risk |
| Codex | Read-only local Codex CLI session logs (`~/.codex/sessions`); manual calibration | Only via unofficial endpoint reusing local auth | Local logs: low. Unofficial: medium-high — never trigger token refresh/write-back, it can kick the running CLI offline |
| Gemini | Local CLI stats / manual quota template + local counting | No official remaining-quota API for subscriptions/AI Studio | Manual/local: low. Scraping Google cookies: **red line, never** |
| Antigravity | Manual calibration + countdown + demo (MVP default); reserved adapter slot for an official status output if one appears | Manual only for now | Manual: low. Probing private ports / reverse-engineering login state: high, not adopted |

Principles:

- Default zero outbound network: local files + `127.0.0.1` loopback hook only.
- Any network adapter must show target domain, risk level and data flow before enabling, and stays off until the user explicitly opts in.
- No key/token/prompt collection or upload, no third-party analytics SDKs.
- No browser cookie extraction, ever.
