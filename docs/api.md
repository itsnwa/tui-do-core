# API v0

Base URL: the contents of `~/.tui-do/core/endpoint` (default `http://127.0.0.1:47821`).

Every route except `/v0/health` needs a token, sent as `Authorization: Bearer <token>` or as a `?token=` query parameter (browsers can't set headers on WebSockets): the core's own token from `~/.tui-do/core/token`, or a [paired client's](#paired-clients) token. Errors are JSON: `{ "error": "message" }`.

## Session object

```json
{
  "id": "my-task",
  "alive": true,
  "exitCode": null,
  "agent": "claude",
  "status": {
    "state": "blocked",
    "reason": "question",
    "detail": "Which approach?",
    "since": "2026-11-12T00:31:02.123Z",
    "seq": 1794440939049,
    "source": "hooks"
  },
  "agentState": "waiting",
  "agentDetail": "Which approach?",
  "pid": 12345,
  "cols": 120,
  "rows": 40,
  "labels": { "remote": "true" }
}
```

- `id` — chosen by the client; letters, digits, `-`, `_` and `.`, up to 200 characters, and not only dots.
- `exitCode` — set once the session ended; `null` while running or when it was killed by a signal.
- `agent` — set for sessions started with an `agent` (`"claude"`, `"codex"`).
- `status` — what the agent is doing; see [Status](#status). Left out for a session without an agent, and by cores before 0.3.18.
- `agentState` — `status` in three words, for clients from before it: `idle`, `working` or `waiting` (`blocked`, `failed`, and `ready` unless it just started or was interrupted, are `waiting`).
- `agentDetail` — while `agentState` is `waiting`, the status's `detail`; left out when unknown or not waiting (cores 0.3.17 and later).
- `labels` — free-form string tags, stored and returned as given.

### Status

One answer to "what is this agent doing", the same for every client. Draw it as it is; don't derive it from output or from `agentState`.

| `state` | Means | `reason` |
| --- | --- | --- |
| `starting` | the session is up, its agent hasn't reported yet | |
| `working` | the agent is in a turn | `turn` |
| `blocked` | it can't go on without an answer | `permission`, `question`, `plan` |
| `ready` | its turn is over; the next move is yours | `finished`; `interrupted` (you stopped it); `background` (it left agents of its own running and comes back by itself); `started` (no prompt yet); `quiet` (guessed: no output for 2 s); `idle` (a core or hooks from before statuses) |
| `failed` | its turn ended on an error | the error: `rate_limit`, `overloaded`, `server_error`, … |
| `ended` | the agent exited (the session's shell may live on), or the session did | |

- `detail` — one line for a person: the question, the permission (`Allow Bash: cargo test?`), the error, or the last line of its reply. Left out when there's none.
- `since` — when it took this status.
- `seq` — grows with every change of a session's status, also across restarts of the core. Keep the status with the highest `seq` you've seen for a session; then a list fetched a moment ago can't undo an event that arrived since.
- `source` — `hooks` (the agent's hooks said so), `claude` (Claude's own status did, see below), `inferred` (guessed from output, for agents without hooks) or `core` (the core knows: it started or ended the session).

How it's known, for Claude: every hook in the settings file runs `tui-do-core hook`, which appends the event to the session's log; the core keeps the tool calls under way and what each asks the user, so one tool finishing doesn't hide another's open permission prompt, and a new core reads the log from the start. Claude has no hook for a turn you interrupt (Esc) or for a permission prompt being answered. For those the core reads Claude's own status file (`~/.claude/sessions/<pid>.json`: `busy`, `idle` or `waiting`) once a second, and when it has changed since the hooks last spoke and the two still disagree a second later, Claude's wins. That file isn't documented by Claude Code; without it a session goes by its hooks alone. Codex has hooks of the same kind, with one for an interrupted turn; they're in its own `hooks.json` (see [Coding agents on a machine](#coding-agents-on-a-machine)) and run once the user has trusted them there. Nothing says when a Codex permission prompt is answered, so an approved command stays `blocked` until it has run. A hook only reports when it runs inside the session its environment names: its process has to descend from the session's holder (`TUI_DO_SESSION_HOLDER`, cores 0.3.23 and later). Codex is started with `--no-daemon` (where it has the flag): its shared background server runs every session's hooks in the server's own environment, where they can't tell which session they report for. Codex's `notify` command still reports the end of each turn, which counts also where its `Stop` hook isn't trusted (each hook is trusted by itself). Until any hook is trusted, that's all Codex reports, and the rest is inferred.

## HTTP

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/health` | | `{ name, version, apiVersion, device: { id, name }, home: { id, name, address?, generation } }` (no token needed; see [Finding the home](#finding-the-home)) |
| `GET` | `/v0/device` | | `{ id, name, remoteAccess, tailscaleAddress, platform, version }` |
| `PATCH` | `/v0/device` | `{ name?, remoteAccess? }` | same as `GET`. With `remoteAccess` on, the core also listens on this machine's Tailscale address (same port, token still required); it never listens on other interfaces. |
| `GET` | `/v0/sessions` | | `[Session]` |
| `POST` | `/v0/sessions` | Spawn request | `Session` |
| `GET` | `/v0/sessions/{id}` | | `Session` or 404 |
| `DELETE` | `/v0/sessions/{id}` | | 204; kills the process, forgets the session and deletes its uploads and [images](#images) |
| `POST` | `/v0/sessions/{id}/input` | `{ "data": "ls\n" }` | 204 |
| `POST` | `/v0/sessions/{id}/resize` | `{ "cols": 120, "rows": 40 }` | 204 |
| `GET` | `/v0/sessions/{id}/snapshot` | | `{ data, alive, exitCode, session }` |
| `POST` | `/v0/sessions/{id}/files` | `{ "fileName": "shot.png", "dataBase64": "…" }` (up to 32 MB) | `{ path }`: where it's saved on this machine, in `uploads/<id>/`, for the session's program to read. A taken name gets a number. Uploads are deleted with the session, or after 7 days |
| `GET` | `/v0/sessions/{id}/media` | | `{ media: [Image] }`: the [images](#images) its agent looked at or sent, oldest first (cores 0.3.38 and later) |
| `GET` | `/v0/sessions/{id}/media/{name}` | | the image's bytes, with its `Content-Type`. Its name changes with its content, so it can be cached for good |
| `POST` | `/v0/sessions/{id}/media` | `{ "path": "/tmp/shots/home.png" }` | `Image`: an image file on this machine, kept with the session's images as `opened`, for showing a path from its terminal. The same image the session has already is answered as it was kept. A full path or one from `~/`; 404 when there's no file, 413 over 25 MB, 415 when it isn't a PNG, JPEG, GIF or WebP |

### Spawn request

```json
{
  "id": "my-task",
  "argv": ["/bin/zsh", "--login"],
  "cwd": "~/code/project",
  "env": { "PATH": "..." },
  "cols": 120,
  "rows": 40,
  "agent": "claude",
  "labels": {}
}
```

All fields except `id` are optional. An empty `argv` runs the user's default shell as a login shell. An empty `env` inherits the core's environment; a non-empty one replaces it. `cwd` may start with `~/`. If a live session with this id exists it's returned unchanged; a dead one is replaced.

With `"agent": "claude"` the core adds `TUI_DO_CLAUDE_SETTINGS` (a Claude Code settings file with hooks that report its [status](#status)) and `TUI_DO_CLAUDE_STATE_FILE` to the environment. Start Claude with `claude --settings "$TUI_DO_CLAUDE_SETTINGS"` to get exact statuses.

### Images

A terminal can't show the screenshots an agent takes and looks at, so the core keeps them with the session for clients to show beside it. On `PostToolUse` the hook (`tui-do-core hook`, see [Status](#status)) keeps:

- the images the tool handed the agent: a `Read` of an image file, a tool that returns one (a screenshot from a browser or the screen), and in any of the shapes Claude and Codex hand their hooks (Claude's `{ type: "image", file: { base64 } }`, content blocks, MCP's `{ type: "image", data }`, OpenAI's `input_image` data URLs, `Bash` output that's an image);
- the image files Claude sends the user with `SendUserFile`, with its caption;
- for Codex's `view_image`, the file at its path, when the hook isn't handed the image itself.

Only PNG, JPEG, GIF and WebP, told by their bytes, up to 25 MB. The image kept is the one the agent saw, so a large one comes resized, as the Claude app shows it. They're kept on the session's machine in `claude-hooks/media/<id>/`, each named after its file (else the tool) and a hash of its content, so the same image is kept once per session. An image the agent sends after it looked at it is said again, as `sent` with its caption: the list has it once, as and where it was said last, and its `sessionMedia` comes again, so a client replaces the one it has by `name`. A session's images are deleted with the session, and any image after 7 days.

```json
{
  "name": "home-3f1a9c0b72de.png",
  "at": "2026-12-02T08:12:33.120Z",
  "kind": "seen",
  "tool": "Read",
  "source": "/tmp/shots/home.png",
  "caption": "Before and after",
  "type": "image/png",
  "size": 48213
}
```

- `kind` — `seen` (the agent looked at it), `sent` (the agent sent it to you) or `opened` (opened from the terminal with `POST …/media`).
- `tool` — the tool it came through; left out for `opened`.
- `source` — the file it came from, as the agent or the client named it; left out for an image a tool made.
- `caption` — what the agent said with an image it sent; left out when there's none.

A new image comes as a [`sessionMedia`](#events) event. A fleet device's sessions' images are reached through `/v0/devices/{id}/sessions/{session}/media…` on the home.

### Snapshots

`data` is the session's screen and scrollback as VT escape sequences. Reset a terminal of the session's size and write `data` into it to reproduce the screen, cursor, styles and terminal modes. The color palette is left out so clients keep their own theme.

## WebSockets

All messages are JSON text frames.

### `GET /v0/sessions/{id}/attach` and `?cols=&rows=`

One session. With `cols` and `rows`, the session takes that size for this connection first (see [Several clients on one session](#several-clients-on-one-session)), so the snapshot arrives at it. The server first sends

```json
{ "type": "snapshot", "data": "<VT>", "session": { ... } }
```

then that session's events (see below) in order, with nothing lost or repeated between the snapshot and the first event. A `snapshot` message always means *reset, then write*: it's sent again if the client fell too far behind to receive every event. The socket closes after `sessionRemoved`.

Client → server:

```json
{ "type": "input", "data": "ls\n" }
{ "type": "resize", "cols": 120, "rows": 40 }
{ "type": "snapshot" }
```

`snapshot` asks for the screen again (answered with a `snapshot` message, in order with the events), for a client that wants its emulator to match the core's exactly, say after another client changed the size.

With `?paced=1`, the client answers every `output` and `snapshot` message with `{ "type": "ack" }`, and the server keeps at most 64 KB unacknowledged, joining what waits into larger messages. When output has waited more than a second, or a client stops acknowledging, the waiting output is dropped and the next `output` message brings the terminal to the current screen, leaving its scrollback alone. A slow link then stays about a second behind at worst. `sessionResized`, `sessionExited` and `sessionRemoved` keep their order with the output before them.

### `GET /v0/events` and `GET /v0/events?output=1`

Every session. The server first sends `{ "type": "sessions", "sessions": [Session] }`, then events. `output` events are only included with `?output=1`; `?output=first` includes only each session's first one. If the client fell behind, the server sends `{ "type": "resync", "sessions": [Session] }`; clients mirroring output should fetch fresh snapshots.

Client → server (one connection keeps keystrokes for all sessions in order):

```json
{ "type": "input", "id": "my-task", "data": "ls\n" }
{ "type": "resize", "id": "my-task", "cols": 120, "rows": 40 }
```

### Events

```json
{ "type": "sessionCreated", "session": { ... } }
{ "type": "output", "id": "my-task", "data": "text with VT sequences" }
{ "type": "sessionExited", "id": "my-task", "exitCode": 0 }
{ "type": "sessionRemoved", "id": "my-task" }
{ "type": "sessionStatus", "id": "my-task", "status": { "state": "blocked", "reason": "question", "detail": "Which approach?", "since": "…", "seq": 1794440939049, "source": "hooks" } }
{ "type": "agentState", "id": "my-task", "state": "waiting", "detail": "Which approach?", "seq": 1794440939049 }
{ "type": "sessionTyped", "id": "my-task" }
{ "type": "sessionQuiet", "id": "my-task" }
{ "type": "sessionResized", "id": "my-task", "cols": 120, "rows": 40 }
{ "type": "sessionMedia", "id": "my-task", "media": { "name": "home-3f1a9c0b72de.png", "kind": "seen", … } }
```

`output` data is always valid UTF-8; a character split across PTY reads is held back until it's complete. `sessionQuiet` fires when a session has produced no output for 2 seconds. `sessionResized` fires when the PTY takes another size (see [Several clients on one session](#several-clients-on-one-session)). `sessionMedia` (cores 0.3.38 and later) fires when the session has another [image](#images), with the image.

`sessionStatus` (cores 0.3.18 and later) carries a session's new [status](#status) whenever it changes, also when the session ends (`ended`, just before `sessionExited`). `agentState` follows it when the three-word state changed too, for clients from before statuses; its `seq` is that status's, so a client that takes `sessionStatus` ignores an `agentState` with a `seq`. An `agentState` that's `waiting` can carry `detail`; cores before 0.3.10 never send it. `sessionTyped` fires the first time someone types in a session after its status last changed, while it's `waiting` in the three-word sense (cores 0.3.12 and later).

## Notes for clients

- The core doesn't answer terminal queries (device attributes, cursor position reports); the client's terminal emulator does, by sending its replies as input. If several clients are attached, each answers.
- While a full-screen app uses the alternate screen, snapshots don't include the primary screen's scrollback.

### Several clients on one session

A session has one PTY, so one size. The core remembers the size each WebSocket connection asked for (per session), and the PTY follows the client in use:

- A `resize` on a socket applies, and is remembered for that connection.
- `input` from a connection whose size isn't the PTY's gives it its size back first, when it's something typed: anything but escape sequences alone (a terminal's answers to queries are left alone), or a lone Esc.
- When a connection closes, a session that had its size goes back to the size of the connection that used it before, or, with none left, to the size it was started with or last given over HTTP.

Every size change goes out as `sessionResized`. Output always matches the PTY's size, so a client showing a session at another size should size its emulator to the PTY (scaling it to fit, say) until the user types there. Input over HTTP doesn't take the size.

# Workspace

The core serves one workspace: a folder of markdown files with YAML frontmatter (`tasks/`, `projects/`, `plans/`, `daily/`, `weekly/`, `attachments/`). Files are read and written exactly like the original TUI-DO app, so the folder can be shared with it (and synced with iCloud). Until a workspace is set, these routes return `409`.

Writes are atomic and serialized: task IDs are never handed out twice, and creating something whose name is taken picks a free slug (`my-task-2`) instead of overwriting. Errors: `404` not found, `400` invalid input.

Only the [home core](#the-home-role) writes the workspace. Every other core serves a read-only copy: reads work there, and anything that changes the workspace (any non-`GET` request to `/v0/tasks…`, `/v0/projects…`, `/v0/plans…`, `/v0/daily…`, `/v0/weekly…` or `/v0/workspace`) answers `409 { error, home }`, where `home` says where to send it. While the home moves, the home answers those with `503`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/workspace` | | `{ workspacePath }` (`null` if not set) |
| `PUT` | `/v0/workspace` | `{ path }` (absolute) | `{ workspacePath }` |

## Tasks

```json
{
  "slug": "my-task", "id": "26-058", "title": "My task", "state": "in-progress",
  "project": "tui-do", "due": "2026-11-20", "recurrence": null, "plan": "26-058-cosmic-thor",
  "position": -12, "completed": null, "created": "2026-11-07T09:00:10.859Z", "attachments": []
}
```

`state` is `not-started`, `in-progress` or `completed`; `recurrence` is `daily`, `weekly`, `monthly`, `yearly`, `weekdays` (Monday to Friday), `days:mon,wed,fri` (those days of the week, any of `mon` to `sun`), `hours:N` (every N hours from `at`, N from 1 to 24) or `null`. Detail responses add `description` (the markdown body). A task that runs on another machine has `device`; one whose work was opened as a pull request has `pr`, its URL (see [Pull requests](#pull-requests)). A task with a time or a schedule has the fields in [Scheduled tasks](#scheduled-tasks).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/tasks?project=&state=&due=&completedWithin=` | | `[Task]`, sorted: open tasks by due date then position, then completed tasks, most recent first. `due` also matches recurring tasks that fall on that date. `completedWithin` is a number of days: tasks completed longer ago are left out. |
| `POST` | `/v0/tasks` | `{ title, project?, due?, recurrence?, description?, at?, tz?, autostart? }` | Task + `description`. An unknown `recurrence`, an `at` that isn't `HH:MM` or an unknown `tz` is refused with `400`. |
| `GET` | `/v0/tasks/lookup?ref=58` | | Task by short ID (`58`, `#58`, `26-058`; bare numbers are this year's) or slug |
| `GET` | `/v0/tasks/{slug}` | | Task + `description` + `content` |
| `PATCH` | `/v0/tasks/{slug}` | any of `{ title, state, project, due, recurrence, plan, description, pr, at, tz, autostart }` (`null` clears `due`, `recurrence`, `plan`, `pr`, `at`, `tz`, `autostart`) | Task + `description`. Completing a recurring task moves it to its next occurrence still to come instead. A `state` that isn't one of the three is refused with `400` (cores 0.3.17 and later). |
| `DELETE` | `/v0/tasks/{slug}` | | Undo token `{ task, planSnapshot, attachmentSnapshots }`; also deletes the task's plan and stored attachments |
| `POST` | `/v0/tasks/restore` | the undo token | Task + `description` |
| `POST` | `/v0/tasks/{slug}/reorder` | `{ direction: "up" \| "down", project? }` | `{ success, error? }` (moves within the same due date) |
| `POST` | `/v0/tasks/{slug}/attachments` | `{ filePath }` or `{ fileName, dataBase64 }` (stored under `attachments/<slug>/`; the request can be up to 32 MB, so a file of about 24 MB) | Task + `description` |
| `POST` | `/v0/tasks/{slug}/attachments/remove` | `{ filePath }` | Task + `description` |
| `GET` | `/v0/tasks/{slug}/attachments/{index}` | | the file at that position in the task's `attachments`, with a `Content-Type` from its extension. Files stored with the task (under `attachments/`) are in the workspace on every machine; an attachment that's a path elsewhere is only found on the machine it's on. |
| `POST` | `/v0/tasks/{ref}/artifacts` | `{ title, slug?, description?, author?, html?, files?, url? }` (up to 32 MB) | `{ artifact, path, rawPath?, exportPath?, taskSlug, taskId }`. Stores HTML/files under `artifacts/<task-slug>/<slug>/` in the workspace (replicated with the rest of the workspace) or links an external `url`, and records the artifact in the task's `artifacts` list. |
| `DELETE` | `/v0/tasks/{slug}/artifacts/{artifactSlug}` | | `{ deleted, taskSlug, taskId, slug }`. Removes the artifact from the task and deletes its stored files from the workspace. |
| `GET` | `/artifacts/` | `?token=` (sets `HttpOnly; Path=/artifacts` cookie and redirects) or cookie / Bearer | Built-in Artifacts gallery, task/artifact viewer (`/artifacts/t/{task}/{slug}`), raw files (`/artifacts/raw/{task}/{slug}/{*path}`), and standalone single-file HTML export (`/artifacts/export/{task}/{slug}`). |

Stored attachments are kept as absolute paths into the workspace of the home that stored them (`…/attachments/<task>/<file>`). Every core has a copy of that folder. So the MCP tools answer with this machine's path to the same file, `/attachments/{index}` serves it from the home's copy, and `/attachments/remove` takes any machine's path to it.

### Scheduled tasks

A task can be due at a time of day and start its agent by itself when it comes due (cores 0.3.28 and later):

```json
{
  "due": "2026-11-16", "at": "09:00", "tz": "Europe/Oslo", "recurrence": "weekdays",
  "autostart": { "agent": "claude", "model": "default", "effort": "high", "permissionMode": "auto", "device": "<device id>", "completeOnItsOwn": true },
  "lastRun": "2026-11-13 09:00", "skipped": 1, "nextRun": "2026-11-16T08:00:00.000Z"
}
```

- `at`: the time of day it's due, `HH:MM`, in `tz`, an IANA time zone (the home machine's when it has none). Clients set `tz` to their own along with `at`.
- `autostart`: the home core starts a coding agent on the task at each occurrence (`due` at `at`, or midnight without one), with these choices of [`POST /v0/tasks/{ref}/agent`](#coding-agents): `agent`, `model`, `effort`, `permissionMode` and `yolo`, on `device` (absent: the project's machine). The agent is asked to `Start working on task <id>. This is its scheduled run for 2026-11-16 09:00`. With `completeOnItsOwn`, it's also told to complete the task with a summary itself instead of asking you first.
- Occurrences that have already passed when a schedule is set or changed (`due`, `at`, `tz`, `recurrence` or turning `autostart` on) don't start a run.
- A run doesn't start while the previous one is still open (the task is `in-progress`, or its agent is working or needs you). That occurrence is skipped: `skipped` counts it, until the task is next completed.
- An idle session left from a finished run (its agent's turn is over, or it has exited) is closed before the next run starts.
- Occurrences that pass while the home core or the task's machine is down come to one run, for the latest of them: the task moves there (`due`, `at`), and `skipped` counts the others. A run whose machine can't be reached is tried again when the machine comes back, and every 5 minutes.
- `lastRun` is the occurrence the home core last started or skipped, so an occurrence is handled once, also after a restart or a move of the home. `nextRun` (computed, read-only) is when the next run starts, for a task with `autostart` that isn't completed.

Completing a recurring task (through `PATCH`, `/complete` or the MCP tool) moves it to the first occurrence after its current one that's still to come, so one finished late isn't due again right away. A task with `autostart` goes to its first occurrence still to come, which can be the one it's at (cores 0.3.30 and later): a run started by hand before its next occurrence is an extra one, its summary is kept as `### <now> · started by hand`, and the scheduled runs keep their times. `/complete` and `complete_task` keep each run's summary: the plan's `## Completion Summary` lists the runs newest first, each under `### <occurrence>` (with how many were skipped), and keeps the last 30. A new plan written with `update_plan` that leaves that section out keeps it.

### Activity

What each task shows, worked out by the home core so every client shows the same: one word from the task's `state` and the [status](#status) of its agent's session, wherever in the fleet that runs (cores 0.3.19 and later).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/activity` | | `{ "<task slug>": Activity }` for every task that isn't simply completed. A task that's missing shows `done` if it's completed, else `not-started`. Empty on a core that isn't the home. |

```json
{
  "state": "needs-you",
  "seq": 1794440939050,
  "device": "<device id>",
  "agent": "claude",
  "status": { "state": "blocked", "reason": "permission", "detail": "Allow Bash: cargo test?", "since": "…", "seq": 1794440939049, "source": "hooks" },
  "reachable": true
}
```

`state` is the first of these that applies:

| `state` | When |
| --- | --- |
| `done` | the task is `completed` |
| `needs-you` | its agent is `blocked` |
| `error` | its agent `failed` |
| `working` | its agent is `working` or `starting` |
| `ready` | its agent is `ready`: its turn is over, the next move is yours |
| `paused` | the task is `in-progress` and no agent runs for it |
| `not-started` | otherwise |

`device`, `agent`, `status` and `reachable` are there when the task has a running agent session: the one named after the task, on the machine the task runs on if it has one there, else wherever it runs. `reachable` is `false` when that machine has dropped off; `status` is then the last one heard. A completed task keeps an activity (`done`) for as long as its agent's session is still open.

`seq` grows with every change to a task's activity, also across restarts of the core. Keep the activity with the highest `seq` you've seen for a task, so a list fetched a moment ago can't undo an event. Changes arrive on `/v0/events` as `{ "type": "taskActivity", "task": "<slug>", "activity": Activity }`; `activity` is `null` when the task was deleted, or completed with no session left.

`docs/status-cases.json` has the rule as a table of cases, and the label and sort order the apps give each word.

### Agent workflow

These take a short ID or slug and answer like the TUI-DO MCP tools (business errors are `200` with an `error` or `warning` field).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `POST` | `/v0/tasks/{ref}/start` | `{ expectedProject? }` | `{ status: "started", task, plan: { slug, content } }`, or a `PROJECT_MISMATCH` warning with alternatives. Reserves a plan slug. |
| `PUT` | `/v0/tasks/{ref}/plan` | `{ content }` | `{ status: "updated", plan: { slug, task } }` |
| `POST` | `/v0/tasks/{ref}/complete` | `{ summary }` | `{ status: "completed" \| "recurring_advanced", task }`; the summary is stored in the plan as `## Completion Summary` (a recurring task's under its run, see [Scheduled tasks](#scheduled-tasks)). A recurring task's `task` has `nextDue`, and `nextAt` when it has a time. Without a summary: `SUMMARY_REQUIRED`. |

## Projects

`{ slug, title, muted, archived, created, machine, directory, remote }`. `directory` is on `machine`, a fleet device's id or the home core's own (cores 0.3.35 and later). When `machine` is `""`, it's on the code machine (`codeDevice` in [`/v0/fleet`](#fleet); the home core unless the home moved away from it). A client picks the folder on another machine with [`/v0/devices/{id}/fs/dirs`](#folders-on-a-machine). `remote` is a git URL the code can be fetched from (e.g. `https://github.com/owner/repo`); it's learned from the folder's `origin`, and a project can have only a remote. A task runs on another machine with a copy of it (see [Running a task on another machine](#running-a-task-on-another-machine)).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/projects` | | `[Project]` |
| `POST` | `/v0/projects` | `{ title, machine?, directory?, remote? }` | Project |
| `GET` | `/v0/projects/{slug}` | | Project + `content` |
| `PATCH` | `/v0/projects/{slug}` | any of `{ title, muted, archived, machine, directory, remote }` (`""` clears `machine` and `remote`) | Project. A new title renames the project and moves its tasks to the new slug. |
| `DELETE` | `/v0/projects/{slug}` | | `{ deleted }`. Also deletes the project's tasks, with their plans and attachments. |

## Plans

`{ slug, title, task, created }`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/plans` | | `[Plan]` |
| `GET` | `/v0/plans/{slug}` | | Plan + `content` (an empty placeholder if the plan hasn't been written yet) |
| `PUT` | `/v0/plans/{slug}` | `{ content, title?, task? }` | Plan |
| `DELETE` | `/v0/plans/{slug}` | | `{ deleted }` |

## Daily notes and weekly updates

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/daily` | | `[{ date, preview, summary }]`, newest first |
| `GET` | `/v0/daily/{YYYY-MM-DD}` | | `{ date, content, tasks }`: tasks due that day (incl. recurring) and undated tasks completed that day |
| `PUT` | `/v0/daily/{date}` | `{ content }` | `{ date }`; blank content deletes the note |
| `PUT` | `/v0/daily/{date}/summary` | `{ content, summary }` | `{ saved }`; only saved if the note still has `content` |
| `GET` | `/v0/weekly` | | `[{ weekId, generated, preview, summary }]`, newest first |
| `GET` | `/v0/weekly/{YYYY-Www}` | | `{ weekId, generated, content }` |
| `PUT` | `/v0/weekly/{week}` | `{ content, generated? }` | `{ weekId, generated }`; `generated: true` stamps it as freshly generated |
| `PUT` | `/v0/weekly/{week}/summary` | `{ content, summary }` | `{ saved }` |

## Events

`/v0/events` also carries `{ "type": "workspaceChanged", "areas": ["tasks", "plans"] }` when workspace files change, from the core or from outside (an editor, iCloud). Changes are coalesced over 150 ms. When a core opens another workspace folder, it sends one with every area (cores 0.3.19 and later).

# MCP (for coding agents)

The core is also the TUI-DO MCP server: 24 tools (`start_task`, `update_plan`, `complete_task`, `publish_artifact`, `delete_artifact`, `list_tasks`, `get_task`, `create_task`, `update_task`, `delete_task`, projects, plans, daily notes, weekly updates) with the same names, descriptions and parameters as the original Node server, so existing agent instructions keep working. Results are JSON text; business errors (unknown task, `PROJECT_MISMATCH`, `SUMMARY_REQUIRED`) are normal results with an `error` or `warning` field. `create_task` and `update_task` also take a schedule: `at`, `timezone` and `autostart` (with snake_case keys: `agent`, `model`, `effort`, `permission_mode`, `device`, `complete_on_its_own`), as in [Scheduled tasks](#scheduled-tasks). An agent can't schedule runs that ask for less permission than it does: `permission_mode` is `default` or `plan`, and `yolo` is refused. You set those in the app (`POST`/`PATCH /v0/tasks`).

`tui-do start-agent <id>` is for a task's own agent too (cores 0.3.46 and later): `POST /v0/mcp/call` with `start_agent` starts an agent on another task in that task's own session, like [`POST /v0/tasks/{ref}/agent`](#coding-agents), and the home runs it. Without `agent` it's the same kind as the one in `from_session`, the session the CLI is called from; `permission_mode` is `default` or `plan`. `start_task` takes `from_session` as well: in another task's session it starts nothing and answers `{ "warning": "OTHER_TASKS_TERMINAL", "message", "task", "terminal" }`. `tui-do start <id> --here` leaves it out. MCP clients don't see either.

Two ways in:

- **stdio** — register `tui-do-core mcp` as the server command (e.g. in `~/.claude.json`: `{"command": "/Users/me/.tui-do/bin/tui-do-core", "args": ["mcp"]}`). It forwards every call to the running core. When Claude Code launches it, it also passes along which Claude session that is, so `start_task` links the task to the session.
- **HTTP** — `/mcp` (MCP streamable HTTP), with the core's token as `Authorization: Bearer <token>`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `POST` | `/v0/mcp/call` | `{ name, arguments, session? }` | `{ result }` or `{ error }` (what `tui-do-core mcp` uses) |
| `GET` | `/v0/tasks/{slug}/claude-session` | | `{ sessionId, cwd, linkedAt }` or 404 |
| `PUT` | `/v0/tasks/{slug}/claude-session` | `{ sessionId, cwd }` (UUID, absolute path) | the stored link |
| `GET` | `/v0/tasks/{slug}/codex-session` | | `{ sessionId, cwd, linkedAt }` for the Codex session on this machine, or 404. Written by the sessions `POST /v0/tasks/{ref}/agent` starts, when a turn ends. |
| `GET` | `/v0/tasks/{slug}/gemini-session` | | `{ sessionId, cwd, linkedAt }` for the Antigravity (`agy`) session on this machine, or 404. Written by its hooks when a session starts or finishes a turn. |

# Paired clients

A client on another device (a phone, say) gets its own token from the home core instead of the core's token, so it can be revoked on its own. A client token opens every route except the ones below and the home role's plumbing (`/v0/home`, `PUT /v0/fleet/home`, `/v0/fleet/adopt`, `/v0/replica`), which only the core's own token can use (also through `/v0/devices/{id}/…`). The exception is the app on a Mac the home moved away from: its client (`manager: true` in the list) can also use the routes below on the home itself, so the Mac keeps managing phones. The core stores a SHA-256 hash of each client token in `clients.json`, never the token.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/clients` | | `[{ id, name, createdAt, lastSeenAt, manager, notifications }]` (`lastSeenAt` is updated at most every 10 minutes; `notifications`: whether it gets [notifications](#notifications)) |
| `POST` | `/v0/clients` | `{ name }` | `{ client, token }`. The token (`tdc_…`) is only returned here. |
| `DELETE` | `/v0/clients/{id}` | | 204. The token stops working, and the client's open WebSockets close. |

The TUI-DO Mac app pairs a phone with a QR code holding a link: `tuido://pair?address=<home core's Tailscale URL>&token=<client token>&name=<home core's name>`. Paired clients move with the home, so a client token keeps working after a move; the client finds the new address as described in [Finding the home](#finding-the-home).

## Notifications

The home core can tell a paired client when an agent on any machine waits for input, through Apple's push service (APNs). The client sends its device token while turning them on; it's stored with the client, so revoking the client stops them.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/notifications` | | `{ enabled, available, widgets, liveActivities }` for the calling client (the last two from cores 0.3.33). `available`: the home has an APNs key. Only a paired client's token can use these. |
| `PUT` | `/v0/notifications` | `{ enabled, deviceToken?, environment?, topic? }` | the same. Turning them on needs the APNs device token (hex), `environment` (`development` for builds signed for development, else `production`) and `topic` (the app's bundle id). Sending them again replaces the token. |
| `POST` | `/v0/notifications/test` | | 204 once a test notification is sent; 409 without an APNs key; 502 with APNs's reason if it refused. |

A session is notified when its [status](#status) starts calling for someone and still does 15 seconds later, once each time: `blocked`, `failed`, or `ready` because it `finished` (or went `quiet`). Not when you interrupted it, and not when it left agents of its own running. It's skipped once someone types in it (`sessionTyped`: they're answering), and for a client that has it open (`/attach`, directly or through `/v0/devices/{id}/…`). The notification's title is the task's title (or the session id) and the machine, its body the status's `detail`. A device on a core before 0.3.18 is notified for `waiting`, as before. Its payload has `link`: `tuido://session/<device id>/<session id>`. If APNs answers that a device token is no longer registered, the client's notifications turn off.

### Widgets and Live Activities

The home core also follows agents with pushes, to the clients that gave it their tokens (cores 0.3.33 and later). Both are budgeted by iOS and come on top of what the app does itself.

- **Widgets.** When what a task shows changes in a way widgets show (an agent starts, stops, asks something or finishes its turn, or a task under way is done or removed; not a task nobody started), each client's widgets are told to load again: `apns-push-type: widgets`, topic `<bundle id>.push-type.widgets`, `{ "aps": { "content-changed": true } }`. A burst of changes settles for 2 seconds first, and a client's widgets are told at most every 30 seconds.
- **Live Activities.** Each agent at work (its task shows `working`, `needs-you`, `error` or `ready`) has a Live Activity on the clients that turned them on. The home starts it with the client's push-to-start token, updates it with the activity's own token when the word or its detail changes, and ends it, dismissed at once, when the task shows anything else or the session moves to another machine. Topic `<bundle id>.push-type.liveactivity`; priority 10, or 5 for an update to `working`. A client that has a token for the session's activity already (after the core restarted, say) gets an update instead of a second one. Turning them on starts one for each agent at work then; the same start token sent again changes nothing. A start asks for the activity's own token (`input-push-token`, which iOS 18 needs to hand one out).

```json
{ "aps": { "timestamp": 1794440939, "event": "start", "input-push-token": 1,
  "content-state": { "state": "needs-you", "detail": "Allow Bash: cargo test?" },
  "attributes-type": "AgentAttributes",
  "attributes": { "device": "<device id>", "session": "fix-sync", "task": "26-1075", "title": "Fix the sync", "machine": "cube" },
  "alert": { "title": "Fix the sync", "body": "needs you on cube" } } }
```

`content-state` is `{ state, detail? }`: the task's word, and the status's `detail` while it calls for someone. Updates have `event: "update"`, ends `event: "end"` and `dismissal-date`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `PUT` | `/v0/notifications/widgets` | `{ token, environment, topic }` | the settings. `token` is the widgets' push token (hex), `topic` the app's bundle id. |
| `DELETE` | `/v0/notifications/widgets` | | the settings |
| `PUT` | `/v0/notifications/live-activities` | `{ enabled, startToken?, environment?, topic? }` | the settings. Turning them on needs the push-to-start token; turning them off forgets every token. |
| `PUT` | `/v0/notifications/live-activities/{device}/{session}` | `{ token }` | 204. The token of the client's Live Activity for that session, which it gets once the activity started. What the agent shows now is pushed to it right away; if it stopped meanwhile, the activity is ended instead and the token isn't kept. 409 while Live Activities are off. |
| `DELETE` | `/v0/notifications/live-activities/{device}/{session}` | | 204. The activity ended on the phone. |

Tokens APNs answers are no longer registered are forgotten: a widget or activity token on its own, a push-to-start token along with the client's Live Activities. The tokens are kept with the client in `clients.json`, so they move with the home and go when the client is revoked.

The APNs key is an auth key (`.p8`) from the Apple Developer portal with APNs enabled, from the team the app is signed by. Give it to the home core with `tui-do-core apns-key <AuthKey_KEYID.p8> <team id>`, which keeps it in `apns.json` in the core's folder (`0600`). A new home gets a copy when the home moves. The core sends with `curl` over HTTP/2.

## Dictation

A client records what's said and the home core turns it into text with its OpenAI key: `gpt-transcribe` transcribes, then `gpt-6-luna` (no reasoning, priority tier) tidies it: filler out, self-corrections applied, code spelled out in words written as code, never an answer. A transcript with none of those (no filler words, corrections, repeated words or spoken `dot`, `slash` and the like) is already punctuated and is used as it is, without tidying. Both are told what the session is about: its task's title and description, the project, and what the terminal shows, which also become the transcriber's `keywords`. A client keeps its own transcript and tidying to fall back on.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/dictation` | | `{ available }`: the core has an OpenAI key. |
| `PUT` | `/v0/dictation/key` | `{ openai }` | the same. The key is checked with OpenAI first (`400` with the reason if it's refused); `""` removes it. It's never sent back. |
| `POST` | `/v0/dictation/text` | `{ audioBase64?, heard, language?, session?, screen?, writing?, project?, tz? }` | `{ transcript, transcribed, text, title?, description?, due?, at?, recurrence?, project? }`. `audioBase64`: the recording as m4a (AAC), up to about 12 MB. `heard`: the client's own transcript, the `transcript` when there's no recording or no key, or transcribing failed (`transcribed: false`). `session`: the session's id (its task's slug). `writing`: `message` (the default), `task` (a whole new task) or `description` (more of a task's description). `project`: a new task's project, whose open tasks are context. `text`: `transcript` tidied (or as it is, when it's clean already), `null` without a key or when tidying failed. |

A new task (`writing: "task"`) comes back as its `title` and `description` (`""` when the title says it all), and `text` is the two together. With `tz`, the client's IANA time zone (cores 0.3.29 and later), the tidier is also told the date and time there and reads when the task is due: `due` (`YYYY-MM-DD`), `at` (`HH:MM`) and `recurrence` (as a task's), each `null` when it wasn't said, and those words stay out of the title and description. A recurrence or a time said without a date is due at its first occurrence still to come (a time alone, today). Without a `project`, it's also given the projects that aren't archived, and `project` is the slug of the one that was named, if any; their names are the transcriber's first `keywords` (cores 0.3.30 and later), and a name that stays in the title or description is spelled as the project's. A short transcript goes to the tidier even when it's clean when it may name a time or a day, and always when there are projects to pick from. Without `tz` the answer is as before, so a client that doesn't know the fields loses nothing.

The key is kept in `dictation.json` in the core's folder (`0600`); a new home gets a copy when the home moves. Requests go through `curl`. The core logs how long each step took (`transcribe_ms`, `tidy_ms`).

## Voice

Talking to TUI-DO out loud (the phone's voice screen and CarPlay) and asking through Siri, with the same OpenAI key, on the home only (`409` elsewhere, and `409` with a message to say aloud when there's no key). Cores 0.3.44 and later.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `POST` | `/v0/voice/session` | `{ tz?, language?, task? }` | `{ secret, expiresAt, model }`: a client secret for OpenAI's Realtime API (`gpt-realtime-2`), good for 10 minutes. The client opens `wss://api.openai.com/v1/realtime?model=<model>` with `Authorization: Bearer <secret>` and streams 24 kHz PCM16 both ways. The session it opens already has the instructions (the date and time in `tz`, the projects, what's overdue, due today, in progress and coming up, and `task` when the conversation is about one), semantic VAD, transcription in `language`, the voice and the tools. |
| `POST` | `/v0/voice/tool` | `{ name, arguments, tz? }` | The tool's output, to send back as the call's `function_call_output`; `{ error }` when it failed (still `200`). |
| `POST` | `/v0/voice/ask` | `{ text, previous?, locked?, tz?, language?, task? }` | `{ answer, responseId }`: a short answer for Siri to say, from `gpt-6-luna` with the same tools, run here. `previous`: an earlier `responseId`, to follow up on it. `locked`: asked from a locked phone, so only the tools that read (`agenda`, `list_tasks`, `get_task`, `list_projects`, `list_sessions`, `read_session`) or add a task (`create_task`) are given and run (cores 0.3.45 and later). |

The tools are the MCP tools `list_tasks`, `get_task`, `create_task`, `update_task`, `complete_task` and `list_projects`, the Assistant's `list_sessions`, `read_session` and `start_agent`, `agenda` (open tasks overdue, due today, in progress, and due in the next 7 days, in `tz`) and `ask_assistant` (`{ request }`: typed into the [Assistant](#the-assistant)'s conversation, which is started with it when it isn't running). Listed tasks come back briefly and long texts are cut at 4000 characters.

# Coding agents

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/agents` | | `{ claude, codex, gemini }`: what the agents installed on this machine offer, `null` for one that isn't installed. `claude`: `{ models: [{ value, label, description, effortLevels, supportsAutoMode }], permissionModes }` (the models `/model` lists, and the `--permission-mode` choices). `codex` and `gemini` (`agy`): `{ models: [{ slug, label, efforts }] }`. Cached for 30 minutes. Ask a fleet device through `/v0/devices/{id}/agents`. |
| `POST` | `/v0/tasks/{ref}/agent` | `{ device?, agent?, model?, effort?, permissionMode?, yolo?, includeUncommitted?, fromRemote?, resume?, worktree?, worktreePath?, cols?, rows? }` | `{ session, device, path, started }` |

`POST /v0/tasks/{ref}/agent` starts a coding agent on a task the way the Mac app does, so a client only picks the options:

- `device`: the machine to run on: a fleet device or the home core's own id (absent: the project's machine). On the project's machine the task works in the project's folder; on any other machine the task's code is handed over first, as with [`/handoff`](#running-a-task-on-another-machine) (`includeUncommitted` takes uncommitted changes along, `fromRemote` fetches the project's remote instead). The task's `device` is set to the machine, unless it works in place on the fleet's `codeDevice`, so a task without a `device` runs there. A project with only a remote goes through a handoff on the project's machine too.
- `agent`: `claude` (default), `codex`, or `gemini` (Antigravity CLI `agy`). `model` is Claude's `--model` value (`default` adds no flag) or a Codex/Antigravity model slug; `effort` is an effort level from `/v0/agents`; `permissionMode` is Claude's (`--permission-mode`) or Antigravity's (`--mode`: `auto`, `accept-edits`, `plan`); `yolo` skips permission prompts (and Codex's sandbox).
- `worktree` (Claude only): a name for a new git worktree (`--worktree`). `worktreePath`: a worktree that already exists, which Claude starts in instead. Cores before 0.3.3 ignore both.
- The session is the task's slug, a login shell in the project's folder (or the task's folder on the machine) with `agent` set. Once the shell prints its first output (or after 5 s), the core types the agent's command with the prompt `Start working on task <id>`.
- If the task's session is already running there, it's returned as it is with `started: false`.
- A session that starts puts the task `in-progress`, also one that was completed (cores 0.3.17 and later; before, only the agent's `start_task` did).

# The Assistant

A Claude Code session on the home core that isn't on any project: the user's agent for TUI-DO itself. It adds and lists tasks, starts agents on tasks, does work on any machine that needs no task, and sets up projects (cores 0.3.37 and later).

It's the session `tui-do.assistant` (task slugs never have a dot), labelled `role: assistant`, a login shell in `~/.tui-do/assistant` with `claude --settings "$TUI_DO_CLAUDE_SETTINGS" -n Assistant` typed into it, plus `--continue` when that folder has an earlier conversation. The core writes the folder's `CLAUDE.md` on each start; the user's own notes go in `CLAUDE.local.md`. It's attached, typed into and notified about like any other session.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/assistant` | | `{ session, device }`: the running Assistant on this core (`null` if none), and this core's id |
| `POST` | `/v0/assistant` | `{ fresh?, cols?, rows? }` | `{ session, device, started }`. Starts the Assistant, or answers with the running one (`started: false`). `fresh` ends a running one and starts a new conversation. Only on the home: elsewhere `409 { error, home }`. |

Its MCP server (`tui-do-core mcp`, which sees `TUI_DO_SESSION=tui-do.assistant`) lists seven more tools, and sends their calls to `POST /v0/mcp/call` with `assistant: true`. The home core runs them only for its own token, so neither paired clients nor other machines' agents can (but for `start_agent`, see [MCP](#mcp-for-coding-agents)):

- `list_machines`: the home and the fleet's machines, with whether each is online.
- `list_sessions { machine? }`: the live sessions on every machine (the Assistant's own left out), with their task, a worker's title, and the agent's state and question.
- `read_session { session, machine?, lines? }`: the session's last lines as plain text (80 by default, at most 500), read from its [snapshot](#snapshots).
- `start_agent { task_id, machine?, agent?, model?, effort?, permission_mode? }`: as [`POST /v0/tasks/{ref}/agent`](#coding-agents). `permission_mode` is `default` or `plan`; nothing skips permission prompts.
- `start_session { prompt, name, machine?, folder?, agent?, model?, effort?, permission_mode? }`: a worker on work that isn't a task. A login shell in `folder` (default `~`) on the machine (default the home), with the agent typed into it with the prompt. Its id is `worker.<name>` (numbered if that's taken), with labels `role: worker` and `title`.
- `list_folders { machine?, path? }`: [`/v0/fs/dirs`](#folders-on-a-machine) on that machine.
- `set_up_project { title, folder, machine?, clone?, github? }`: [`POST /v0/fs/repo`](#folders-on-a-machine) on the machine (default: the projects' machine), then a project with that folder, machine and remote.

# Fleet

A home core can know other machines' cores (devices) and forward requests to them, so a client only needs the home core's address and token. Device tokens stay on the home core (in `fleet.json`, readable only by its user) and are never returned to clients. Devices reach each other over Tailscale: turn on `remoteAccess` on each device (`PATCH /v0/device`).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/fleet` | | `{ generation, home: { id, name, platform, version }, codeDevice, devices: [{ id, name, address, platform, addedAt, online, version }] }` (reachability is checked live). `codeDevice` is the machine the projects' folders are on, unless a project names its own `machine`. |
| `POST` | `/v0/fleet/devices` | `{ address, token }` (e.g. `http://100.79.154.110:47821` and that core's token) | the device; it's asked who it is with the token first, so a wrong token or address is rejected. Adding a known device updates it. |
| `DELETE` | `/v0/fleet/devices/{id}` | | 204. The code machine, and a machine a project's folder is on, can't be removed (`409`, naming the projects). |
| `GET` | `/v0/fleet/sessions` | | sessions on this core and every reachable device, each with a `device` id. The devices' sessions are the ones their events told the home about, so nothing is asked and the answer is as current as `/v0/events` (cores before 0.3.19 asked each device, waiting up to 5 s). |
| any | `/v0/devices/{id}/…` | | forwarded to that device's `/v0/…` with its token, including WebSockets (`/v0/devices/{id}/sessions/{sid}/attach`, `/v0/devices/{id}/events`). `{id}` may also be the home core's own id. `502` if the device isn't reachable. |

### Folders on a machine

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/fs/dirs?path=` | | `{ path, parent, entries: [{ name, path, git }], truncated }`: the folders in `path` on this machine (default and `~`: the home folder), hidden ones left out, sorted by name. `git` says the folder is a git repo. Paths in the home folder come back as `~/…`; `parent` is `null` at `/`. At most 2,000 entries (`truncated`). `404` when there's no such folder. |

Ask another machine through `/v0/devices/{id}/fs/dirs?path=`, to pick a project's folder there (cores 0.3.35 and later).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `POST` | `/v0/fs/repo` | `{ path, clone?, github? }` | `{ path, remote, created }`: makes `path` (absolute or `~/…`) a git repo on this machine. Without `clone`, the folder is created if needed and gets `git init` with an empty first commit. With `clone`, a git URL is cloned into it, which must not exist yet or must be empty. `github` (`private` or `public`) creates a GitHub repo named after the folder with `gh` and pushes to it (not with `clone`, nor for a folder with a remote). A folder that's a git repo already is left as it is (`created: false`). `remote` is its `origin`. Cores 0.3.37 and later. |

## Installing on another machine

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `POST` | `/v0/fleet/install` | `{ host, port?, identityFile?, version?, instructions? }` | the new device, once it's installed and reachable (takes about a minute); `502` with the reason if it fails |

The home core connects with `ssh` (key-based, no prompts) to `host` (an alias from `~/.ssh/config`, `host` or `user@host`), and on that machine: downloads the GitHub release matching the home core's version for its platform (macOS arm64, Linux x86_64 or arm64), checks its SHA-256, installs it to `~/.tui-do/bin`, runs it as a systemd user service (Linux) or launchd agent (macOS), turns on remote access, and reports its Tailscale address and token, which the home core uses to add it to the fleet. Requires `curl`, `tar` and Tailscale on the target; on Linux, `loginctl enable-linger` keeps it running while you're logged out. Progress is sent on `/v0/events` as `{ "type": "installProgress", "host", "step" }`.

## Updating

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/update` | | `{ current, latest, canUpdate, rolledBack }`: this core's version, the newest GitHub release as last checked (the core checks when it starts and again when asked after 15 minutes, in the background; `null` until it knows), whether it can update itself, and `{ version, at }` if the last update didn't come up and the core went back (otherwise `null`) |
| `POST` | `/v0/update` | `{ version? }` (default: the latest) | `{ version }`, then the core restarts |
| `POST` | `/v0/fleet/devices/{id}/update` | `{ version?, instructions? }` | the device, once it's back on the new version |

A core updates itself by downloading the release for its platform, checking its SHA-256 and that it runs, putting it in place of `~/.tui-do/bin/tui-do-core` (the previous version waits beside it as `tui-do-core.previous`), then exiting; its service (the launchd agent or systemd user service both installs set up) starts the new one. A core that isn't running as that service refuses (`400`). Sessions keep running through the restart, and clients that were mirroring one should fetch a fresh snapshot when they reconnect, for the output they missed. If the new version doesn't report itself healthy on `/v0/health` for 10 seconds within 45, the machine switches back to the previous version and restarts it. Cores before 0.3 end their sessions when they update, including the update to 0.3.

On the home core, `POST /v0/fleet/devices/{id}/update` has the device update itself and waits until it's back on the new version (up to 90 seconds), then sets up its coding agents again when `instructions` is given. A device whose core is too old to update itself (before 0.1.6) is reinstalled over the ssh host it was installed through, as with `POST /v0/fleet/install`.

## Fleet events and runners

The home core relays every device's events on its own `/v0/events`:

```json
{ "type": "deviceEvent", "device": "<id>", "event": { "type": "output", "id": "my-task", "data": "…" } }
{ "type": "deviceStatus", "device": "<id>", "online": false }
```

`event` is exactly what that device sends on its own stream (`sessions`, `sessionCreated`, `agentState`, …). A device sends the home only each session's first `output`, which tells it the shell is ready; to see a device's session, attach to it (`/v0/devices/{id}/sessions/{sid}/attach`). Without `?output=1`, even that first `output` is left out. Clients load the current state with `GET /v0/fleet` and `GET /v0/fleet/sessions`, then apply events. To type into a device's session over the same socket, add its id: `{ "type": "input", "device": "<id>", "id": "my-task", "data": "ls\n" }` (also for `resize`); the home core passes it on in order.

When a device is added, and whenever its events come back online, the home core turns on its own remote access and gives the device a home link (`PUT /v0/fleet/home { address, token, id, name, generation, clientToken? }` on the device): the home core's Tailscale address and a token that only opens the home core's MCP endpoints (`/mcp`, `/v0/mcp/call`). A core with a home link (a runner) forwards MCP tool calls there, so `tui-do-core mcp` works the same on every machine. A device refuses a link with an older `generation` than the one it has (`409`); a link without `clientToken` keeps the one the device has.

## The home role

One core is the home: it writes the workspace and holds the fleet (`fleet.json`), paired clients, task ↔ Claude session links and handoff records. The others are runners: they have a home link and a read-only copy of the workspace. The role can move to any fleet device.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/home` | | `{ self, id, name, address?, generation, clientToken? }`: where the home is (`self` on the home itself). `clientToken` is set on a Mac the home moved away from: a [paired-client](#paired-clients) token at the home, for the app on that Mac. |
| `POST` | `/v0/fleet/move` | `{ device }` | `{ home: { id, name, address }, generation }`, once the device is the home (on the home core) |

A move goes like this:

1. The device's copy of the workspace is brought up to date, while the workspace is still in use. A home whose iCloud folder hasn't downloaded every file refuses to move.
2. The home stops taking writes (`503`, MCP calls included), waits up to 30 seconds for writes under way to finish, and brings the copy up to date again, checking that nothing is left to send.
3. The device takes the fleet (minus itself, plus the old home), paired clients, session links and handoff records (`POST /v0/fleet/adopt`).
4. The device serves its copy read-write from then on, and links every device to itself as it reaches them. That includes devices that were offline during the move, once they're back.
5. The old home becomes a runner, with a read-only copy and a link to the new home. Its folder's contents are kept in `~/.tui-do/core/backups/` first (the newest two are kept). If the old home is a Mac, its link carries a client token for the app there. A Mac that never received it (the answer to the move got lost, say) gets a new one when the new home next links it.

`generation` goes up by one with each move. The projects' folders stay where they are: the first move away from a home makes that machine the code machine (`codeDevice`), and handoffs start from there and bring branches back there, wherever the home is. If the move fails before the device takes over, the old home takes writes again and stays the home. If it can't tell (the device stopped answering mid-move), it keeps refusing writes. A core that still holds a fleet gives the role away whenever a newer home links it, so the move finishes as soon as the new home reaches the old one. If the device never took over, restarting the old home's core ends the pause. Taking over twice from the same move is harmless. A device whose core is too old answers `404` to `adopt`; update it first.

Every core sends `{ "type": "homeChanged", "home": "<id>", "generation": 3 }` on its own `/v0/events` when it takes the home, gives it away, or is linked to another home.

### Finding the home

A client that only knew the old home's address, a phone say, asks any core it knows for `GET /v0/health` (no token needed) and connects to `home.address` (the one with the highest `generation`) with its client token. On the home itself, `home` has no `address`. The Mac app asks its own core for `GET /v0/home` and connects to the home with `clientToken` when the home is elsewhere.

### Workspace copies

The home keeps a copy of the workspace on every device: when a device comes online, and about 3 seconds after the workspace changes. Only files that differ (by size and modification time) are sent, and files gone from the home are deleted from the copy. Nothing is deleted while iCloud hasn't downloaded some of the home's files, or if the home has no tasks. The copy goes to `~/.tui-do/workspace`, or to a former home's own folder, which is marked as a copy when the home moves away from it. That way a Mac's iCloud folder stays current while the home is elsewhere, and stops being a copy when the Mac takes the home back. A device that serves a workspace folder of its own refuses copies (`409`), so joining a fleet never overwrites one. Dotfiles aren't copied. A core only takes copies from its own home at its current generation.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/replica` | | `{ files: { "<path>": [size, mtimeMs] }, complete }`: this core's copy (paths like `tasks/my-task.md`) |
| `POST` | `/v0/replica?home=&generation=` | a batch: a JSON line `{ files: [{ path, size, mtimeMs }], delete: [path] }`, then the files' bytes in that order (deletions are applied first) | `{ changed }`. `409` on the home, from a home that isn't this core's, or into a folder that isn't a copy. |

## Running a task on another machine

Starting a task on a fleet device takes the project's code along; completing the task brings the work back as a branch. Only git projects can move. The code comes from the project's machine (its `machine`, else `codeDevice`); when that's not the home core, the home core asks it for the snapshot and has it land the returned branch. Or it comes from the project's `remote`: when the project has no folder, when its machine doesn't answer or has left the fleet, or with `fromRemote`.

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/projects/{slug}/git` | | `{ isRepo, uncommitted, remote, fromRemote? }`: whether the project folder is a git repo, how many files have uncommitted changes, and its `origin` (which the project takes as its `remote` if it has none). When the project has no folder or its machine doesn't answer, it's what the project knows, with `fromRemote: true`: other machines would fetch the remote. |
| `POST` | `/v0/tasks/{slug}/handoff` | `{ device, includeUncommitted?, fromRemote? }` | `{ device, path, branch }`: the task's working folder on that device (the home core's own id works too). On the project's machine itself that's the project's folder, with an empty `branch`. Otherwise the project's machine snapshots the project's repo (unpushed commits always; uncommitted and untracked changes only with `includeUncommitted`; the checkout, index and branch are left alone), sends only the commits the device lacks as a `git bundle`, and the device checks it out in `~/.tui-do/work/<project>/<task>` on branch `tui-do/<task id>`, with uncommitted work still uncommitted. If the task already has a folder there, it's kept. |

Completing the task (in the app, through the API or from an MCP tool) makes the device commit what's left and send the branch back; the project's machine fetches it into the project as `tui-do/<task id>` (your checkout is never touched). Uncommitted changes that came along and weren't touched there are left out, since they're still in your checkout. The device's folder, branch and the task's refs are removed; its cache of the project keeps only the committed history (`refs/tui-do/known`), so the next handoff sends just what's new. Progress goes out on `/v0/events` as `{ "type": "handoff", "task", "status": "starting" | "started" | "returned" | "failed", "branch", "message" }`.

### From the remote

The device fetches the remote's default branch into its cache and checks it out on `tui-do/<task id>`, as above. Unpushed commits and uncommitted changes on the project's machine aren't included. The device needs access to the remote: for GitHub, `gh auth login` (with `gh auth setup-git`) or an ssh key; an ssh URL that fails is tried again over https. Completing the task commits what's left and pushes the branch to the remote; for GitHub, the home core then opens a pull request into the branch it started from, with the task's title and its completion summary, and keeps its URL as the task's `pr`. The handoff event's `message` says where the work went.

### Pull requests

Through `gh` on the home core, which needs to be logged in (`gh auth login`).

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `GET` | `/v0/tasks/{slug}/pr` | | `{ url, number, title, state, draft, mergeable, checks }`: `state` is `OPEN`, `MERGED` or `CLOSED`; `mergeable` is `MERGEABLE`, `CONFLICTING` or `UNKNOWN`; `checks` is `passing`, `failing`, `pending` or `none` |
| `POST` | `/v0/tasks/{slug}/pr/merge` | | The pull request, after a squash merge that deletes its branch |

Device-side routes used by the home core: `GET /v0/handoff/{project}/commits`, `POST /v0/handoff/{project}/{task}` (bundle body), `POST /v0/handoff/{project}/{task}/collect`, `POST /v0/handoff/{project}/{task}/fetch` (`{ remote, branch }`; answers `{ path, commit, baseBranch }`), `POST /v0/handoff/{project}/{task}/publish?…` (`{ remote }`; answers `{ pushed }`); on the project's machine, `POST /v0/handoff/{project}/{task}/snapshot` (`{ directory, known, includeUncommitted }`; the bundle as the body, the snapshot in the `x-tui-do-snapshot` header), `POST /v0/handoff/{project}/{task}/land?repo=&branch=` (bundle body) and `GET /v0/git/status?dir=`.

## Coding agents on a machine

| Method | Path | Body | Response |
| --- | --- | --- | --- |
| `PUT` | `/v0/agents/setup` | `{ instructions }` | `{ claude, codex, gemini, codexHookToReview }`: which agents were set up, and whether Codex's hook was added or changed |

Registers `tui-do-core mcp` with the coding agents installed on that machine (`claude mcp add --scope user`, `codex mcp add`, `agy mcp add`), writes `instructions` (a markdown section starting with `## TUI-DO Task Workflow (MCP Server)`) into `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, and `~/.gemini/GEMINI.md` (replacing an earlier version), and allows the TUI-DO tools in Claude Code (`mcp__tui-do__*`) and Antigravity (`mcp(tui-do/*)`). For Codex and Antigravity it also puts the hooks their sessions report their [status](#status) with into `~/.codex/hooks.json` (`$CODEX_HOME` if set) and `~/.gemini/config/hooks.json`, next to whatever hooks are there. Codex only runs a hook its user has reviewed: when `codexHookToReview` is true, run `/hooks` in Codex on that machine once and trust it. An installed core also keeps those hooks pointing at itself when it starts. `POST /v0/fleet/install` does this on the new machine when its body includes `instructions`.
