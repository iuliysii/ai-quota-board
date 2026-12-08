# Capsule hooks setup

The app listens on `127.0.0.1:47831` (loopback only). Push task state:

```powershell
Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/task -ContentType 'application/json' `
  -Body '{"source":"claude","title":"Refactor auth","status":"waiting_approval","progress":60}'
```

Statuses: `running`, `completed`, `waiting_approval` (pulsing orange).

Quota updates can also be pushed:

```powershell
Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/quota -ContentType 'application/json' `
  -Body '{"provider":"claude","remaining":42}'
```

Providers: `gemini`, `antigravity`, `claude`, `codex`.

## Claude Code

Add hooks in `~/.claude/settings.json` that POST on notification / stop events, e.g. a `Notification` hook for `waiting_approval` and a `Stop` hook for `completed`, each running a one-line `curl`/`Invoke-RestMethod` to the endpoint above.

## Generic scripts

Wrap any long-running command: POST `running` before, `completed` after. Browser-originated requests (with `Origin`/`Referer`) are rejected by design.
