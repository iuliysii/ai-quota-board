# Capsule hooks setup

The app listens on `127.0.0.1:47831` (loopback only). Every POST must carry the
per-launch hook token in the `X-QB-Token` header. On each start the app writes a
fresh random token to `%LOCALAPPDATA%\AIQuotaBoard\hook-token.txt` (your user
profile only); read it in your hook script. Alternatively set the `QB_HOOK_TOKEN`
environment variable (16+ characters) before launching the app and use that value
in hooks — then no token file is written. Values shorter than 16 characters are
ignored and the app falls back to the token file (noted in the board's hook
status). Requests without a valid token get
`401`; browser-originated requests are rejected; POSTs are rate-limited.

Push task state:

```powershell
$t = Get-Content "$env:LOCALAPPDATA\AIQuotaBoard\hook-token.txt"
Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/task -ContentType 'application/json' `
  -Headers @{'X-QB-Token' = $t} `
  -Body '{"source":"claude","title":"Refactor auth","status":"waiting_approval","progress":60}'
```

Statuses: `running`, `completed`, `waiting_approval` (pulsing orange).

Quota updates can also be pushed:

```powershell
$t = Get-Content "$env:LOCALAPPDATA\AIQuotaBoard\hook-token.txt"
Invoke-RestMethod -Method Post -Uri http://127.0.0.1:47831/quota -ContentType 'application/json' `
  -Headers @{'X-QB-Token' = $t} `
  -Body '{"provider":"claude","remaining":42}'
```

Providers: `gemini`, `antigravity`, `claude`, `codex`. An authenticated quota
push switches that card to the "Local log" data source automatically.
`GET /health` needs no token and only reports app name/version.

## Claude Code

Add hooks in `~/.claude/settings.json` that POST on notification / stop events, e.g. a `Notification` hook for `waiting_approval` and a `Stop` hook for `completed`, each running a one-line `curl`/`Invoke-RestMethod` to the endpoint above (include the `X-QB-Token` header).

## Generic scripts

Wrap any long-running command: POST `running` before, `completed` after. Browser-originated requests (with `Origin`/`Referer`) are rejected by design. Capsule tasks expire automatically if updates stop (running 30min, waiting_approval 2h).
