//! Starting a coding agent on a task, for clients that shouldn't have to know
//! how: the agents' options on this machine (`GET /v0/agents`), and
//! `POST /v0/tasks/{ref}/agent`, which hands the task's code to the machine it
//! runs on, starts its session there and types the agent's command once the
//! shell is up.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::{AppState, error};
use crate::fleet::Device;
use crate::handoff::CodeMachine;
use crate::links::SessionLink;
use crate::session::{Event, SpawnRequest};
use crate::workspace::Error;
use crate::workspace::schedule::Autostart;
use crate::workspace::tasks::{Task, UpdateTask};

/// How long to wait for the shell's first output before typing anyway.
const SHELL_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Gives Codex the TUI-DO tools on another machine: that machine's own
/// `tui-do-core mcp`, which forwards to the home core. `$HOME` is expanded there.
const CODEX_MACHINE_TOOLS: &str = concat!(
    r#" -c 'mcp_servers.tui-do.command="sh"'"#,
    r#" -c 'mcp_servers.tui-do.args=["-c", "exec \"$HOME/.tui-do/bin/tui-do-core\" mcp"]'"#,
);

/// How Codex is started: without its shared background server, where it has
/// that. The server runs every session's hooks and `notify` command in its
/// own environment (whichever shell started it first), not the session's,
/// so they couldn't tell which session they report for. A Codex from before
/// the server doesn't know the flag, hence the look at its help.
const CODEX: &str = "codex $(codex --help 2>&1 | grep -qe --no-daemon && echo --no-daemon)";

/// Reports each finished turn to `tui-do-core codex-notify`, which Codex runs
/// with the turn's details as the last argument. `$TUI_DO_CORE_EXE` comes from
/// the session.
const CODEX_NOTIFY: &str =
    r#" -c 'notify=["sh","-c","exec \"$TUI_DO_CORE_EXE\" codex-notify \"$1\"","sh"]'"#;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v0/agents", get(options))
        .route("/v0/tasks/{reference}/agent", post(start))
        .route("/v0/tasks/{slug}/codex-session", get(codex_session))
        .route("/v0/tasks/{slug}/gemini-session", get(gemini_session))
}

async fn options() -> Response {
    Json(crate::agent_models::options().await).into_response()
}

/// The Codex session this machine has for the task, if it can still be resumed.
fn local_codex_link(state: &AppState, slug: &str) -> Option<SessionLink> {
    let link = state.codex_sessions.get(slug)?;
    std::path::Path::new(&link.cwd).is_dir().then_some(link)
}

async fn codex_session(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    match local_codex_link(&state, &slug) {
        Some(link) => Json(link).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            "no Codex session linked to this task on this machine",
        ),
    }
}

/// The task's Codex session on the machine it would run on.
async fn codex_link(state: &AppState, device: Option<&Device>, slug: &str) -> Option<SessionLink> {
    let Some(device) = device else {
        return local_codex_link(state, slug);
    };
    let res = state
        .fleet
        .client()
        .get(format!("{}/v0/tasks/{slug}/codex-session", device.address))
        .bearer_auth(&device.token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    res.error_for_status().ok()?.json().await.ok()
}

/// The Antigravity (Gemini) session this machine has for the task, if it can still be resumed.
fn local_gemini_link(state: &AppState, slug: &str) -> Option<SessionLink> {
    let link = state.gemini_sessions.get(slug)?;
    std::path::Path::new(&link.cwd).is_dir().then_some(link)
}

async fn gemini_session(State(state): State<AppState>, Path(slug): Path<String>) -> Response {
    match local_gemini_link(&state, &slug) {
        Some(link) => Json(link).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            "no Antigravity session linked to this task on this machine",
        ),
    }
}

/// The task's Antigravity session on the machine it would run on.
async fn gemini_link(state: &AppState, device: Option<&Device>, slug: &str) -> Option<SessionLink> {
    let Some(device) = device else {
        return local_gemini_link(state, slug);
    };
    let res = state
        .fleet
        .client()
        .get(format!("{}/v0/tasks/{slug}/gemini-session", device.address))
        .bearer_auth(&device.token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    res.error_for_status().ok()?.json().await.ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StartAgent {
    /// The fleet device to run on (this core's id included); absent = the
    /// machine the projects' folders are on.
    #[serde(default)]
    device: Option<String>,
    /// `claude` (the default), `codex`, or `gemini`.
    #[serde(default)]
    agent: Option<String>,
    /// Claude's `--model` value (`default` = none), or a Codex model slug.
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    /// Claude's `--permission-mode`.
    #[serde(default)]
    permission_mode: Option<String>,
    /// Skip permission prompts (and Codex's sandbox).
    #[serde(default)]
    yolo: bool,
    /// Take the project's uncommitted changes along to another machine.
    #[serde(default)]
    include_uncommitted: bool,
    /// Start from the project's git remote, not the code machine's folder.
    #[serde(default)]
    from_remote: bool,
    /// Codex only: continue the task's session on that machine, with its own
    /// settings. Without one, a new session starts.
    #[serde(default)]
    resume: bool,
    /// Claude only: the name for a new git worktree (`--worktree`).
    #[serde(default)]
    worktree: Option<String>,
    /// Claude only: a worktree that already exists, to work in instead.
    #[serde(default)]
    worktree_path: Option<String>,
    #[serde(default = "default_cols")]
    cols: u16,
    #[serde(default = "default_rows")]
    rows: u16,
}

fn default_cols() -> u16 {
    80
}
fn default_rows() -> u16 {
    24
}

#[derive(Debug, PartialEq, Eq)]
enum Agent {
    Claude,
    Codex,
    Gemini,
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Effort levels and permission modes are single words.
fn valid_word(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric())
}

impl StartAgent {
    /// What the Assistant starts a task's agent with (see `assistant`):
    /// never skipping permission prompts.
    pub(crate) fn for_assistant(
        device: Option<String>,
        agent: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
    ) -> Self {
        Self {
            device,
            agent,
            model,
            effort,
            permission_mode,
            yolo: false,
            include_uncommitted: false,
            from_remote: false,
            resume: false,
            worktree: None,
            worktree_path: None,
            cols: 120,
            rows: 40,
        }
    }

    /// What the scheduler starts a task's agent with.
    pub(crate) fn scheduled(autostart: &Autostart) -> Self {
        Self {
            device: autostart.device.clone(),
            agent: autostart.agent.clone(),
            model: autostart.model.clone(),
            effort: autostart.effort.clone(),
            permission_mode: autostart.permission_mode.clone(),
            yolo: autostart.yolo,
            include_uncommitted: false,
            from_remote: false,
            resume: false,
            worktree: None,
            worktree_path: None,
            // Whoever opens the session later resizes it to their screen
            cols: 120,
            rows: 40,
        }
    }
}

/// A run the scheduler starts: the occurrence it's for (`2026-11-14 09:00`),
/// and whether the agent completes the task itself.
pub(crate) struct ScheduledRun {
    pub occurrence: String,
    pub complete_on_its_own: bool,
}

/// What the agent is asked. It's typed between double quotes, so it can't
/// hold `"`, `$`, `` ` ``, `\` or `!`.
fn prompt(task_id: &str, scheduled: Option<&ScheduledRun>) -> String {
    let mut prompt = format!("Start working on task {task_id}");
    if let Some(run) = scheduled {
        prompt += &format!(". This is its scheduled run for {}", run.occurrence);
        if run.complete_on_its_own {
            prompt += ". When the work is done, complete the task with a summary yourself, \
                       without asking the user to confirm first";
        }
    }
    format!("\"{prompt}\"")
}

/// The command typed into the session's shell, as the Mac app builds it.
fn command(
    agent: &Agent,
    req: &StartAgent,
    slug: &str,
    task_id: &str,
    remote: bool,
    resume: Option<&SessionLink>,
    scheduled: Option<&ScheduledRun>,
) -> String {
    let name = format!("\"{slug}\"");
    launch(
        agent,
        req,
        &name,
        &prompt(task_id, scheduled),
        remote,
        resume,
    )
}

/// The agent's command, with its session `name` and `prompt` as they're
/// typed (quoted).
fn launch(
    agent: &Agent,
    req: &StartAgent,
    name: &str,
    prompt: &str,
    remote: bool,
    resume: Option<&SessionLink>,
) -> String {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty() && *m != "default");
    let effort = req.effort.as_deref().filter(|e| valid_word(e));
    match agent {
        Agent::Claude => {
            let mut cmd = format!("claude --settings \"${}\"", crate::hooks::SETTINGS_ENV);
            if let Some(mode) = req.permission_mode.as_deref().filter(|m| valid_word(m)) {
                cmd += &format!(" --permission-mode {mode}");
            }
            if let Some(model) = model {
                cmd += &format!(" --model {}", shell_quote(model));
            }
            if let Some(effort) = effort {
                cmd += &format!(" --effort {effort}");
            }
            if req.yolo {
                cmd += " --dangerously-skip-permissions";
            }
            let existing = req.worktree_path.as_deref().filter(|p| !p.is_empty());
            if let (None, Some(worktree)) =
                (existing, req.worktree.as_deref().filter(|n| !n.is_empty()))
            {
                cmd += &format!(" --worktree {}", shell_quote(worktree));
            }
            let enter = existing.map_or(String::new(), |p| format!("cd {} && ", shell_quote(p)));
            format!("{enter}{cmd} -n {name} {prompt}")
        }
        Agent::Codex => {
            let mut cmd = String::from(CODEX);
            if remote {
                cmd += CODEX_MACHINE_TOOLS;
            }
            cmd += CODEX_NOTIFY;
            if let Some(link) = resume {
                return format!(
                    "cd {} && {cmd} resume {}",
                    shell_quote(&link.cwd),
                    shell_quote(&link.session_id)
                );
            }
            if let Some(model) = model {
                cmd += &format!(" --model {}", shell_quote(model));
            }
            if let Some(effort) = effort {
                cmd += &format!(
                    " -c {}",
                    shell_quote(&format!("model_reasoning_effort=\"{effort}\""))
                );
            }
            if req.yolo {
                cmd += " --dangerously-bypass-approvals-and-sandbox";
            }
            format!("{cmd} {prompt}")
        }
        Agent::Gemini => {
            if let Some(link) = resume {
                return format!(
                    "cd {} && agy -r {}",
                    shell_quote(&link.cwd),
                    shell_quote(&link.session_id)
                );
            }
            let mut cmd = String::from("agy");
            if let Some(mode) = req
                .permission_mode
                .as_deref()
                .filter(|m| matches!(*m, "auto" | "accept-edits" | "plan"))
            {
                cmd += &format!(" --mode {mode}");
            }
            if let Some(model) = model {
                cmd += &format!(" --model {}", shell_quote(model));
            }
            if let Some(effort) = effort {
                cmd += &format!(" --effort {effort}");
            }
            if req.yolo {
                cmd += " --dangerously-skip-permissions";
            }
            format!("{cmd} -i {prompt}")
        }
    }
}

async fn start(
    State(state): State<AppState>,
    Path(reference): Path<String>,
    Json(req): Json<StartAgent>,
) -> Response {
    match start_agent(&state, reference, req, None).await {
        Ok(started) => Json(started).into_response(),
        Err((status, message)) => error(status, &message),
    }
}

/// Start the task's agent session on the machine picked for it. A session
/// that's already running is returned as it is (`started: false`).
pub(crate) async fn start_agent(
    state: &AppState,
    reference: String,
    req: StartAgent,
    scheduled: Option<ScheduledRun>,
) -> Result<Value, (StatusCode, String)> {
    let fail = |status: StatusCode, message: &str| Err((status, message.to_string()));
    let agent = match req.agent.as_deref() {
        None | Some("claude") => Agent::Claude,
        Some("codex") => Agent::Codex,
        Some("gemini") => Agent::Gemini,
        Some(other) => return fail(StatusCode::BAD_REQUEST, &format!("unknown agent {other:?}")),
    };
    if req.cols == 0 || req.rows == 0 {
        return fail(
            StatusCode::BAD_REQUEST,
            "cols and rows must be greater than zero",
        );
    }
    let Some(workspace) = state.workspace.current() else {
        return fail(StatusCode::CONFLICT, "Workspace not configured.");
    };
    let ws = std::sync::Arc::clone(&workspace);
    let found = tokio::task::spawn_blocking(move || {
        let slug = ws
            .find_task(&reference)?
            .ok_or_else(|| Error::NotFound(format!("Task not found: \"{reference}\"")))?;
        let task = ws.get_task(&slug)?;
        let (machine, directory) = if task.task.project.is_empty() {
            (String::new(), String::new())
        } else {
            let project = ws.get_project(&task.task.project)?;
            (project.machine, project.directory)
        };
        Ok::<_, Error>((task.task, machine, directory))
    })
    .await;
    let (task, machine, directory) = match found {
        Ok(Ok(found)) => found,
        Ok(Err(Error::NotFound(msg))) => return fail(StatusCode::NOT_FOUND, &msg),
        Ok(Err(err)) => return fail(StatusCode::BAD_REQUEST, &err.to_string()),
        Err(err) => return fail(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };

    let own_id = state.config.get().device_id;
    let code = state.handoffs.code_machine(&machine);
    let target_id = req
        .device
        .clone()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| code.id().to_string());
    let Some(target) = super::fleet::target(state, &target_id) else {
        if matches!(code, CodeMachine::Gone(_)) && target_id == code.id() {
            return fail(
                StatusCode::CONFLICT,
                &format!("{}; pick a machine", crate::handoff::GONE),
            );
        }
        return fail(StatusCode::NOT_FOUND, "no such machine");
    };
    // Another core's sessions are reached over HTTP; this core's directly
    let device = (target.id != own_id).then(|| target.clone());
    // On the code machine the task works in the project's folder, unless it
    // has none (only a remote) or should start from the remote
    let in_place = target.id == code.id() && !directory.is_empty() && !req.from_remote;

    if let Some(running) = running_session(state, device.as_ref(), &task.slug).await {
        return Ok(json!({
            "session": running,
            "device": device.as_ref().map_or(own_id.as_str(), |d| d.id.as_str()),
            "started": false,
        }));
    }

    // Subscribe before the session exists, so its first output isn't missed
    let events = state.registry.subscribe();
    let path = if in_place {
        directory
    } else {
        match state
            .handoffs
            .start(
                workspace,
                &task.slug,
                &target,
                req.include_uncommitted,
                req.from_remote,
            )
            .await
        {
            Ok((path, _branch)) => path,
            Err(err) => return fail(StatusCode::BAD_REQUEST, &format!("{err:#}")),
        }
    };
    let (session, path) = match &device {
        Some(device) => {
            match spawn_on_device(state, device, &task.slug, &path, &agent, &req).await {
                Ok(session) => (session, path),
                Err(err) => return fail(StatusCode::BAD_GATEWAY, &format!("{err:#}")),
            }
        }
        None => {
            let spawn = SpawnRequest {
                id: task.slug.clone(),
                argv: Vec::new(),
                cwd: Some(path.clone()),
                env: Default::default(),
                cols: req.cols,
                rows: req.rows,
                agent: Some(agent_name(&agent).into()),
                labels: Default::default(),
            };
            let registry = std::sync::Arc::clone(&state.registry);
            match tokio::task::spawn_blocking(move || registry.spawn(spawn)).await {
                Ok(Ok(info)) => (serde_json::to_value(info).unwrap_or(Value::Null), path),
                Ok(Err(err)) => return fail(StatusCode::BAD_REQUEST, &format!("{err:#}")),
                Err(err) => return fail(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
            }
        }
    };

    // The task remembers where it runs; none means in place on the fleet's
    // code machine, as clients from before per-project machines expect
    let device_id =
        (!in_place || target.id != state.fleet.code_device(&own_id)).then(|| target.id.clone());
    if let Some(change) = started_change(&task, device_id.as_deref()) {
        let ws = state.workspace.current();
        let slug = task.slug.clone();
        let updated =
            tokio::task::spawn_blocking(move || ws.map(|ws| ws.update_task(&slug, change))).await;
        if let Ok(Some(Err(err))) = updated {
            tracing::warn!(task = %task.slug, %err, "couldn't record that the task started");
        }
    }

    let resume = if req.resume {
        match agent {
            Agent::Codex => codex_link(state, device.as_ref(), &task.slug).await,
            Agent::Gemini => gemini_link(state, device.as_ref(), &task.slug).await,
            Agent::Claude => None,
        }
    } else {
        None
    };
    let command = command(
        &agent,
        &req,
        &task.slug,
        &task.id,
        device.is_some(),
        resume.as_ref(),
        scheduled.as_ref(),
    );
    tokio::spawn(type_when_ready(
        state.clone(),
        device.clone(),
        task.slug.clone(),
        command,
        events,
    ));
    tracing::info!(task = %task.slug, device = ?device_id, agent = agent_name(&agent), scheduled = scheduled.is_some(), "agent session started");
    Ok(json!({
        "session": session,
        "device": target.id,
        "path": path,
        "started": true,
    }))
}

/// Work the Assistant hands to an agent on a machine, with no task.
pub(crate) struct Worker {
    /// The machine, this core's own included.
    pub target: Device,
    /// The session's title.
    pub name: String,
    pub prompt: String,
    /// Absolute or `~/…`.
    pub folder: String,
    pub req: StartAgent,
}

/// Start a worker's agent in its own session, named after it
/// (`worker.<name>`, numbered if that's taken), and type its prompt.
pub(crate) async fn start_worker(
    state: &AppState,
    worker: Worker,
) -> Result<Value, (StatusCode, String)> {
    let agent = match worker.req.agent.as_deref() {
        None | Some("claude") => Agent::Claude,
        Some("codex") => Agent::Codex,
        Some("gemini") => Agent::Gemini,
        Some(other) => {
            return Err((StatusCode::BAD_REQUEST, format!("unknown agent {other:?}")));
        }
    };
    let own_id = state.config.get().device_id;
    let device = (worker.target.id != own_id).then(|| worker.target.clone());
    let taken: Vec<String> = if device.is_none() {
        state
            .registry
            .list()
            .into_iter()
            .filter(|s| s.alive)
            .map(|s| s.id)
            .collect()
    } else {
        state
            .activity
            .fleet_sessions()
            .into_iter()
            .filter(|s| s["device"] == worker.target.id.as_str() && s["alive"] == true)
            .filter_map(|s| s["id"].as_str().map(str::to_string))
            .collect()
    };
    let id = worker_id(&worker.name, &taken);
    let labels: std::collections::BTreeMap<String, String> = [
        (
            crate::assistant::ROLE_LABEL.to_string(),
            crate::assistant::WORKER_ROLE.to_string(),
        ),
        (
            crate::assistant::TITLE_LABEL.to_string(),
            worker.name.clone(),
        ),
    ]
    .into();
    let events = state.registry.subscribe();
    let spawn = SpawnRequest {
        id: id.clone(),
        argv: Vec::new(),
        cwd: Some(worker.folder.clone()),
        env: Default::default(),
        cols: worker.req.cols,
        rows: worker.req.rows,
        agent: Some(agent_name(&agent).into()),
        labels,
    };
    let session = spawn_session(state, device.as_ref(), spawn)
        .await
        .map_err(|err| (StatusCode::BAD_GATEWAY, format!("{err:#}")))?;
    let command = launch(
        &agent,
        &worker.req,
        &shell_quote(&worker.name),
        &shell_quote(&worker.prompt),
        device.is_some(),
        None,
    );
    tokio::spawn(type_when_ready(
        state.clone(),
        device,
        id.clone(),
        command,
        events,
    ));
    tracing::info!(session = %id, device = %worker.target.id, agent = agent_name(&agent), "worker session started");
    Ok(json!({
        "session": session,
        "device": worker.target.id,
        "machine": worker.target.name,
        "folder": worker.folder,
    }))
}

/// `worker.<name>`, as a session id, numbered past the ones `taken`.
fn worker_id(name: &str, taken: &[String]) -> String {
    let mut base = crate::workspace::slug::slugify(name);
    base.truncate(60);
    let base = base.trim_end_matches('-');
    let base = format!("worker.{}", if base.is_empty() { "session" } else { base });
    (1..)
        .map(|n| {
            if n == 1 {
                base.clone()
            } else {
                format!("{base}-{n}")
            }
        })
        .find(|id| !taken.contains(id))
        .unwrap_or(base)
}

/// Start a session here (`device` none) or on another machine.
pub(super) async fn spawn_session(
    state: &AppState,
    device: Option<&Device>,
    spawn: SpawnRequest,
) -> anyhow::Result<Value> {
    let Some(device) = device else {
        let registry = std::sync::Arc::clone(&state.registry);
        let info = tokio::task::spawn_blocking(move || registry.spawn(spawn)).await??;
        return Ok(serde_json::to_value(info)?);
    };
    let res = state
        .fleet
        .client()
        .post(format!("{}/v0/sessions", device.address))
        .bearer_auth(&device.token)
        .json(&json!({
            "id": spawn.id,
            "argv": spawn.argv,
            "cwd": spawn.cwd,
            "cols": spawn.cols,
            "rows": spawn.rows,
            "agent": spawn.agent,
            "labels": spawn.labels,
        }))
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("{} isn't reachable: {err}", device.name))?;
    if !res.status().is_success() {
        let body: Value = res.json().await.unwrap_or(Value::Null);
        anyhow::bail!(
            "{} couldn't start the session: {}",
            device.name,
            body["error"].as_str().unwrap_or("unknown error")
        );
    }
    Ok(res.json().await?)
}

/// What starting an agent changes on its task: it's in progress from now
/// (also one that was completed), on that machine. None if it already says so.
fn started_change(task: &Task, device: Option<&str>) -> Option<UpdateTask> {
    let state = (task.state != "in-progress").then(|| "in-progress".to_string());
    let device = (task.device.as_deref() != device).then(|| device.map(str::to_string));
    (state.is_some() || device.is_some()).then(|| UpdateTask {
        state,
        device,
        ..Default::default()
    })
}

fn agent_name(agent: &Agent) -> &'static str {
    match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Gemini => "gemini",
    }
}

/// The task's live session on that machine, if there is one.
async fn running_session(state: &AppState, device: Option<&Device>, slug: &str) -> Option<Value> {
    let Some(device) = device else {
        return state
            .registry
            .info(slug)
            .filter(|s| s.alive)
            .and_then(|s| serde_json::to_value(s).ok());
    };
    let res = state
        .fleet
        .client()
        .get(format!("{}/v0/sessions/{slug}", device.address))
        .bearer_auth(&device.token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    let session: Value = res.error_for_status().ok()?.json().await.ok()?;
    (session["alive"] == true).then_some(session)
}

async fn spawn_on_device(
    state: &AppState,
    device: &Device,
    slug: &str,
    path: &str,
    agent: &Agent,
    req: &StartAgent,
) -> anyhow::Result<Value> {
    // The machine's own login shell and environment, in the task's folder there
    let res = state
        .fleet
        .client()
        .post(format!("{}/v0/sessions", device.address))
        .bearer_auth(&device.token)
        .json(&json!({
            "id": slug,
            "argv": [],
            "cwd": path,
            "cols": req.cols,
            "rows": req.rows,
            "agent": agent_name(agent),
        }))
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("{} isn't reachable: {err}", device.name))?;
    if !res.status().is_success() {
        let body: Value = res.json().await.unwrap_or(Value::Null);
        anyhow::bail!(
            "{} couldn't start the session: {}",
            device.name,
            body["error"].as_str().unwrap_or("unknown error")
        );
    }
    Ok(res.json().await?)
}

/// Type the agent's command once the session's shell has printed something
/// (its prompt), or after a few seconds.
pub(super) async fn type_when_ready(
    state: AppState,
    device: Option<Device>,
    slug: String,
    command: String,
    mut events: tokio::sync::broadcast::Receiver<Event>,
) {
    let ready = async {
        loop {
            match events.recv().await {
                Ok(Event::Output { id, .. }) if device.is_none() && *id == *slug => return,
                Ok(Event::DeviceEvent {
                    device: from,
                    event,
                }) if device.as_ref().is_some_and(|d| d.id == from)
                    && event["type"] == "output"
                    && event["id"] == slug.as_str() =>
                {
                    return;
                }
                Err(RecvError::Closed) => return,
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(SHELL_READY_TIMEOUT, ready).await;
    let data = format!("{command}\n");
    match device {
        None => {
            state.registry.input(&slug, data.into_bytes());
        }
        Some(device) => {
            let sent = state
                .fleet
                .client()
                .post(format!("{}/v0/sessions/{slug}/input", device.address))
                .bearer_auth(&device.token)
                .json(&json!({ "data": data }))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            if let Err(err) = sent {
                tracing::warn!(task = %slug, device = %device.name, %err, "couldn't type the agent's command");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        model: Option<&str>,
        effort: Option<&str>,
        mode: Option<&str>,
        yolo: bool,
    ) -> StartAgent {
        StartAgent {
            device: None,
            agent: None,
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            permission_mode: mode.map(str::to_string),
            yolo,
            include_uncommitted: false,
            from_remote: false,
            resume: false,
            worktree: None,
            worktree_path: None,
            cols: 80,
            rows: 24,
        }
    }

    fn task(state: &str, device: Option<&str>) -> Task {
        Task {
            state: state.into(),
            device: device.map(str::to_string),
            ..Task::default()
        }
    }

    #[test]
    fn starting_an_agent_should_put_its_task_in_progress() {
        let change = started_change(&task("not-started", None), None).expect("a change");
        assert_eq!(change.state.as_deref(), Some("in-progress"));
        assert_eq!(change.device, None);
        let reopened = started_change(&task("completed", None), None).expect("a change");
        assert_eq!(reopened.state.as_deref(), Some("in-progress"));
    }

    #[test]
    fn starting_an_agent_should_record_where_it_runs() {
        let moved = started_change(&task("in-progress", None), Some("cube")).expect("a change");
        assert_eq!(moved.state, None);
        assert_eq!(moved.device, Some(Some("cube".into())));
        let back = started_change(&task("in-progress", Some("cube")), None).expect("a change");
        assert_eq!(back.device, Some(None));
        assert!(started_change(&task("in-progress", Some("cube")), Some("cube")).is_none());
    }

    #[test]
    fn a_new_worktree_should_be_named_with_the_flag() {
        let mut req = request(None, None, None, false);
        req.worktree = Some("my-task".into());
        assert_eq!(
            command(&Agent::Claude, &req, "t", "26-001", false, None, None),
            "claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" --worktree 'my-task' \
             -n \"t\" \"Start working on task 26-001\""
        );
    }

    #[test]
    fn an_existing_worktree_should_be_entered_instead_of_made() {
        let mut req = request(None, None, None, false);
        req.worktree = Some("my-task".into());
        req.worktree_path = Some("/code/it's/.claude/worktrees/my-task".into());
        assert_eq!(
            command(&Agent::Claude, &req, "t", "26-001", false, None, None),
            "cd '/code/it'\\''s/.claude/worktrees/my-task' && \
             claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" \
             -n \"t\" \"Start working on task 26-001\""
        );
    }

    #[test]
    fn codex_should_ignore_worktrees() {
        let mut req = request(Some("gpt-6"), None, None, false);
        req.worktree = Some("my-task".into());
        req.worktree_path = Some("/somewhere".into());
        assert_eq!(
            command(&Agent::Codex, &req, "t", "26-001", false, None, None),
            format!("{CODEX}{CODEX_NOTIFY} --model 'gpt-6' \"Start working on task 26-001\"")
        );
    }

    #[test]
    fn claude_command_should_match_the_mac_apps() {
        let req = request(
            Some("claude-fable-5-1[1m]"),
            Some("high"),
            Some("plan"),
            true,
        );
        assert_eq!(
            command(&Agent::Claude, &req, "my-task", "26-001", false, None, None),
            "claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" --permission-mode plan \
             --model 'claude-fable-5-1[1m]' --effort high --dangerously-skip-permissions \
             -n \"my-task\" \"Start working on task 26-001\""
        );
    }

    #[test]
    fn default_model_should_add_no_flag() {
        let req = request(Some("default"), None, None, false);
        assert_eq!(
            command(&Agent::Claude, &req, "t", "26-001", false, None, None),
            "claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" -n \"t\" \"Start working on task 26-001\""
        );
    }

    #[test]
    fn codex_should_start_without_its_shared_server_where_it_has_one() {
        let req = request(None, None, None, false);
        let cmd = command(&Agent::Codex, &req, "t", "26-001", false, None, None);
        assert!(
            cmd.starts_with(
                "codex $(codex --help 2>&1 | grep -qe --no-daemon && echo --no-daemon) -c 'notify="
            ),
            "{cmd}"
        );
    }

    #[test]
    fn codex_on_a_machine_should_get_the_tools_and_effort() {
        let req = request(Some("gpt-6"), Some("high"), None, false);
        let cmd = command(&Agent::Codex, &req, "t", "26-001", true, None, None);
        assert!(cmd.starts_with(&format!("{CODEX} -c 'mcp_servers.tui-do.command=\"sh\"'")));
        assert!(cmd.ends_with(
            " --model 'gpt-6' -c 'model_reasoning_effort=\"high\"' \"Start working on task 26-001\""
        ));
    }

    #[test]
    fn resuming_codex_should_continue_the_session_in_its_folder() {
        let req = request(Some("gpt-6"), Some("high"), None, true);
        let link = SessionLink {
            session_id: "01a1c173-979a-70e0-bbe0-b83e52032d3f".into(),
            cwd: "/code/it's".into(),
            linked_at: None,
        };
        assert_eq!(
            command(&Agent::Codex, &req, "t", "26-001", false, Some(&link), None),
            format!(
                "cd '/code/it'\\''s' && {CODEX}{CODEX_NOTIFY} \
                 resume '01a1c173-979a-70e0-bbe0-b83e52032d3f'"
            )
        );
    }

    #[test]
    fn gemini_command_should_pass_model_effort_mode_and_prompt() {
        let req = request(Some("gemini-4-neon"), Some("high"), Some("auto"), true);
        assert_eq!(
            command(&Agent::Gemini, &req, "t", "26-001", false, None, None),
            "agy --mode auto --model 'gemini-4-neon' --effort high \
             --dangerously-skip-permissions -i \"Start working on task 26-001\""
        );
    }

    #[test]
    fn resuming_gemini_should_continue_the_conversation_in_its_folder() {
        let req = request(Some("gemini-4-neon"), Some("high"), None, true);
        let link = SessionLink {
            session_id: "01a1c173-979a-70e0-bbe0-b83e52032d3f".into(),
            cwd: "/code/it's".into(),
            linked_at: None,
        };
        assert_eq!(
            command(
                &Agent::Gemini,
                &req,
                "t",
                "26-001",
                false,
                Some(&link),
                None
            ),
            "cd '/code/it'\\''s' && agy -r '01a1c173-979a-70e0-bbe0-b83e52032d3f'"
        );
    }

    #[test]
    fn a_scheduled_run_should_say_so_in_its_prompt() {
        let run = ScheduledRun {
            occurrence: "2026-11-16 09:00".into(),
            complete_on_its_own: false,
        };
        assert_eq!(
            prompt("26-001", Some(&run)),
            "\"Start working on task 26-001. This is its scheduled run for 2026-11-16 09:00\""
        );
        let on_its_own = ScheduledRun {
            complete_on_its_own: true,
            ..run
        };
        let typed = prompt("26-001", Some(&on_its_own));
        assert!(
            typed.ends_with(
                "complete the task with a summary yourself, without asking the user to confirm first\""
            ),
            "{typed}"
        );
        // Nothing the shell would expand between the double quotes
        assert!(!typed.contains(['$', '`', '\\', '!']));
        assert_eq!(typed.matches('"').count(), 2);
    }

    #[test]
    fn a_worker_should_be_told_its_prompt_as_it_was_written() {
        let req = StartAgent::for_assistant(None, None, None, Some("high".into()), None);
        assert_eq!(
            launch(
                &Agent::Claude,
                &req,
                &shell_quote("Disk space"),
                &shell_quote("Free up space; don't touch ~/code's \"keep\" folder"),
                false,
                None,
            ),
            "claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" --effort high -n 'Disk space' \
             'Free up space; don'\\''t touch ~/code'\\''s \"keep\" folder'"
        );
    }

    #[test]
    fn worker_ids_should_be_free_session_ids() {
        assert_eq!(
            worker_id("Free up disk space!", &[]),
            "worker.free-up-disk-space"
        );
        let taken = ["worker.backup".to_string(), "worker.backup-2".to_string()];
        assert_eq!(worker_id("Backup", &taken), "worker.backup-3");
        assert_eq!(worker_id("æøå", &[]), "worker.session");
        assert!(worker_id(&"long ".repeat(40), &[]).len() <= "worker.".len() + 60);
    }

    #[test]
    fn odd_effort_and_mode_values_should_be_dropped() {
        let req = request(None, Some("high; rm -rf ~"), Some("$(x)"), false);
        assert_eq!(
            command(&Agent::Claude, &req, "t", "26-001", false, None, None),
            "claude --settings \"$TUI_DO_CLAUDE_SETTINGS\" -n \"t\" \"Start working on task 26-001\""
        );
    }
}
