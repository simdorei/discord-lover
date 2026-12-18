---
name: discord-remote
description: Operate the local Codex Discord Remote runtime, including status checks, restarts, archive-lock recovery, mirror mapping checks, and log triage. Use when the user asks about this Discord bridge, bot health, missing Discord messages, archive failures, mirror routing, or local deployment.
---

# Codex Discord Remote Operations

Use this skill for this repository and its local Windows bot runtime.

## Scope

- Treat the Discord bot runtime as a local service controlled by the repository scripts.
- Keep Discord bot tokens, guild IDs, channel IDs, and user-specific paths in `.env` or local state; do not hard-code secrets into plugin files.
- Prefer repo scripts and tests over ad hoc shell commands.
- Do not open extra Discord Web tabs for QA when an existing usable Discord tab/window is available.
- The plugin also packages `deep-interview` and `discord-remote-qa` skills.
- The bot exposes `/interview` and `!interview` for the clarification-first workflow.

## First Checks

1. Inspect the working tree before changing files:
   `git status --short --branch`
2. Check bot runtime status:
   `powershell.exe -NoProfile -ExecutionPolicy Bypass -File plugins/codex-discord-remote/scripts/status.ps1`
3. For archive lock failures, confirm the lock/process state before killing processes.
4. For mirror or steering issues, inspect `codex_discord_bot.log` and the mapped thread state before changing code.

## Operating Rules

- Do not revert user changes unless explicitly requested.
- Do not delete session, mirror, or Discord attachment data unless the user explicitly asks.
- For recursive deletion, resolve the absolute target path and confirm it remains under the intended repo or named target directory.
- If the remote is running, prefer a restart marker plus watchdog over force-killing the bot process.

## Useful Scripts

- `plugins/codex-discord-remote/scripts/status.ps1`: show git state, bot PID/process status, recent bot log tail, and bridge thread list.
- `plugins/codex-discord-remote/scripts/restart.ps1`: request a verified Rust restart through the Rust restart entry and watchdog.
- `plugins/codex-discord-remote/scripts/qa-smoke.ps1`: run deploy-oriented smoke checks.
- `scripts/Configure-UnattendedHost.ps1`: audit (`-Audit`, default read-only), apply (`-Apply`, admin required), or restore (`-Restore`, admin required) 24/7 Windows host settings (Windows Update auto-reboot block, no sleep/hibernate/monitor/disk/USB suspend, disable Fast Startup, enable BSOD auto-reboot).

## Unattended Windows Host Setup

When setting up or auditing a 24/7 unattended Windows PC for this runtime, follow [docs/windows-unattended-host.md](../../../../docs/windows-unattended-host.md):

1. Run read-only audit first:
   `powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/Configure-UnattendedHost.ps1 -Audit`
2. Only run `-Apply` with explicit user approval in an elevated PowerShell prompt.
3. Never try to mutate consumer BIOS settings from Windows or alter user passwords automatically; guide the user to `shutdown /r /fw /t 0` for `Restore AC Power Loss = Power On` and to blank-password local account (with RustDesk/Tailscale) or Sysinternals `Autologon64` (if RDP/SMB is needed).

## Sending Files To Discord

When the user asks to send, upload, attach, or deliver a file to Discord, start with the repo helper instead of saying there is no file-send path:

```powershell
.\target\release\cdr-runtime.exe --admin send-attachment --repo-root . --thread-ref <codex-thread-ref> --content-file .\caption.txt .\artifact.zip
```

- Prefer `--thread-ref` or `--work-thread` when sending to a mirrored Codex thread; use `--channel-id` only when the user gives a concrete Discord channel/thread id.
- Use `--content-file` for Korean or multiline captions so PowerShell encoding does not corrupt text.
- If the mirror target is stale, run `!mirror check` and `!mirror sync` before retrying.
- The sender does not retry an upload automatically. If delivery is uncertain, inspect Discord before any explicit retry; do not send a second copy just because the receipt was lost.
- This one-shot command reads mappings without migrating the bot DB. It accepts at most 10 files and 100 MiB combined as a local safety bound; Discord may reject a lower account/server limit and its actual error is reported.
- Do not use `!delete_archive` or archive deletion commands for file delivery.

## Interview Workflow

- For vague, broad, risky, or under-specified implementation requests, use the packaged `deep-interview` skill before coding.
- In Discord, use `/interview <request>` or `!interview <request>` to wrap the request in the Gajae-style clarification prompt.
- The interview must stop at a pending-approval ticket and wait for explicit user approval before implementation.
