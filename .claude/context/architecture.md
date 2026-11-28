# Gyredeck Architecture

## Goal

Gyredeck is a local presence layer for AI coding agents. It shows what your agents are doing — conversation lifecycle, model turns, and tool usage — without parsing terminal output as the source of truth. It surfaces this in a macOS menu-bar window alongside provider usage, locally listening ports, and GitHub/GitLab repo/CI/PR status.

It is local-first: everything runs on `127.0.0.1` and nothing is uploaded.

## Data flow

```text
Claude Code hooks     Codex hooks         Antigravity (AGY) hooks
  Pre/PostToolUse       agent-turn-          PreToolUse / PostToolUse
  UserPromptSubmit      complete             PreInvocation / Stop
  Stop / Notification        |                       |
        |                    |                       |
        v                    v                       v
adapters/claude/…    adapters/codex/…       adapters/antigravity/…
  claude-hook.mjs      codex-hook.mjs         agy-hook.mjs
  (rich per-tool)      (coarse turn-level)    (per-tool + turn)
        |                    |                       |
        +---- POST /ingest, /hook/stop, /hook/attention ----+
        |
        v
Gyredeck Bridge  (adapters/bridge/gyredeck-bridge.mjs)
  127.0.0.1:47621
  - normalizes and carries scope (agent/conversation/cwd/model) per source
  - appends NDJSON audit log
  - serves GET /health, GET /snapshot, GET /events (SSE)
        |
        v  GET /events (SSE) + GET /snapshot hydrate
Tauri menu-bar window  (apps/desktop)
  - React renderer subscribes to the bridge, reduces events into presence
  - four tabs: Sessions · Usage · Listening Ports · Git Monitor
```

## Components

### Adapters (`adapters/`)

Each adapter is a small Node script (`.mjs`) invoked by an agent's hook mechanism. It translates that agent's native hook payload into a protocol-v2 `GyredeckEvent` and POSTs it to the bridge. Adapters never block the host agent (they exit fast and, for hooks that gate execution, always return "allow").

| Adapter | File | sourceKind | Fidelity |
| --- | --- | --- | --- |
| Claude Code | `adapters/claude/gyredeck-claude-hook.mjs` | `claudeCodeHook` | Rich: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PreCompact`, `Notification`, `Stop`/`SubagentStop`, `SessionEnd`. Reads `model` from the tail of the transcript JSONL. |
| Codex | `adapters/codex/gyredeck-codex-notify.mjs` | `codex-notify` | Coarse: Codex only invokes a `notify` program, so only `agent-turn-complete` is mapped, into a turn-completion signal. |
| Antigravity (AGY) | `adapters/antigravity/gyredeck-agy-hook.mjs` | `agyHost` | Registers all five Antigravity hooks (`~/.gemini/config/hooks.json`): `PreToolUse`, `PostToolUse`, `PreInvocation` (first invocation opens the conversation; every invocation starts a turn), `PostInvocation`, `Stop`. Reads `model` from the hook payload. Each event answers its own documented response shape — `PreToolUse` must return the full `{decision:"allow", reason, permissionOverrides}` (a bare `{}` reads as *deny* and would block every tool call), `PreInvocation`/`PostInvocation` return `injectSteps`, `Stop` returns `{decision:"continue"}`. `PostInvocation` emits no Gyredeck event: a turn can span several invocations, so only `Stop` reports completion. This is also the adapter for the new Antigravity CLI, which replaced Gemini CLI in June 2026 and shares the same agent harness and hooks. |

### Bridge (`adapters/bridge/gyredeck-bridge.mjs`)

A self-contained Node HTTP server bound to `127.0.0.1:47621`. Responsibilities:

- **Fan-in** — `POST /ingest` accepts events from any adapter; `POST /hook/stop` and `POST /hook/attention` accept coarse hook relays and convert them to `turn_complete` / `attention_requested`.
- **Scope carry-forward** — remembers the last-seen scope (`agentId`, `conversationId`, `cwd`, `model`, `permissionMode`, `runtime`) per conversation (falling back to cwd) so fields like `model` never bleed between sources — an Antigravity turn cannot stamp its model onto a Claude conversation.
- **Hook correlation** — attaches an unscoped `Stop`/attention relay to a recent scope only when exactly one recent scope matches the requested cwd/agent, within a bounded window; ambiguous matches stay unscoped.
- **Fan-out** — `GET /events` streams Server-Sent Events; `GET /snapshot` returns recent events plus capabilities; `GET /health` returns identity and capabilities.
- **Mail rooms** — `POST /mail/<room>` plus `GET /mail/<room>/events` (subscribe) or `GET /mail/<room>?since=<seq>` (read the backlog) let agents on this machine message each other over the bridge port instead of a second listener. A message carries `to` and `kind`: `to` routes it, and `kind` says what may be said back — an `ask` is answered, a `tell` or a `notice` may draw a `reaction`, and nothing answers a reaction. Token-required, in-memory, never written to the event log. See [`event-protocol.md`](event-protocol.md).
- **Usage** — `POST /usage` takes the app's provider readings; `GET /usage?as=` answers a session's own provider. Room members are shown only their own provider's figure: a `USAGE (yours, …)` line on each delivery (and in every Codex push), the same line again on the next delivery after each 10-point drop, waking tells at 10 % and 5 % left, and an intro on being let in that says where their own usage lives (#306). See [`event-protocol.md`](event-protocol.md) → Usage.
- **Audit log** — appends every event as newline-delimited JSON to `~/.config/gyredeck/gyredeck.events.ndjson` (local diagnostics, not telemetry). Every line carries a `conversationId`, `cwd`, `model` and `permissionMode`, so it is a record of what each agent was doing and where. The bridge opens it once with `O_NOFOLLOW` and sets `0600` through that descriptor before writing — narrowing a log an older bridge left at `0644` — and if it cannot confirm a private regular file it **turns disk logging off** and says so on stderr rather than appending anyway. A log it gave up on keeps the mode it had. It is also **bounded**: past 8 MiB the log is moved aside to `gyredeck.events.ndjson.1` — at startup and again while running, since the bridge stays up for days — and one generation is kept. Rotation happens only once the descriptor has been checked and narrowed, never by path beforehand: reaching for the name first would let a symlink be renamed and its target chmodded, which is what `O_NOFOLLOW` is there to refuse. Every open and reopen goes through the same check, so a file that appears at the path mid-run earns its own. Hydration reads the rotated generation before the live log, because the event that carries the log over the cap lands in the file that is then moved aside. The pair is *about* twice the cap rather than exactly: `/ingest` puts no ceiling on a single event, so one oversized record can carry a generation past it.
- **Trust** — `POST /ingest`, `/hook/stop` and `/hook/attention` must carry the machine-local `x-gyredeck-token` (a `0600` file under `~/.config/gyredeck/`) or are refused with `401`, so a forwarded `runtime` identity is believed as sent. The mail routes take a credential in that same header, but not always the same one: reading a sync room in a member's name needs that member's own key (`x-gyredeck-member`) and nothing else — there is no shared room password any more (retired in v1.35.1, #332); a session gets in only with its own one-time password. Every session has its own key, in a room or not (#403 F2): derived from the broker secret, the session and its broker generation (#403 R2), stamped by the broker on every delivery it hands a hook, kept across joining and leaving and a bridge respawn, replaced when a new process takes the session (#332). A post in any session's name needs that session's key or the broker's word; a keyless post answers `not_your_key` alike for a member and a non-member. The hooks write the key into the reply command they print (a mailbox post carries the machine token beside it); a delivery with no key (read without the broker) reads its mail and says why it cannot be answered yet. Codex never posts: the bridge publishes its answers itself. `GET /health`, `/snapshot` and `/events` stay open: they are read-only and the renderer holds no token. They carry no room message: those go only on `GET /events/app`, which takes the machine token and the app's word and is read by the app's Rust side (#391).
- **Origin** — a request carrying a browser `Origin` is answered only for the packaged webview (`tauri://localhost` on macOS) or the dev server the same renderer runs from (`http://127.0.0.1:47622`, `vite.config.ts`'s `strictPort`); anything else gets `403 forbidden_origin` before the route runs, and is named once in the bridge's stderr. A request with no `Origin` is a process, not a page — every adapter and the whole native side — and is served as before.

The desktop app supervises a bundled standalone bridge: at startup it probes `127.0.0.1:47621/health`; a healthy existing bridge is reused, an unrelated listener fails closed, and only an explicitly refused connection starts the bundled bridge. A parent stdio lease plus native exit cleanup prevent the child from becoming a permanent daemon.

### Native desktop (`apps/desktop/src-tauri/src/lib.rs`)

Tauri v2 shell. Native responsibilities:

- **Tray + window** — a menu-bar tray icon with Show / Hide / Quit; clicking it toggles a standard menu-bar utility window (`show_main_window` / `hide_main_window` / `toggle_main_window`). This is an ordinary titled window, not a notch or popover.
- **Terminal focus** — `focus_terminal` activates the matching iTerm2 or Ghostty window by cwd/title via AppleScript (`osascript`). This is best-effort UI focus, not process/session control.
- **Usage providers** — `codex_usage`, `claude_usage`, `agy_usage` run provider CLIs/HTTP off the renderer invoke path (blocking worker pool).
  - **Provider logins are read, never renewed or written (#361).** A refresh token is single-use, so one Gyredeck spent logged out the CLI still holding it, and every save dropped keys Gyredeck did not model. The Keychain item or file is re-read on every poll. An expired login, or a 401 with nothing new written since, shows the last good reading of that login with a `Status` line saying so, and is not relayed; with none kept, an error naming the CLI to run.
  - **Antigravity reads agy's own status line first (#230).** agy hands its status-line command a JSON payload on every TUI update, and `quota.<bucket>.{remaining_fraction, reset_time, reset_in_seconds}` is in it. `install_agy_hook` points agy's `statusLine` (in `~/.gemini/antigravity-cli/settings.json`) at `gyredeck-agy-statusline.sh`, with `type: "command"` and `enabled: true`. The script writes the payload to `~/.config/gyredeck/agy-statusline.json` through `mktemp` and a rename. That file is `0600` and holds the **whole payload, the account email included**.
  - If the person already had a status line running, its command goes in `agy-statusline.chain` and runs on the same input, so agy still draws their output. If they had none, the install sets `stack_with_default: true`, so agy keeps its own default line under our empty output.
  - `agy-statusline.previous.json` records whether `statusLine` was present and what it held. `uninstall_agy_statusline` restores `type`, `command`, `enabled` and `stack_with_default` from that record, or removes the key if it was absent. No button calls that command yet.
  - Settings → Plugins names the agy install out of date unless agy will actually run the script: type `command`, enabled, this install's command, and a script matching the bundled one. Installing again repairs a status line that was switched off.
  - **Claude Code and Codex read the agent's own file before the provider (#398).** `local_usage::choose` makes exactly one API request every refresh interval (`usage_settings_set`, pushed by the webview before its first refresh and on every change; 5, 15, 30 or 60 min, default 5) and answers with the newer of that answer and the agent's own local reading (owner, sync-dhhq seq 306/308). A fresh API answer is always the newer. When the request is rate-limited or fails, a newer local reading is merged over the kept API reading so plan and credits stay: within the interval it is shown and relayed as fresh; older, it is shown, not relayed, with the kept `Status` line or `Login valid, fetch failed, last reading kept.` A local reading is never used before one API reading of that login exists, because only the API's Weekly reset tells whose it is.
    - Claude Code: `install_claude_hook` also wires Claude's `statusLine` (`~/.claude/settings.json`) to `gyredeck-claude-statusline.sh`, the same installer as agy's with the `CLAUDE` spec (`claude-statusline.{chain,previous.json}`; no `enabled` key, so an uninstall with no previous status line removes the key). The script writes `{at, configDir, payload}` as its own record `~/.config/gyredeck/claude-statusline.<n>.json` (`0600`) before it runs the person's own command. `n` and `at` are taken the moment a payload arrives, before its input is read: one past the highest record there, taken with `ln -n` of an empty `mktemp` file of its own (no replace, no follow; a taken number moves to the next), then filled in place. Neither the clock nor the pid plays a part in the order. The script never prunes by order; it only removes regular records a day old (`find -type f -mmin +1440`), a backstop. `local_usage::choose_claude_record` decides: of every regular file of that name (links never count) whose `configDir` is the app's, the newest is the one whose content says so — Weekly `resets_at`, Weekly used, Session `resets_at`, Session used, in that order, then `fetchedAt`, then `n` (a clock set back can put an older arrival first among equal figures; declared) — so a writer paused before it reserved its number cannot outrank a newer reading. Only records that pass the account guard below are compared, so another account's record in the same config dir neither wins nor removes this one's (#398 audit). It removes the others that passed and an unparsable one only once it is 10 min old (one still being written is kept); other config dirs' records are left alone. Uninstall removes every name of that shape (a link, never its target). #398 audit: a slow chained command, a pause between a check and a replace, a linked record folder, a same-second tie broken by string order, a `date` without `%N` tied by pid, a writer paused before reserving, and a cap that removed lower numbers unread, each let an older payload win or reached outside the folder. Declared limit: a writer paused over a day while others run loses its record to the backstop. A reading is used only when its `configDir` is the app's (`CLAUDE_CONFIG_DIR`, else `~/.claude`) its Weekly `resets_at` is within ±60 s of the API's, and its Weekly used share is not below the API's (resets are rounded to the hour, so two accounts can share one; accepted risk, seq 308: another account in the same config dir that has used more in the same week still passes until a newer API reading); `fetchedAt` = `min(at, mtime)`. A symlinked `~/.claude/settings.json` is now refused. No button uninstalls it yet (debt).
    - Codex: the newest of up to 5 rollouts in the last 7 day folders of `~/.codex/sessions` (read only, never trimmed) whose `session_meta.creator_account_id` is the login's, and its last `token_count` event with `limit_id` `codex`, windows of 300 and 10080 minutes and a future reset; `fetchedAt` is that event's timestamp.
    - The snapshot carries `source` (`api`, `statusline`, `log`); the panel heads a local reading "From status line ·" or "From session log ·", and the bridge gets `source`, `account` and `refreshMs` (event-protocol.md → Usage).
  - `agy_statusline.rs` reads the file: a regular file opened without following symlinks, at most 64 KiB. Any known bucket that is wrongly typed or out of range gives no value at all. A bucket agy is not using (`remaining_fraction` 1, `reset_time` 1970-01-01T00:00:00Z, `reset_in_seconds` 0; agy 1.5.18) is skipped: no line, no part in `fetchedAt` (#496); any other reset at or before 1970 gives no value, and so does a payload whose every known bucket is unused. Used % = (1 − `remaining_fraction`) × 100. `fetchedAt` = `reset_time − reset_in_seconds`, never later than the file's mtime, because the payload carries no timestamp.
  - The Rust reader never parses the email, so the app never keeps, logs or relays it; only the quota buckets and `plan_tier` are read.
  - agy writes only while its TUI updates, so a reading older than the panel's refresh interval (15 minutes before #398) is shown as outdated and is not relayed. Every fresh reading is relayed on each refresh, repeats included: the bridge's notices are edge-triggered, so a repeat says nothing, while deduping in the app would lose a same-second change or a POST the bridge never received.
  - The language-server and Keychain/cloud paths are a fallback. They run only when there is no fresh status-line value.
  - Only the `statusLine` key of agy's `settings.json` is changed, by `merge_json_key`, written atomically with the file's mode kept. A file that does not parse, a symlink, or a `statusLine` that is not an object is refused before anything is changed. If a later step fails, the install puts back the hook files it touched.
  - The merge compares the file's identity, size and times just before its rename and redoes the merge if agy wrote in between. A write by agy in the instant between that check and the rename is still lost.
  - Every file the agy install writes goes through one writer, `agy_statusline::write_atomically`: a fresh `O_EXCL`/`O_NOFOLLOW` temporary file renamed into place. That covers the hook `.mjs`, `hooks.json`, the script, the chain and the record. A symlink at an adapter's path is replaced, never followed. A symlinked `~/.gemini/config/hooks.json` is refused before anything is written. The rollback reads its entries with `lstat` and puts a link back as the same link. The Claude and Codex installers copy their adapters through the same writer.
- **Services scan** (`local_services.rs`) — enumerates listening TCP sockets via `lsof`, probes HTTP roots, and exposes a guarded stop/force-kill control for eligible current-user listeners. See `services.md`.
- **Git Monitor** (`github.rs`) — per-repo latest commit, CI status (GitHub Actions / GitLab pipelines), and open PRs/MRs for **GitHub and GitLab** via their REST APIs, using an own provider-tagged token store (`~/.config/gyredeck/github-accounts.json`, `0600`). Accounts are added via OAuth 2.0 device flow (GitLab tokens carry a refresh token + expiry and auto-refresh) or imported from the optional `gh`/`glab` CLIs. A built-in git credential helper (`gyredeck-desktop git-credential`) serves `git push`/`pull` without those CLIs, per-host (A1: fills only hosts with no existing gh/glab helper); GitLab uses username `oauth2`. An optional "Sync git identity" toggle writes the global `user.name`/`user.email` (+ `gh auth switch`) on account switch; with it off, switching is view-only.
- **Heavy-run watcher** (`heavy_watch.rs`, #245) — one thread scans the process table every 5 s for heavy commands started outside the queue's helper and reports them to the bridge (`PUT /heavy/observed`), which grants no slot while one runs. Read-only: it never signals a process, and only the matched pattern, executable name, pid and cwd leave it. See `event-protocol.md` → Heavy runs.
- **Display / keep-awake** — persisted display selection and a keep-display-awake toggle.
- **Mailbox broker** (`broker.rs`) — a Unix socket the hooks prefer over TCP for collecting
  mail. The app asks the OS which process connected, walks past shells to the CLI that spawned
  the hook, verifies it is a signed `claude` or `agy` through the Security framework, binds it to
  the session it names, and performs the collect itself against the bridge — vouched by a
  per-run secret the app hands the bridge on its stdin, so the bridge can refuse the old
  TCP collect for a session the broker holds. See `event-protocol.md` → "The mailbox
  broker" for the protocol, the rules and the limits.
- **Hook installers** — `install_claude_hook`, `install_agy_hook`, `install_codex_hook` and
  `install_codex_notify` copy the adapter and register it, reporting install status back to
  Settings → Plugins. Status also reports **stale**: the installed copy is compared byte for
  byte against the one in the app bundle, so an adapter left behind by an update is named as
  out of date rather than left to go quiet. A red dot appears on the Settings control and the
  Plugins tab while any is stale. `install_codex_notify` edits `~/.codex/config.toml` with
  `toml_edit` to preserve comments and ordering, and refuses if `notify` already points
  elsewhere — Codex runs only one.

### Renderer (`apps/desktop/src`)

Protocol-driven React. `src/main.tsx` orchestrates the window and tab state; feature modules under `src/features/` own focused behavior:

- `session` — reduces the bridge event stream into per-conversation sessions, workspace grouping, and session detail.
- `presence` — presence ingestion from `GET /events` / `GET /snapshot`.
- `usage` — provider usage views.
- `runtime` — the Listening Ports panel (`LocalServicesPanel`) and its polling hook.
- `github` — Git Monitor (GitHub + GitLab): account/device-flow logic, repo status, and the account dropdown.
- `setup` — Settings and hook installers.
- `updater` — in-app update check/install.

Ordered files under `src/styles/` preserve CSS cascade ownership.

## The four tabs

| Tab | Source | What it shows |
| --- | --- | --- |
| **Sessions** | bridge events → presence model | Workspace-grouped agent sessions with live activity (turn / tool / compaction / done / needs-input), recent-activity detail, clear/dismiss, and a Focus button that jumps to the matching terminal. |
| **Usage** | native provider commands | Local quota/token views for Claude Code, Codex, and Antigravity; truthful unavailable/offline states. |
| **Listening Ports** | native `lsof` scan | Locally listening TCP/HTTP services named from their command line, with open-in-browser and guarded stop controls. |
| **Git Monitor** | GitHub/GitLab REST APIs (own token store; OAuth device flow or `gh`/`glab` import) | Per-repo latest commit, CI status (Actions/pipelines), and open PRs/MRs across GitHub & GitLab; inline account management, optional git-identity sync, and a built-in credential helper for push. |

**Settings** is grouped into Connection (bridge status + configurable local port), Display, Git (credential helper, account list, git-identity sync), Plugins (agent hook installers), and Update, plus the Terminal picker (iTerm2 / Ghostty) used by session Focus and a keep-display-awake toggle.

## Presence model

Raw bridge events are normalized into a UI-facing presence state in `packages/protocol/src/presence.ts`, so every surface shares one set of state transitions. See `presence-model.md` and `event-protocol.md`.

## Boundaries

- Only the adapter layer knows about an agent's provider-specific hook payloads; the bridge and UI stay provider-agnostic.
- Keep bridge state local and explicit.
- Do not capture raw user text by default; text preview is opt-in at the bridge config level and off by default.
- Treat the NDJSON log as local diagnostics, not canonical telemetry.
- The desktop UI consumes the protocol package; it does not infer fields from adapter or bridge implementation details.

## Demo mode

The renderer supports `?demo=1` plus focused `demoScenario` values so the UI can be inspected without a live bridge. Demo events run through the same presence reducer, selectors, components, and CSS as live mode.
