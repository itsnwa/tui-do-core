//! The `tui-do` CLI: a thin, fast command-line client for humans and coding
//! agents.
//!
//! Invoked via the `tui-do` symlink (`argv[0]` basename `"tui-do"`) or
//! `tui-do-core cli <command>`. Every command talks to the local `tui-do-core`
//! daemon (`POST /v0/mcp/call`), which handles runner→home forwarding over
//! Tailscale, attachment path localization, artifact uploads, and handoffs.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rmcp::model::JsonObject;
use serde_json::{Value as Json, json};

use crate::links::SessionLink;
use crate::mcp::{CallOutcome, ForwardedCall, forward_call};

/// Symlink `~/.tui-do/bin/tui-do` → `tui-do-core` and `~/.local/bin/tui-do` →
/// `exe` so `tui-do` is on `$PATH` in normal shells and TUI-DO sessions alike.
/// Never overwrites a regular file we didn't create.
pub fn ensure_symlinks(exe: &Path) {
    if let Some(dir) = exe.parent()
        && let Some(file_name) = exe.file_name()
        && file_name != "tui-do"
    {
        let sibling = dir.join("tui-do");
        if let Err(err) = ensure_symlink(Path::new(file_name), &sibling) {
            tracing::warn!(%err, path = %sibling.display(), "couldn't link tui-do beside tui-do-core");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local_bin = PathBuf::from(home).join(".local/bin");
        let target = exe
            .parent()
            .map(|dir| dir.join("tui-do"))
            .filter(|p| p.exists() || p.symlink_metadata().is_ok())
            .unwrap_or_else(|| exe.to_path_buf());
        let link = local_bin.join("tui-do");
        if link != target
            && let Err(err) = ensure_symlink(&target, &link)
        {
            tracing::warn!(%err, path = %link.display(), "couldn't link tui-do into ~/.local/bin");
        }
    }
}

fn ensure_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(link) {
        if meta.file_type().is_symlink() {
            if std::fs::read_link(link).ok().as_deref() == Some(target) {
                return Ok(());
            }
            std::fs::remove_file(link)?;
        } else {
            return Ok(());
        }
    } else if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

/// What a parsed CLI invocation asks to do.
#[derive(Debug, PartialEq)]
enum Action {
    Help(String),
    Version,
    Call {
        tool: &'static str,
        arguments: JsonObject,
        json: bool,
    },
}

/// Run the `tui-do` CLI for `args` (excluding `argv[0]`).
pub fn run(args: &[String], core_dir: &Path, default_addr: &str) -> anyhow::Result<()> {
    let assistant = crate::assistant::is_own_session();
    let action = parse(args, assistant)?;
    match action {
        Action::Help(text) => {
            print!("{text}");
            Ok(())
        }
        Action::Version => {
            println!("tui-do {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Action::Call {
            tool,
            mut arguments,
            json: raw_json,
        } => {
            if tool == "publish_artifact"
                && let Err(err) = crate::artifacts::inline_file_path_arg(&mut arguments)
            {
                bail!("{err}");
            }
            // Which task's terminal this is: another task gets its own
            if matches!(tool, "start_task" | "start_agent")
                && arguments.remove("here").is_none()
                && let Some(session) = crate::hooks::own_session()
            {
                arguments.insert("from_session".into(), session.into());
            }
            let token = std::fs::read_to_string(core_dir.join("token"))
                .context("tui-do-core isn't set up (no token); start the core first")?;
            let endpoint = std::fs::read_to_string(core_dir.join("endpoint"))
                .unwrap_or_else(|_| format!("http://{default_addr}"));
            let session = (tool == "start_task")
                .then(SessionLink::of_parent_claude)
                .flatten();
            let call = ForwardedCall {
                name: tool.to_string(),
                arguments,
                session,
                assistant,
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("starting CLI runtime")?;
            let outcome = rt.block_on(async {
                let client = reqwest::Client::new();
                forward_call(&client, endpoint.trim(), token.trim(), &call).await
            });
            match outcome {
                CallOutcome::Error(msg) => bail!("{msg}"),
                CallOutcome::Result(value) => handle_result(tool, &value, raw_json),
            }
        }
    }
}

fn handle_result(tool: &str, value: &Json, raw_json: bool) -> anyhow::Result<()> {
    let has_error = value.get("error").and_then(Json::as_str).is_some();
    let has_warning = value.get("warning").and_then(Json::as_str).is_some();
    if raw_json {
        println!("{}", serde_json::to_string_pretty(value)?);
        if has_error {
            let msg = value
                .get("message")
                .or_else(|| value.get("error"))
                .and_then(Json::as_str)
                .unwrap_or("command failed");
            bail!("{msg}");
        }
        if has_warning {
            let msg = value
                .get("message")
                .or_else(|| value.get("warning"))
                .and_then(Json::as_str)
                .unwrap_or("warning");
            bail!("{msg}");
        }
        return Ok(());
    }
    if let Some(err) = value.get("error").and_then(Json::as_str) {
        if let Some(msg) = value.get("message").and_then(Json::as_str) {
            bail!("{err}: {msg}");
        }
        bail!("{err}");
    }
    if let Some(warning) = value.get("warning").and_then(Json::as_str) {
        let formatted = format_result(tool, value);
        if !formatted.is_empty() {
            println!("{formatted}");
        }
        let msg = value
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or(warning);
        bail!("{warning}: {msg}");
    }
    let text = format_result(tool, value);
    if !text.is_empty() {
        println!("{text}");
    }
    Ok(())
}

// --- argument parsing ---

struct FlagParser {
    positionals: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

impl FlagParser {
    /// Parse `args`, accepting `--flag value`, `--flag=value`, `-f value`, and `--`.
    /// `value_flags` lists flag names (without leading dashes) that consume the next arg.
    fn parse(args: &[String], value_flags: &[&str]) -> anyhow::Result<Self> {
        let mut positionals = Vec::new();
        let mut flags = Vec::new();
        let mut i = 0;
        let mut rest_positional = false;
        while i < args.len() {
            let arg = &args[i];
            if rest_positional {
                positionals.push(arg.clone());
                i += 1;
                continue;
            }
            if arg == "--" {
                rest_positional = true;
                i += 1;
                continue;
            }
            if let Some(long) = arg.strip_prefix("--") {
                if let Some((name, val)) = long.split_once('=') {
                    flags.push((name.to_string(), Some(val.to_string())));
                } else if value_flags.contains(&long) {
                    let val = args
                        .get(i + 1)
                        .with_context(|| format!("--{long} requires a value"))?;
                    flags.push((long.to_string(), Some(val.clone())));
                    i += 1;
                } else {
                    flags.push((long.to_string(), None));
                }
            } else if let Some(short) = arg.strip_prefix('-')
                && !short.is_empty()
                && short != "-"
                && short.len() == 1
            {
                if value_flags.contains(&short) {
                    let val = args
                        .get(i + 1)
                        .with_context(|| format!("-{short} requires a value"))?;
                    flags.push((short.to_string(), Some(val.clone())));
                    i += 1;
                } else {
                    flags.push((short.to_string(), None));
                }
            } else {
                positionals.push(arg.clone());
            }
            i += 1;
        }
        Ok(Self { positionals, flags })
    }

    fn flag(&self, names: &[&str]) -> bool {
        self.flags
            .iter()
            .any(|(k, v)| names.contains(&k.as_str()) && v.is_none())
    }

    fn value(&self, names: &[&str]) -> anyhow::Result<Option<String>> {
        let mut found = None;
        for (k, v) in &self.flags {
            if names.contains(&k.as_str()) {
                let Some(val) = v else {
                    bail!("--{k} requires a value");
                };
                found = Some(val.clone());
            }
        }
        Ok(found)
    }

    fn ensure_known(&self, allowed: &[&str]) -> anyhow::Result<()> {
        for (k, _) in &self.flags {
            if !allowed.contains(&k.as_str()) {
                let prefix = if k.len() == 1 { "-" } else { "--" };
                bail!("unknown option {prefix}{k} (run with --help)");
            }
        }
        Ok(())
    }
}

fn parse(raw_args: &[String], assistant: bool) -> anyhow::Result<Action> {
    let mut json = false;
    let mut help = false;
    let mut help_all = false;
    let mut filtered = Vec::with_capacity(raw_args.len());
    let mut after_sep = false;
    for arg in raw_args {
        if !after_sep {
            if arg == "--" {
                after_sep = true;
                filtered.push(arg.clone());
                continue;
            }
            if arg == "--json" {
                json = true;
                continue;
            }
            if arg == "--help" || arg == "-h" {
                help = true;
                continue;
            }
            if arg == "--help-all" {
                help = true;
                help_all = true;
                continue;
            }
        }
        filtered.push(arg.clone());
    }

    let Some(cmd) = filtered.first().map(String::as_str) else {
        return Ok(Action::Help(top_help(assistant || help_all)));
    };
    if cmd == "--version" || cmd == "-V" || cmd == "version" {
        return Ok(Action::Version);
    }
    if cmd == "help" {
        let topic = filtered.get(1).map(String::as_str);
        return Ok(Action::Help(
            topic
                .and_then(command_help)
                .map(str::to_string)
                .unwrap_or_else(|| top_help(assistant || help_all)),
        ));
    }
    if help {
        return Ok(Action::Help(
            command_help(cmd)
                .map(str::to_string)
                .unwrap_or_else(|| top_help(assistant || help_all)),
        ));
    }

    let rest = &filtered[1..];
    let (tool, arguments) = match cmd {
        "start" => ("start_task", parse_start(rest)?),
        "plan" => ("update_plan", parse_update_plan(rest)?),
        "complete" => ("complete_task", parse_complete(rest)?),
        "task" | "get" => ("get_task", parse_get_task(rest)?),
        "tasks" | "list" => ("list_tasks", parse_list_tasks(rest)?),
        "add" | "create" => ("create_task", parse_create_task(rest)?),
        "update" => ("update_task", parse_update_task(rest)?),
        "delete" | "rm" => ("delete_task", parse_delete_task(rest)?),
        "artifact" => parse_artifact(rest)?,
        "projects" => {
            if !rest.is_empty() {
                bail!(
                    "`tui-do projects` takes no arguments (use `tui-do project create|update|delete`)"
                );
            }
            ("list_projects", JsonObject::new())
        }
        "project" => parse_project(rest)?,
        "plans" => parse_plans(rest)?,
        "daily" => parse_daily(rest)?,
        "weekly" => parse_weekly(rest)?,
        // Assistant commands
        "machines" => {
            if !rest.is_empty() {
                bail!("`tui-do machines` takes no arguments");
            }
            ("list_machines", JsonObject::new())
        }
        "sessions" => ("list_sessions", parse_sessions(rest)?),
        "read-session" => ("read_session", parse_read_session(rest)?),
        "start-agent" => ("start_agent", parse_start_agent(rest)?),
        "start-session" => ("start_session", parse_start_session(rest)?),
        "folders" => ("list_folders", parse_folders(rest)?),
        "setup-project" => ("set_up_project", parse_setup_project(rest)?),
        other => bail!("unknown command {other:?} (run `tui-do --help`)"),
    };

    Ok(Action::Call {
        tool,
        arguments,
        json,
    })
}

fn read_text_arg(
    positional: Option<String>,
    file: Option<String>,
    stdin_flag: bool,
    allow_piped_stdin: bool,
    label: &str,
) -> anyhow::Result<String> {
    if let Some(path) = file {
        if path == "-" {
            return read_stdin();
        }
        return std::fs::read_to_string(&path).with_context(|| format!("reading {path}"));
    }
    if stdin_flag {
        return read_stdin();
    }
    if let Some(text) = positional {
        if text == "-" {
            return read_stdin();
        }
        return Ok(text);
    }
    if allow_piped_stdin && !std::io::stdin().is_terminal() {
        return read_stdin();
    }
    bail!("{label} is required (pass as an argument, --file <path>, or pipe via stdin)");
}

fn read_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("reading stdin")?;
    Ok(buf)
}

fn parse_bool(value: &str, flag: &str) -> anyhow::Result<bool> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => bail!("--{flag} must be true or false, got {other:?}"),
    }
}

fn parse_start(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["project", "p"])?;
    p.ensure_known(&["project", "p", "here"])?;
    let task_id = p
        .positionals
        .first()
        .cloned()
        .context("usage: tui-do start <task-id> [--project <slug>] [--here]")?;
    let mut obj = JsonObject::new();
    obj.insert("task_id".into(), task_id.into());
    if p.flag(&["here"]) {
        obj.insert("here".into(), true.into());
    }
    if let Some(project) = p.value(&["project", "p"])? {
        obj.insert("expected_project".into(), project.into());
    }
    Ok(obj)
}

fn parse_update_plan(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["file", "f", "content"])?;
    p.ensure_known(&["file", "f", "content", "stdin"])?;
    let task_id = p
        .positionals
        .first()
        .cloned()
        .context("usage: tui-do plan <task-id> [<content> | --file <path> | --stdin]")?;
    let positional = p
        .value(&["content"])?
        .or_else(|| (p.positionals.len() > 1).then(|| p.positionals[1..].join(" ")));
    let content = read_text_arg(
        positional,
        p.value(&["file", "f"])?,
        p.flag(&["stdin"]),
        true,
        "plan content",
    )?;
    let mut obj = JsonObject::new();
    obj.insert("task_id".into(), task_id.into());
    obj.insert("content".into(), content.into());
    Ok(obj)
}

fn parse_complete(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["summary", "m", "file", "f"])?;
    p.ensure_known(&["summary", "m", "file", "f", "stdin"])?;
    let task_id = p.positionals.first().cloned().context(
        "usage: tui-do complete <task-id> [<summary> | -m <text> | --file <path> | --stdin]",
    )?;
    let positional = p
        .value(&["summary", "m"])?
        .or_else(|| (p.positionals.len() > 1).then(|| p.positionals[1..].join(" ")));
    let summary = read_text_arg(
        positional,
        p.value(&["file", "f"])?,
        p.flag(&["stdin"]),
        true,
        "completion summary",
    )?;
    let mut obj = JsonObject::new();
    obj.insert("task_id".into(), task_id.into());
    obj.insert("summary".into(), summary.into());
    Ok(obj)
}

fn parse_get_task(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &[])?;
    p.ensure_known(&[])?;
    let identifier = p
        .positionals
        .first()
        .cloned()
        .context("usage: tui-do task <id-or-slug>")?;
    let mut obj = JsonObject::new();
    obj.insert("identifier".into(), identifier.into());
    Ok(obj)
}

fn parse_list_tasks(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["project", "p", "state", "s", "due", "d"])?;
    p.ensure_known(&[
        "project",
        "p",
        "state",
        "s",
        "due",
        "d",
        "all",
        "include-completed",
    ])?;
    let mut obj = JsonObject::new();
    if let Some(project) = p.value(&["project", "p"])? {
        obj.insert("project".into(), project.into());
    }
    if let Some(state) = p.value(&["state", "s"])? {
        obj.insert("state".into(), state.into());
    }
    if let Some(due) = p.value(&["due", "d"])? {
        obj.insert("due".into(), due.into());
    }
    if p.flag(&["all", "include-completed"]) {
        obj.insert("include_completed".into(), true.into());
    }
    Ok(obj)
}

fn parse_autostart_flags(p: &FlagParser) -> anyhow::Result<Option<Json>> {
    let mut auto = serde_json::Map::new();
    if let Some(v) = p.value(&["autostart-agent"])? {
        auto.insert("agent".into(), v.into());
    }
    if let Some(v) = p.value(&["autostart-model"])? {
        auto.insert("model".into(), v.into());
    }
    if let Some(v) = p.value(&["autostart-effort"])? {
        auto.insert("effort".into(), v.into());
    }
    if let Some(v) = p.value(&["autostart-permission-mode"])? {
        auto.insert("permission_mode".into(), v.into());
    }
    if let Some(v) = p.value(&["autostart-device"])? {
        auto.insert("device".into(), v.into());
    }
    if p.flag(&["autostart-complete"]) {
        auto.insert("complete_on_its_own".into(), true.into());
    }
    if p.flag(&["autostart"]) || !auto.is_empty() {
        Ok(Some(Json::Object(auto)))
    } else {
        Ok(None)
    }
}

fn parse_create_task(args: &[String]) -> anyhow::Result<JsonObject> {
    let value_flags = [
        "project",
        "p",
        "due",
        "d",
        "recurrence",
        "r",
        "at",
        "timezone",
        "tz",
        "description",
        "description-file",
        "autostart-agent",
        "autostart-model",
        "autostart-effort",
        "autostart-permission-mode",
        "autostart-device",
    ];
    let p = FlagParser::parse(args, &value_flags)?;
    let mut allowed = value_flags.to_vec();
    allowed.extend(["autostart", "autostart-complete"]);
    p.ensure_known(&allowed)?;
    if p.positionals.is_empty() {
        bail!(
            "usage: tui-do add <title> [--project <slug>] [--due YYYY-MM-DD] [--description <text>]"
        );
    }
    let title = p.positionals.join(" ");
    let mut obj = JsonObject::new();
    obj.insert("title".into(), title.into());
    if let Some(v) = p.value(&["project", "p"])? {
        obj.insert("project".into(), v.into());
    }
    if let Some(v) = p.value(&["due", "d"])? {
        obj.insert("due".into(), v.into());
    }
    if let Some(v) = p.value(&["recurrence", "r"])? {
        obj.insert("recurrence".into(), v.into());
    }
    if let Some(v) = p.value(&["at"])? {
        obj.insert("at".into(), v.into());
    }
    if let Some(v) = p.value(&["timezone", "tz"])? {
        obj.insert("timezone".into(), v.into());
    }
    if let Some(path) = p.value(&["description-file"])? {
        let text = read_text_arg(None, Some(path), false, false, "description")?;
        obj.insert("description".into(), text.into());
    } else if let Some(v) = p.value(&["description"])? {
        obj.insert("description".into(), v.into());
    }
    if let Some(autostart) = parse_autostart_flags(&p)? {
        obj.insert("autostart".into(), autostart);
    }
    Ok(obj)
}

fn parse_update_task(args: &[String]) -> anyhow::Result<JsonObject> {
    let value_flags = [
        "title",
        "state",
        "s",
        "project",
        "p",
        "due",
        "d",
        "recurrence",
        "r",
        "at",
        "timezone",
        "tz",
        "plan",
        "description",
        "description-file",
        "autostart-agent",
        "autostart-model",
        "autostart-effort",
        "autostart-permission-mode",
        "autostart-device",
    ];
    let p = FlagParser::parse(args, &value_flags)?;
    let mut allowed = value_flags.to_vec();
    allowed.extend([
        "clear-due",
        "clear-recurrence",
        "clear-at",
        "clear-timezone",
        "clear-autostart",
        "autostart",
        "autostart-complete",
    ]);
    p.ensure_known(&allowed)?;
    let slug =
        p.positionals.first().cloned().context(
            "usage: tui-do update <id-or-slug> [--title ...] [--state ...] [--project ...]",
        )?;
    let mut obj = JsonObject::new();
    obj.insert("slug".into(), slug.into());
    if let Some(v) = p.value(&["title"])? {
        obj.insert("title".into(), v.into());
    }
    if let Some(v) = p.value(&["state", "s"])? {
        obj.insert("state".into(), v.into());
    }
    if let Some(v) = p.value(&["project", "p"])? {
        obj.insert("project".into(), v.into());
    }
    if p.flag(&["clear-due"]) {
        obj.insert("due".into(), "".into());
    } else if let Some(v) = p.value(&["due", "d"])? {
        obj.insert("due".into(), v.into());
    }
    if p.flag(&["clear-recurrence"]) {
        obj.insert("recurrence".into(), Json::Null);
    } else if let Some(v) = p.value(&["recurrence", "r"])? {
        obj.insert("recurrence".into(), v.into());
    }
    if p.flag(&["clear-at"]) {
        obj.insert("at".into(), Json::Null);
    } else if let Some(v) = p.value(&["at"])? {
        obj.insert("at".into(), v.into());
    }
    if p.flag(&["clear-timezone"]) {
        obj.insert("timezone".into(), Json::Null);
    } else if let Some(v) = p.value(&["timezone", "tz"])? {
        obj.insert("timezone".into(), v.into());
    }
    if let Some(v) = p.value(&["plan"])? {
        obj.insert("plan".into(), v.into());
    }
    if let Some(path) = p.value(&["description-file"])? {
        let text = read_text_arg(None, Some(path), false, false, "description")?;
        obj.insert("description".into(), text.into());
    } else if let Some(v) = p.value(&["description"])? {
        obj.insert("description".into(), v.into());
    }
    if p.flag(&["clear-autostart"]) {
        obj.insert("autostart".into(), Json::Null);
    } else if let Some(autostart) = parse_autostart_flags(&p)? {
        obj.insert("autostart".into(), autostart);
    }
    Ok(obj)
}

fn parse_delete_task(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &[])?;
    p.ensure_known(&[])?;
    let slug = p
        .positionals
        .first()
        .cloned()
        .context("usage: tui-do delete <task-slug>")?;
    let mut obj = JsonObject::new();
    obj.insert("slug".into(), slug.into());
    Ok(obj)
}

fn parse_artifact(args: &[String]) -> anyhow::Result<(&'static str, JsonObject)> {
    let Some(sub) = args.first().map(String::as_str) else {
        bail!("usage: tui-do artifact <publish|delete> ...");
    };
    let rest = &args[1..];
    match sub {
        "publish" => {
            let value_flags = [
                "title",
                "t",
                "slug",
                "description",
                "d",
                "author",
                "html",
                "file",
                "f",
                "url",
            ];
            let p = FlagParser::parse(rest, &value_flags)?;
            let mut allowed = value_flags.to_vec();
            allowed.push("stdin");
            p.ensure_known(&allowed)?;
            let task_id = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do artifact publish <task-id> --title <title> (--file <path> | --html <html> | --url <url>)")?;
            let title = p.value(&["title", "t"])?.context("--title is required")?;
            let mut obj = JsonObject::new();
            obj.insert("task_id".into(), task_id.into());
            obj.insert("title".into(), title.into());
            if let Some(v) = p.value(&["slug"])? {
                obj.insert("slug".into(), v.into());
            }
            if let Some(v) = p.value(&["description", "d"])? {
                obj.insert("description".into(), v.into());
            }
            if let Some(v) = p.value(&["author"])? {
                obj.insert("author".into(), v.into());
            }
            if let Some(v) = p.value(&["file", "f"])? {
                obj.insert("file_path".into(), v.into());
            } else if let Some(v) = p.value(&["url"])? {
                obj.insert("url".into(), v.into());
            } else if let Some(v) = p.value(&["html"])? {
                let html = if v == "-" { read_stdin()? } else { v };
                obj.insert("html".into(), html.into());
            } else if p.flag(&["stdin"]) || !std::io::stdin().is_terminal() {
                obj.insert("html".into(), read_stdin()?.into());
            } else {
                bail!(
                    "pass one of --file <path>, --html <html>, --url <url>, or pipe HTML via stdin"
                );
            }
            Ok(("publish_artifact", obj))
        }
        "delete" | "rm" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let [task_id, slug] = &p.positionals[..] else {
                bail!("usage: tui-do artifact delete <task-id> <slug>");
            };
            let mut obj = JsonObject::new();
            obj.insert("task_id".into(), task_id.clone().into());
            obj.insert("slug".into(), slug.clone().into());
            Ok(("delete_artifact", obj))
        }
        other => bail!("unknown artifact subcommand {other:?} (expected publish or delete)"),
    }
}

fn parse_project(args: &[String]) -> anyhow::Result<(&'static str, JsonObject)> {
    let Some(sub) = args.first().map(String::as_str) else {
        bail!("usage: tui-do project <list|create|update|delete> ...");
    };
    let rest = &args[1..];
    match sub {
        "list" | "ls" => Ok(("list_projects", JsonObject::new())),
        "create" | "add" => {
            let value_flags = ["directory", "dir", "machine", "remote"];
            let p = FlagParser::parse(rest, &value_flags)?;
            p.ensure_known(&value_flags)?;
            if p.positionals.is_empty() {
                bail!(
                    "usage: tui-do project create <title> [--directory <path>] [--machine <id>] [--remote <url>]"
                );
            }
            let mut obj = JsonObject::new();
            obj.insert("title".into(), p.positionals.join(" ").into());
            if let Some(v) = p.value(&["directory", "dir"])? {
                obj.insert("directory".into(), v.into());
            }
            if let Some(v) = p.value(&["machine"])? {
                obj.insert("machine".into(), v.into());
            }
            if let Some(v) = p.value(&["remote"])? {
                obj.insert("remote".into(), v.into());
            }
            Ok(("create_project", obj))
        }
        "update" => {
            let value_flags = [
                "title",
                "directory",
                "dir",
                "machine",
                "remote",
                "muted",
                "archived",
            ];
            let p = FlagParser::parse(rest, &value_flags)?;
            p.ensure_known(&value_flags)?;
            let slug = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do project update <slug> [--title ...] [--directory ...] [--muted true|false] [--archived true|false]")?;
            let mut obj = JsonObject::new();
            obj.insert("slug".into(), slug.into());
            if let Some(v) = p.value(&["title"])? {
                obj.insert("title".into(), v.into());
            }
            if let Some(v) = p.value(&["directory", "dir"])? {
                obj.insert("directory".into(), v.into());
            }
            if let Some(v) = p.value(&["machine"])? {
                obj.insert("machine".into(), v.into());
            }
            if let Some(v) = p.value(&["remote"])? {
                obj.insert("remote".into(), v.into());
            }
            if let Some(v) = p.value(&["muted"])? {
                obj.insert("muted".into(), parse_bool(&v, "muted")?.into());
            }
            if let Some(v) = p.value(&["archived"])? {
                obj.insert("archived".into(), parse_bool(&v, "archived")?.into());
            }
            Ok(("update_project", obj))
        }
        "delete" | "rm" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let slug = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do project delete <slug>")?;
            let mut obj = JsonObject::new();
            obj.insert("slug".into(), slug.into());
            Ok(("delete_project", obj))
        }
        other => {
            bail!("unknown project subcommand {other:?} (expected list, create, update, or delete)")
        }
    }
}

fn parse_plans(args: &[String]) -> anyhow::Result<(&'static str, JsonObject)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(("list_plans", JsonObject::new()));
    };
    let rest = &args[1..];
    match sub {
        "list" | "ls" => Ok(("list_plans", JsonObject::new())),
        "get" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let slug = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do plans get <slug>")?;
            let mut obj = JsonObject::new();
            obj.insert("slug".into(), slug.into());
            Ok(("get_plan", obj))
        }
        "save" => {
            let value_flags = ["title", "task", "file", "f", "content"];
            let p = FlagParser::parse(rest, &value_flags)?;
            let mut allowed = value_flags.to_vec();
            allowed.push("stdin");
            p.ensure_known(&allowed)?;
            let slug = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do plans save <slug> [--title ...] [--task ...] [<content> | --file <path> | --stdin]")?;
            let positional = p
                .value(&["content"])?
                .or_else(|| (p.positionals.len() > 1).then(|| p.positionals[1..].join(" ")));
            let content = read_text_arg(
                positional,
                p.value(&["file", "f"])?,
                p.flag(&["stdin"]),
                true,
                "plan content",
            )?;
            let mut obj = JsonObject::new();
            obj.insert("slug".into(), slug.into());
            obj.insert("content".into(), content.into());
            if let Some(v) = p.value(&["title"])? {
                obj.insert("title".into(), v.into());
            }
            if let Some(v) = p.value(&["task"])? {
                obj.insert("task".into(), v.into());
            }
            Ok(("save_plan", obj))
        }
        "delete" | "rm" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let slug = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do plans delete <slug>")?;
            let mut obj = JsonObject::new();
            obj.insert("slug".into(), slug.into());
            Ok(("delete_plan", obj))
        }
        other => bail!("unknown plans subcommand {other:?} (expected list, get, save, or delete)"),
    }
}

fn parse_daily(args: &[String]) -> anyhow::Result<(&'static str, JsonObject)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(("list_daily_notes", JsonObject::new()));
    };
    let rest = &args[1..];
    match sub {
        "list" | "ls" => Ok(("list_daily_notes", JsonObject::new())),
        "get" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let date = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do daily get <YYYY-MM-DD>")?;
            let mut obj = JsonObject::new();
            obj.insert("date".into(), date.into());
            Ok(("get_daily_note", obj))
        }
        "save" => {
            let p = FlagParser::parse(rest, &["file", "f", "content"])?;
            p.ensure_known(&["file", "f", "content", "stdin"])?;
            let date = p.positionals.first().cloned().context(
                "usage: tui-do daily save <YYYY-MM-DD> [<content> | --file <path> | --stdin]",
            )?;
            let positional = p
                .value(&["content"])?
                .or_else(|| (p.positionals.len() > 1).then(|| p.positionals[1..].join(" ")));
            let content = read_text_arg(
                positional,
                p.value(&["file", "f"])?,
                p.flag(&["stdin"]),
                true,
                "daily note content",
            )?;
            let mut obj = JsonObject::new();
            obj.insert("date".into(), date.into());
            obj.insert("content".into(), content.into());
            Ok(("save_daily_note", obj))
        }
        other => bail!("unknown daily subcommand {other:?} (expected list, get, or save)"),
    }
}

fn parse_weekly(args: &[String]) -> anyhow::Result<(&'static str, JsonObject)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(("list_weekly_updates", JsonObject::new()));
    };
    let rest = &args[1..];
    match sub {
        "list" | "ls" => Ok(("list_weekly_updates", JsonObject::new())),
        "get" => {
            let p = FlagParser::parse(rest, &[])?;
            p.ensure_known(&[])?;
            let week = p
                .positionals
                .first()
                .cloned()
                .context("usage: tui-do weekly get <YYYY-WXX>")?;
            let mut obj = JsonObject::new();
            obj.insert("weekId".into(), week.into());
            Ok(("get_weekly_update", obj))
        }
        "save" => {
            let p = FlagParser::parse(rest, &["file", "f", "content"])?;
            p.ensure_known(&["file", "f", "content", "stdin"])?;
            let week = p.positionals.first().cloned().context(
                "usage: tui-do weekly save <YYYY-WXX> [<content> | --file <path> | --stdin]",
            )?;
            let positional = p
                .value(&["content"])?
                .or_else(|| (p.positionals.len() > 1).then(|| p.positionals[1..].join(" ")));
            let content = read_text_arg(
                positional,
                p.value(&["file", "f"])?,
                p.flag(&["stdin"]),
                true,
                "weekly update content",
            )?;
            let mut obj = JsonObject::new();
            obj.insert("weekId".into(), week.into());
            obj.insert("content".into(), content.into());
            Ok(("save_weekly_update", obj))
        }
        other => bail!("unknown weekly subcommand {other:?} (expected list, get, or save)"),
    }
}

// --- session and fleet command parsers (the Assistant's, but for start-agent) ---

fn parse_sessions(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["machine", "m"])?;
    p.ensure_known(&["machine", "m"])?;
    let mut obj = JsonObject::new();
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    Ok(obj)
}

fn parse_read_session(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["machine", "m", "lines", "n"])?;
    p.ensure_known(&["machine", "m", "lines", "n"])?;
    let session = p.positionals.first().cloned().context(
        "usage: tui-do read-session <session-id> [--machine <id-or-name>] [--lines <n>]",
    )?;
    let mut obj = JsonObject::new();
    obj.insert("session".into(), session.into());
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    if let Some(lines) = p.value(&["lines", "n"])? {
        let n: u64 = lines
            .parse()
            .with_context(|| format!("--lines must be an integer, got {lines:?}"))?;
        obj.insert("lines".into(), n.into());
    }
    Ok(obj)
}

fn insert_agent_flags(p: &FlagParser, obj: &mut JsonObject) -> anyhow::Result<()> {
    if let Some(v) = p.value(&["agent"])? {
        obj.insert("agent".into(), v.into());
    }
    if let Some(v) = p.value(&["model"])? {
        obj.insert("model".into(), v.into());
    }
    if let Some(v) = p.value(&["effort"])? {
        obj.insert("effort".into(), v.into());
    }
    if let Some(v) = p.value(&["permission-mode"])? {
        obj.insert("permission_mode".into(), v.into());
    }
    Ok(())
}

fn parse_start_agent(args: &[String]) -> anyhow::Result<JsonObject> {
    let value_flags = [
        "machine",
        "m",
        "agent",
        "model",
        "effort",
        "permission-mode",
    ];
    let p = FlagParser::parse(args, &value_flags)?;
    p.ensure_known(&value_flags)?;
    let task_id = p
        .positionals
        .first()
        .cloned()
        .context("usage: tui-do start-agent <task-id> [--machine <m>] [--agent claude|codex|gemini] [--model <m>] [--effort <e>] [--permission-mode default|plan]")?;
    let mut obj = JsonObject::new();
    obj.insert("task_id".into(), task_id.into());
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    insert_agent_flags(&p, &mut obj)?;
    Ok(obj)
}

fn parse_start_session(args: &[String]) -> anyhow::Result<JsonObject> {
    let value_flags = [
        "name",
        "prompt",
        "machine",
        "m",
        "folder",
        "agent",
        "model",
        "effort",
        "permission-mode",
    ];
    let p = FlagParser::parse(args, &value_flags)?;
    p.ensure_known(&value_flags)?;
    let name = p
        .value(&["name"])?
        .context("usage: tui-do start-session --name <title> --prompt <text> [--machine <m>] [--folder <path>]")?;
    let prompt = p
        .value(&["prompt"])?
        .or_else(|| (!p.positionals.is_empty()).then(|| p.positionals.join(" ")))
        .context("--prompt is required")?;
    let mut obj = JsonObject::new();
    obj.insert("name".into(), name.into());
    obj.insert("prompt".into(), prompt.into());
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    if let Some(f) = p.value(&["folder"])? {
        obj.insert("folder".into(), f.into());
    }
    insert_agent_flags(&p, &mut obj)?;
    Ok(obj)
}

fn parse_folders(args: &[String]) -> anyhow::Result<JsonObject> {
    let p = FlagParser::parse(args, &["machine", "m", "path"])?;
    p.ensure_known(&["machine", "m", "path"])?;
    let mut obj = JsonObject::new();
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    if let Some(path) = p
        .value(&["path"])?
        .or_else(|| p.positionals.first().cloned())
    {
        obj.insert("path".into(), path.into());
    }
    Ok(obj)
}

fn parse_setup_project(args: &[String]) -> anyhow::Result<JsonObject> {
    let value_flags = ["folder", "machine", "m", "clone", "github"];
    let p = FlagParser::parse(args, &value_flags)?;
    p.ensure_known(&value_flags)?;
    if p.positionals.is_empty() {
        bail!(
            "usage: tui-do setup-project <title> --folder <path> [--machine <m>] [--clone <url>] [--github private|public]"
        );
    }
    let folder = p.value(&["folder"])?.context("--folder is required")?;
    let mut obj = JsonObject::new();
    obj.insert("title".into(), p.positionals.join(" ").into());
    obj.insert("folder".into(), folder.into());
    if let Some(m) = p.value(&["machine", "m"])? {
        obj.insert("machine".into(), m.into());
    }
    if let Some(c) = p.value(&["clone"])? {
        obj.insert("clone".into(), c.into());
    }
    if let Some(g) = p.value(&["github"])? {
        obj.insert("github".into(), g.into());
    }
    Ok(obj)
}

// --- output formatting ---

fn s<'a>(val: &'a Json, key: &str) -> &'a str {
    val.get(key).and_then(Json::as_str).unwrap_or("")
}

fn format_result(tool: &str, value: &Json) -> String {
    if value.get("warning").and_then(Json::as_str) == Some("PROJECT_MISMATCH") {
        let mut out = String::new();
        out.push_str(s(value, "message"));
        if let Some(alts) = value.get("alternatives").and_then(Json::as_array)
            && !alts.is_empty()
        {
            out.push_str("\nAlternatives:\n");
            for alt in alts {
                out.push_str(&format!("  {}  {}\n", s(alt, "id"), s(alt, "title")));
            }
        }
        return out.trim_end().to_string();
    }
    if value.get("warning").and_then(Json::as_str) == Some("OTHER_TASKS_TERMINAL") {
        // The message, which follows as the error, says it all
        return String::new();
    }
    match tool {
        "start_task" => format_started_task(value),
        "start_agent" => format_started_agent(value),
        "get_task" => format_task_detail(value),
        "list_tasks" => format_task_list(value),
        "update_plan" => {
            let slug = value
                .get("plan")
                .and_then(|p| p.get("slug"))
                .and_then(Json::as_str)
                .or_else(|| value.get("slug").and_then(Json::as_str))
                .unwrap_or("");
            if slug.is_empty() {
                "Plan updated.".into()
            } else {
                format!("Updated plan {slug}")
            }
        }
        "complete_task" => {
            let task = &value["task"];
            if s(value, "status") == "recurring_advanced" {
                let next_due = s(task, "nextDue");
                let next_at = s(task, "nextAt");
                if next_at.is_empty() {
                    format!(
                        "Completed run for {} ({}); next due {}",
                        s(task, "id"),
                        s(task, "title"),
                        next_due
                    )
                } else {
                    format!(
                        "Completed run for {} ({}); next due {} at {}",
                        s(task, "id"),
                        s(task, "title"),
                        next_due,
                        next_at
                    )
                }
            } else {
                format!("Completed {} — {}", s(task, "id"), s(task, "title"))
            }
        }
        "create_task" => {
            let id = s(value, "id");
            let title = s(value, "title");
            let slug = s(value, "slug");
            format!("Created {id} ({slug}) — {title}")
        }
        "update_task" => {
            let id = s(value, "id");
            let state = s(value, "state");
            let title = s(value, "title");
            format!("Updated {id} [{state}] — {title}")
        }
        "delete_task" | "delete_project" | "delete_plan" => {
            format!("Deleted {}", s(value, "deleted"))
        }
        "list_projects" => format_project_list(value),
        "create_project" | "update_project" => {
            format!("{} ({})", s(value, "title"), s(value, "slug"))
        }
        "list_plans" => format_plan_list(value),
        "get_plan" | "save_plan" => format_plan_doc(value),
        "list_daily_notes" => format_string_or_dated_list(value, "date"),
        "get_daily_note" => format_daily_note(value),
        "save_daily_note" => format!("Saved daily note {}", s(value, "date")),
        "list_weekly_updates" => format_string_or_dated_list(value, "weekId"),
        "get_weekly_update" => format_weekly_update(value),
        "save_weekly_update" => format!("Saved weekly update {}", s(value, "weekId")),
        "publish_artifact" => {
            let art = value.get("artifact").unwrap_or(value);
            let slug = s(art, "slug");
            let title = s(art, "title");
            let url = s(art, "url");
            if url.is_empty() {
                format!("Published artifact {slug} — {title}")
            } else {
                format!("Published artifact {slug} — {title} ({url})")
            }
        }
        "delete_artifact" => format!("Deleted artifact {}", s(value, "slug")),
        "read_session" => {
            let screen = s(value, "screen");
            if !screen.is_empty() {
                screen.to_string()
            } else {
                serde_json::to_string_pretty(value).unwrap_or_default()
            }
        }
        _ => serde_json::to_string_pretty(value).unwrap_or_default(),
    }
}

fn format_started_agent(value: &Json) -> String {
    let task = &value["task"];
    let what = format!("{} — {}", s(task, "id"), s(task, "title"));
    let agent = match s(&value["session"], "agent") {
        "" => "an agent",
        agent => agent,
    };
    let machine = s(value, "machine");
    if value["started"] == true {
        format!("Started {agent} on {what}, in the task's own terminal on {machine}.")
    } else {
        format!("{what} already has a running terminal on {machine}; nothing was started.")
    }
}

fn format_started_task(value: &Json) -> String {
    let task = &value["task"];
    let plan = &value["plan"];
    let mut out = format!(
        "Task {} [{}] — {}\n",
        s(task, "id"),
        s(task, "state"),
        s(task, "title")
    );
    out.push_str(&format!("Slug: {}\n", s(task, "slug")));
    if !s(task, "project").is_empty() {
        out.push_str(&format!("Project: {}\n", s(task, "project")));
    }
    if !s(task, "due").is_empty() {
        out.push_str(&format!("Due: {}\n", s(task, "due")));
    }
    append_attachments_and_artifacts(&mut out, task);
    let desc = s(task, "description").trim();
    if !desc.is_empty() {
        out.push_str("\n## Description\n");
        out.push_str(desc);
        out.push('\n');
    }
    let plan_slug = s(plan, "slug");
    let plan_content = s(plan, "content").trim();
    if !plan_slug.is_empty() {
        out.push_str(&format!("\n## Plan ({plan_slug})\n"));
        if plan_content.is_empty() {
            out.push_str("(empty)\n");
        } else {
            out.push_str(plan_content);
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

fn format_task_detail(value: &Json) -> String {
    let mut out = format!(
        "Task {} [{}] — {}\n",
        s(value, "id"),
        s(value, "state"),
        s(value, "title")
    );
    out.push_str(&format!("Slug: {}\n", s(value, "slug")));
    if !s(value, "project").is_empty() {
        out.push_str(&format!("Project: {}\n", s(value, "project")));
    }
    if !s(value, "due").is_empty() {
        let at = s(value, "at");
        if at.is_empty() {
            out.push_str(&format!("Due: {}\n", s(value, "due")));
        } else {
            out.push_str(&format!("Due: {} {}\n", s(value, "due"), at));
        }
    }
    if !s(value, "recurrence").is_empty() {
        out.push_str(&format!("Recurrence: {}\n", s(value, "recurrence")));
    }
    append_attachments_and_artifacts(&mut out, value);
    let desc = s(value, "description").trim();
    if !desc.is_empty() {
        out.push_str("\n## Description\n");
        out.push_str(desc);
        out.push('\n');
    }
    let plan_content = s(value, "planContent").trim();
    if !plan_content.is_empty() {
        out.push_str("\n## Plan\n");
        out.push_str(plan_content);
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn append_attachments_and_artifacts(out: &mut String, obj: &Json) {
    if let Some(atts) = obj.get("attachments").and_then(Json::as_array)
        && !atts.is_empty()
    {
        out.push_str("Attachments:\n");
        for att in atts {
            if let Some(path) = att.as_str() {
                out.push_str(&format!("  {path}\n"));
            } else if let Some(path) = att.get("path").and_then(Json::as_str) {
                out.push_str(&format!("  {path}\n"));
            }
        }
    }
    if let Some(arts) = obj.get("artifacts").and_then(Json::as_array)
        && !arts.is_empty()
    {
        out.push_str("Artifacts:\n");
        for art in arts {
            let slug = s(art, "slug");
            let title = s(art, "title");
            out.push_str(&format!("  {slug} — {title}\n"));
        }
    }
}

fn format_task_list(value: &Json) -> String {
    let Some(items) = value.as_array() else {
        return serde_json::to_string_pretty(value).unwrap_or_default();
    };
    if items.is_empty() {
        return "No tasks.".into();
    }
    let mut lines = Vec::with_capacity(items.len());
    for t in items {
        let id = s(t, "id");
        let state = s(t, "state");
        let project = s(t, "project");
        let due = s(t, "due");
        let title = s(t, "title");
        let mut meta = Vec::new();
        if !project.is_empty() {
            meta.push(project.to_string());
        }
        if !due.is_empty() {
            meta.push(format!("due:{due}"));
        }
        if meta.is_empty() {
            lines.push(format!("{id:<7} [{state:<11}] {title}"));
        } else {
            lines.push(format!(
                "{id:<7} [{state:<11}] ({}) {title}",
                meta.join(", ")
            ));
        }
    }
    lines.join("\n")
}

fn format_project_list(value: &Json) -> String {
    let Some(items) = value.as_array() else {
        return serde_json::to_string_pretty(value).unwrap_or_default();
    };
    if items.is_empty() {
        return "No projects.".into();
    }
    let mut lines = Vec::with_capacity(items.len());
    for p in items {
        let slug = s(p, "slug");
        let title = s(p, "title");
        let dir = s(p, "directory");
        let archived = p.get("archived").and_then(Json::as_bool).unwrap_or(false);
        let tag = if archived { " [archived]" } else { "" };
        if dir.is_empty() {
            lines.push(format!("{slug:<20} {title}{tag}"));
        } else {
            lines.push(format!("{slug:<20} {title}{tag}  ({dir})"));
        }
    }
    lines.join("\n")
}

fn format_plan_list(value: &Json) -> String {
    let Some(items) = value.as_array() else {
        return serde_json::to_string_pretty(value).unwrap_or_default();
    };
    if items.is_empty() {
        return "No plans.".into();
    }
    items
        .iter()
        .map(|p| {
            let slug = s(p, "slug");
            let title = s(p, "title");
            if title.is_empty() {
                slug.to_string()
            } else {
                format!("{slug} — {title}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_plan_doc(value: &Json) -> String {
    let content = s(value, "content");
    if !content.is_empty() {
        return content.trim_end().to_string();
    }
    let slug = s(value, "slug");
    format!("Saved plan {slug}")
}

fn format_string_or_dated_list(value: &Json, key: &str) -> String {
    let Some(items) = value.as_array() else {
        return serde_json::to_string_pretty(value).unwrap_or_default();
    };
    if items.is_empty() {
        return "None.".into();
    }
    items
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v.get(key).and_then(Json::as_str)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_daily_note(value: &Json) -> String {
    let mut out = format!("# {}\n", s(value, "date"));
    let content = s(value, "content").trim();
    if !content.is_empty() {
        out.push_str(content);
        out.push('\n');
    }
    if let Some(tasks) = value.get("tasks").and_then(Json::as_array)
        && !tasks.is_empty()
    {
        out.push_str("\n## Tasks due\n");
        out.push_str(&format_task_list(&json!(tasks)));
    }
    out.trim_end().to_string()
}

fn format_weekly_update(value: &Json) -> String {
    let content = s(value, "content").trim();
    if !content.is_empty() {
        content.to_string()
    } else {
        serde_json::to_string_pretty(value).unwrap_or_default()
    }
}

// --- help text ---

fn top_help(include_assistant: bool) -> String {
    let mut text = String::from(
        "tui-do — CLI for TUI-DO tasks, plans, projects, and artifacts

Usage:
  tui-do <command> [args] [--json]

Task workflow:
  start <id> [--project <slug>]           Start a task and print description, attachments, and plan
  start-agent <id>                        Start an agent on another task, in that task's own terminal
  plan <id> [<text> | --file <p> | stdin] Replace the task's plan document
  complete <id> [<summary> | --file | stdin] Complete a task with a required summary
  task <id-or-slug>                       Show task details (and completion summary if completed)
  tasks [-p <project>] [-s <state>] [--due YYYY-MM-DD] [--all]
                                          List tasks (open by default)
  artifact publish <id> --title <t> (--file <p> | --html <h> | --url <u>)
                                          Publish a mockup or visual artifact
  artifact delete <id> <slug>             Remove an artifact from a task

Task & workspace management:
  add <title> [-p <project>] [--due YYYY-MM-DD] [--description <text>]
  update <id-or-slug> [--title ...] [--state ...] [--project ...] [--due ...]
  delete <slug>
  projects                                List projects
  project <create|update|delete> ...      Manage projects
  plans [list|get|save|delete] ...        Manage standalone plans
  daily [list|get|save] ...               Daily notes
  weekly [list|get|save] ...              Weekly updates
",
    );
    if include_assistant {
        text.push_str(
            "
Assistant commands:
  machines                                List fleet machines and online status
  sessions [--machine <id-or-name>]       List live agent sessions
  read-session <id> [--machine <m>] [--lines <n>]
                                          Read a session's screen
  start-session --name <t> --prompt <p> [--machine <m>] [--folder <path>]
                                          Start a freeform agent session
  folders [--machine <m>] [--path <p>]    List folders and git repos
  setup-project <title> --folder <path> [--machine <m>] [--clone <url>] [--github private|public]
",
        );
    }
    text.push_str(
        "
Global options:
  --json                                  Print raw JSON output
  -h, --help                              Show help (use `tui-do <command> --help` for details)
  -V, --version                           Print version
",
    );
    text
}

fn command_help(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "start" => {
            "Usage: tui-do start <task-id> [--project <expected-slug>] [--here] [--json]\n\n\
             Mark a task in-progress and print its description, attachments, and plan.\n\
             Bare numbers resolve to the current year (e.g. 029 -> 26-029).\n\n\
             In another task's terminal nothing is started: use `tui-do start-agent` to give\n\
             the task its own, or --here if the user wants it done in this one.\n"
        }
        "plan" => {
            "Usage: tui-do plan <task-id> [<content> | --file <path> | --stdin] [--json]\n\n\
             Replace the task's plan markdown document. Reads stdin automatically when piped.\n\
             Example:\n  tui-do plan 26-1393 <<'EOF'\n  # Plan\n  ...\n  EOF\n"
        }
        "complete" => {
            "Usage: tui-do complete <task-id> [<summary> | -m <summary> | --file <path> | --stdin] [--json]\n\n\
             Mark a task completed (or advance a recurring task). A summary is required.\n\
             Reads stdin automatically when piped.\n"
        }
        "task" | "get" => {
            "Usage: tui-do task <id-or-slug> [--json]\n\n\
             Show a task's details. For completed tasks, also prints the plan and completion summary.\n"
        }
        "tasks" | "list" => {
            "Usage: tui-do tasks [--project <slug>] [--state <state>] [--due YYYY-MM-DD] [--all] [--json]\n\n\
             List tasks. States: not-started, in-progress, waiting, blocked, completed.\n\
             Completed tasks are hidden unless --all, --state, or --due is passed.\n"
        }
        "add" | "create" => {
            "Usage: tui-do add <title> [options] [--json]\n\n\
             Options:\n  \
               -p, --project <slug>           Project slug\n  \
               -d, --due <YYYY-MM-DD>         Due date\n  \
               -r, --recurrence <pattern>     daily|weekly|monthly|yearly|weekdays|days:mon,wed|hours:N\n  \
               --at <HH:MM>                   Time of day (24h)\n  \
               --timezone <IANA>              Time zone for --at (e.g. Europe/Oslo)\n  \
               --description <markdown>       Task description\n  \
               --description-file <path>      Read description from file (or - for stdin)\n  \
               --autostart                    Enable scheduled autostart\n  \
               --autostart-agent <name>       claude|codex|gemini\n  \
               --autostart-model <slug>       Model override\n  \
               --autostart-effort <level>     Effort level\n  \
               --autostart-permission-mode <m> default|plan\n  \
               --autostart-device <id>        Fleet machine id\n  \
               --autostart-complete           Complete automatically when done\n"
        }
        "update" => {
            "Usage: tui-do update <id-or-slug> [options] [--json]\n\n\
             Options:\n  \
               --title <title>                New title\n  \
               -s, --state <state>            not-started|in-progress|waiting|blocked|completed\n  \
               -p, --project <slug>           Project slug\n  \
               -d, --due <YYYY-MM-DD>         Due date (--clear-due to remove)\n  \
               -r, --recurrence <pattern>     Recurrence (--clear-recurrence to remove)\n  \
               --at <HH:MM>                   Due time (--clear-at to remove)\n  \
               --timezone <IANA>              Time zone (--clear-timezone to reset)\n  \
               --plan <slug>                  Associated plan slug\n  \
               --description <markdown>       Description (--description-file <path>)\n  \
               --autostart-* / --clear-autostart\n"
        }
        "delete" | "rm" => "Usage: tui-do delete <task-slug> [--json]\n\nDelete a task.\n",
        "artifact" => {
            "Usage:\n  \
               tui-do artifact publish <task-id> --title <title> (--file <path> | --html <html> | --url <url>) [--slug <slug>] [--description <desc>] [--author <name>]\n  \
               tui-do artifact delete <task-id> <slug>\n\n\
             Publish HTML mockups, directories (with index.html), or external URLs to a task.\n\
             Reuse --slug (or --title) to update an existing artifact in place.\n"
        }
        "projects" | "project" => {
            "Usage:\n  \
               tui-do projects\n  \
               tui-do project create <title> [--directory <path>] [--machine <id>] [--remote <url>]\n  \
               tui-do project update <slug> [--title <t>] [--directory <p>] [--machine <id>] [--remote <url>] [--muted true|false] [--archived true|false]\n  \
               tui-do project delete <slug>\n"
        }
        "plans" => {
            "Usage:\n  \
               tui-do plans [list]\n  \
               tui-do plans get <slug>\n  \
               tui-do plans save <slug> [--title <t>] [--task <slug>] [<content> | --file <path> | --stdin]\n  \
               tui-do plans delete <slug>\n"
        }
        "daily" => {
            "Usage:\n  \
               tui-do daily [list]\n  \
               tui-do daily get <YYYY-MM-DD>\n  \
               tui-do daily save <YYYY-MM-DD> [<content> | --file <path> | --stdin]\n"
        }
        "weekly" => {
            "Usage:\n  \
               tui-do weekly [list]\n  \
               tui-do weekly get <YYYY-WXX>\n  \
               tui-do weekly save <YYYY-WXX> [<content> | --file <path> | --stdin]\n"
        }
        "machines" => {
            "Usage: tui-do machines [--json]\n\nList fleet machines and whether each is online.\n"
        }
        "sessions" => {
            "Usage: tui-do sessions [--machine <id-or-name>] [--json]\n\nList live sessions across the fleet.\n"
        }
        "read-session" => {
            "Usage: tui-do read-session <session-id> [--machine <id-or-name>] [--lines <n>] [--json]\n"
        }
        "start-agent" => {
            "Usage: tui-do start-agent <task-id> [--machine <m>] [--agent claude|codex|gemini] [--model <m>] [--effort <e>] [--permission-mode default|plan] [--json]\n\n\
             Start a coding agent on a task, in the task's own terminal on its machine, and leave\n\
             the work to it. It's asked to start working on the task and knows only what the task\n\
             says, so put what it needs in the task's description first (`tui-do update`).\n\
             Without --agent it's the same kind of agent as the one running this.\n"
        }
        "start-session" => {
            "Usage: tui-do start-session --name <title> --prompt <text> [--machine <m>] [--folder <path>] [--agent <a>] [--model <m>] [--effort <e>] [--permission-mode default|plan] [--json]\n"
        }
        "folders" => "Usage: tui-do folders [--machine <id-or-name>] [--path <folder>] [--json]\n",
        "setup-project" => {
            "Usage: tui-do setup-project <title> --folder <path> [--machine <m>] [--clone <url>] [--github private|public] [--json]\n"
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn start_should_parse_task_id_and_project() {
        let action = parse(&args(&["start", "1393", "--project", "tui-do"]), false).expect("parse");
        let Action::Call {
            tool,
            arguments,
            json,
        } = action
        else {
            panic!("expected Call");
        };
        assert_eq!(tool, "start_task");
        assert!(!json);
        assert_eq!(arguments["task_id"], "1393");
        assert_eq!(arguments["expected_project"], "tui-do");
    }

    #[test]
    fn start_should_take_here() {
        let action = parse(&args(&["start", "1393", "--here"]), false).expect("parse");
        let Action::Call { arguments, .. } = action else {
            panic!("expected Call");
        };
        assert_eq!(arguments["here"], true);
    }

    #[test]
    fn a_started_agent_should_be_told_in_a_line() {
        let mut started = json!({
            "session": { "id": "next", "agent": "codex" },
            "machine": "cube",
            "task": { "id": "26-002", "title": "Next" },
            "started": true,
        });
        assert_eq!(
            format_result("start_agent", &started),
            "Started codex on 26-002 — Next, in the task's own terminal on cube."
        );
        started["started"] = false.into();
        assert!(format_result("start_agent", &started).contains("already has a running terminal"));
    }

    #[test]
    fn global_json_flag_should_work_before_or_after_command() {
        let a = parse(&args(&["--json", "tasks", "-p", "tui-do", "--all"]), false).expect("parse");
        let b = parse(&args(&["tasks", "-p", "tui-do", "--all", "--json"]), false).expect("parse");
        assert_eq!(a, b);
        let Action::Call {
            tool,
            arguments,
            json,
        } = a
        else {
            panic!("expected Call");
        };
        assert_eq!(tool, "list_tasks");
        assert!(json);
        assert_eq!(arguments["project"], "tui-do");
        assert_eq!(arguments["include_completed"], true);
    }

    #[test]
    fn add_should_build_nested_autostart_object() {
        let action = parse(
            &args(&[
                "add",
                "Weekly",
                "triage",
                "-p",
                "tui-do",
                "--due=2099-01-05",
                "--recurrence",
                "weekly",
                "--at",
                "09:00",
                "--autostart-agent",
                "claude",
                "--autostart-permission-mode",
                "plan",
                "--autostart-complete",
            ]),
            false,
        )
        .expect("parse");
        let Action::Call {
            tool, arguments, ..
        } = action
        else {
            panic!("expected Call");
        };
        assert_eq!(tool, "create_task");
        assert_eq!(arguments["title"], "Weekly triage");
        assert_eq!(arguments["due"], "2099-01-05");
        assert_eq!(
            arguments["autostart"],
            json!({
                "agent": "claude",
                "permission_mode": "plan",
                "complete_on_its_own": true,
            })
        );
    }

    #[test]
    fn update_should_support_clearing_nullable_fields() {
        let action = parse(
            &args(&[
                "update",
                "26-1393",
                "--state",
                "waiting",
                "--clear-recurrence",
                "--clear-autostart",
                "--clear-due",
            ]),
            false,
        )
        .expect("parse");
        let Action::Call {
            tool, arguments, ..
        } = action
        else {
            panic!("expected Call");
        };
        assert_eq!(tool, "update_task");
        assert_eq!(arguments["slug"], "26-1393");
        assert_eq!(arguments["state"], "waiting");
        assert_eq!(arguments["due"], "");
        assert_eq!(arguments["recurrence"], Json::Null);
        assert_eq!(arguments["autostart"], Json::Null);
    }

    #[test]
    fn artifact_publish_should_accept_file_and_metadata() {
        let action = parse(
            &args(&[
                "artifact",
                "publish",
                "26-1393",
                "--title",
                "Mockup",
                "--file",
                "/tmp/mockup.html",
                "--slug",
                "mockup",
            ]),
            false,
        )
        .expect("parse");
        let Action::Call {
            tool, arguments, ..
        } = action
        else {
            panic!("expected Call");
        };
        assert_eq!(tool, "publish_artifact");
        assert_eq!(arguments["task_id"], "26-1393");
        assert_eq!(arguments["title"], "Mockup");
        assert_eq!(arguments["file_path"], "/tmp/mockup.html");
        assert_eq!(arguments["slug"], "mockup");
    }

    #[test]
    fn assistant_help_should_include_fleet_commands_only_when_assistant() {
        let normal = top_help(false);
        let assistant = top_help(true);
        assert!(normal.contains("start-agent"));
        assert!(!normal.contains("start-session"));
        assert!(assistant.contains("start-session"));
        assert!(assistant.contains("setup-project"));
    }

    #[test]
    fn unknown_flag_should_error() {
        assert!(parse(&args(&["tasks", "--bogus"]), false).is_err());
    }

    #[test]
    fn ensure_symlink_should_create_and_never_overwrite_regular_file() {
        let dir = std::env::temp_dir().join(format!("tui-do-cli-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let link = dir.join("tui-do");
        ensure_symlink(Path::new("tui-do-core"), &link).expect("link");
        assert_eq!(
            std::fs::read_link(&link).expect("read"),
            Path::new("tui-do-core")
        );
        // Updating symlink target replaces the symlink
        ensure_symlink(Path::new("/other/tui-do-core"), &link).expect("relink");
        assert_eq!(
            std::fs::read_link(&link).expect("read"),
            Path::new("/other/tui-do-core")
        );
        // A regular file is left untouched
        let regular = dir.join("keep");
        std::fs::write(&regular, "mine").expect("write");
        ensure_symlink(Path::new("tui-do-core"), &regular).expect("leave regular");
        assert_eq!(std::fs::read_to_string(&regular).expect("read"), "mine");
        let _ = std::fs::remove_dir_all(dir);
    }
}
