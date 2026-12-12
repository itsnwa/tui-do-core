//! Voice: talking to TUI-DO from the phone, in CarPlay or through Siri,
//! with the home core's OpenAI key (the one dictation uses).
//!
//! A conversation is spoken with OpenAI's Realtime model. The core mints a
//! short-lived client secret for it, with the instructions and the tools in
//! it, and the phone connects to OpenAI with that, so the key never leaves
//! the core. The model's tool calls come back through the phone to
//! `POST /v0/voice/tool`, which runs them here: the MCP tools agents get, a
//! few of the Assistant's, an agenda, and `ask_assistant`, which hands a
//! bigger job to the Assistant.
//!
//! Siri asks in text: `POST /v0/voice/ask` runs the same tools in a
//! Responses API loop here and answers with what to say.

use std::time::Duration;

use anyhow::{Context as _, bail};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};

use crate::apns::quoted;
use crate::dictation::{curl, reason};
use crate::mcp::tools;
use crate::workspace::projects::Project;
use crate::workspace::schedule::Zone;
use crate::workspace::tasks::Task;

/// OpenAI's speech-to-speech model, which reasons and calls tools while
/// the conversation goes on.
pub const REALTIME_MODEL: &str = "gpt-realtime-2";
/// The voice it speaks in.
const VOICE: &str = "marin";
/// How long a minted secret can be used to open a conversation.
const SECRET_SECONDS: u64 = 600;
/// The model Siri's questions go to.
const ASK_MODEL: &str = "gpt-6-luna";
/// Most tool rounds for one of Siri's questions.
const ASK_ROUNDS: usize = 6;
/// Most tasks a tool's answer lists.
const LISTED_TASKS: usize = 60;
/// Longest text in a tool's answer, from its start; the rest is cut.
const LONGEST_TEXT: usize = 4000;
/// Days ahead the agenda's upcoming tasks reach.
const UPCOMING_DAYS: i64 = 7;
/// Most tasks in each part of the agenda in the instructions.
const AGENDA_IN_INSTRUCTIONS: usize = 12;

/// The MCP tools the voice model gets, as agents have them.
const WORKSPACE_TOOLS: [&str; 6] = [
    "list_tasks",
    "get_task",
    "create_task",
    "update_task",
    "complete_task",
    "list_projects",
];
/// The Assistant's tools it gets.
const ASSISTANT_TOOLS: [&str; 3] = ["list_sessions", "read_session", "start_agent"];

/// The tools a question asked from a locked phone gets: reading, and
/// adding a task (as Siri's Add a Task does), but nothing that changes or
/// starts anything, since whoever holds the phone can ask.
const LOCKED_TOOLS: [&str; 7] = [
    "agenda",
    "list_tasks",
    "get_task",
    "list_projects",
    "list_sessions",
    "read_session",
    "create_task",
];

/// Whether a question from a locked phone may run a tool.
pub fn allowed_when_locked(name: &str) -> bool {
    LOCKED_TOOLS.contains(&name)
}

/// Where a tool runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Tool {
    /// One of the MCP tools, on the workspace.
    Workspace,
    /// One of the Assistant's, on the home.
    Assistant,
    Agenda,
    AskAssistant,
}

/// Which tool a name is, if the voice model has it.
pub fn tool(name: &str) -> Option<Tool> {
    match name {
        "agenda" => Some(Tool::Agenda),
        "ask_assistant" => Some(Tool::AskAssistant),
        n if WORKSPACE_TOOLS.contains(&n) => Some(Tool::Workspace),
        n if ASSISTANT_TOOLS.contains(&n) => Some(Tool::Assistant),
        _ => None,
    }
}

/// What to tell the voice model about a tool instead of what agents are told.
fn spoken_description(name: &str) -> Option<&'static str> {
    Some(match name {
        "complete_task" => {
            "Mark a task done (a recurring one moves to its next date). Say which task first and only do it once the user has said yes. The summary is optional; leave it out unless the user gave one."
        }
        "start_agent" => {
            "Start a coding agent on a task, on the machine with the project's folder. Say which task and only start it once the user has said yes."
        }
        "list_tasks" => {
            "List tasks, optionally by project slug, state or exact due date (YYYY-MM-DD). Completed tasks are left out unless you filter by state or date. For what's due today, overdue or coming up, use agenda instead."
        }
        _ => return None,
    })
}

/// The tools a question from a locked phone gets, as OpenAI function tools.
pub fn locked_definitions() -> Vec<Value> {
    definitions()
        .into_iter()
        .filter(|d| d["name"].as_str().is_some_and(allowed_when_locked))
        .collect()
}

/// The tools, as OpenAI function tools.
pub fn definitions() -> Vec<Value> {
    let from_mcp = tools::definitions()
        .into_iter()
        .filter(|t| WORKSPACE_TOOLS.contains(&t.name.as_ref()))
        .chain(
            tools::assistant_definitions()
                .into_iter()
                .filter(|t| ASSISTANT_TOOLS.contains(&t.name.as_ref())),
        )
        .map(|t| {
            let description = spoken_description(&t.name)
                .map(str::to_string)
                .or_else(|| t.description.as_deref().map(str::to_string))
                .unwrap_or_default();
            json!({
                "type": "function",
                "name": t.name,
                "description": description,
                "parameters": Value::Object((*t.input_schema).clone()),
            })
        });
    let own = [
        json!({
            "type": "function",
            "name": "agenda",
            "description": "The user's open tasks that matter now: overdue, due today, in progress, and coming up in the next week.",
            "parameters": { "type": "object", "properties": {}, "required": [] },
        }),
        json!({
            "type": "function",
            "name": "ask_assistant",
            "description": "Hand a job to the TUI-DO Assistant, a Claude Code agent on the home machine that can do what you can't: set up projects, start sessions on other machines, look into code, and longer multi-step work. It works on it in the background; its answer shows up in the TUI-DO app, and read_session with session \"tui-do.assistant\" reads it later.",
            "parameters": {
                "type": "object",
                "properties": {
                    "request": { "type": "string", "description": "What the user wants, written out in full so it stands on its own" },
                },
                "required": ["request"],
            },
        }),
    ];
    from_mcp.chain(own).collect()
}

/// A task as a tool's answer gives it: what's worth saying about it.
fn brief(task: &Task) -> Value {
    let mut out = json!({
        "id": task.id,
        "slug": task.slug,
        "title": task.title,
        "state": task.state,
    });
    if !task.project.is_empty() {
        out["project"] = json!(task.project);
    }
    if let Some(due) = &task.due {
        out["due"] = json!(due);
    }
    if let Some(at) = &task.at {
        out["at"] = json!(at);
    }
    if let Some(recurrence) = &task.recurrence {
        out["recurrence"] = json!(recurrence);
    }
    out
}

/// The open tasks that matter on `today`: overdue, due today, in progress
/// and coming up, each by date.
pub fn agenda(tasks: &[Task], today: &str) -> Value {
    let soon = NaiveDate::parse_from_str(today, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.checked_add_signed(chrono::Duration::days(UPCOMING_DAYS)))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| today.to_string());
    let mut open: Vec<&Task> = tasks.iter().filter(|t| t.state != "completed").collect();
    open.sort_by(|a, b| (&a.due, &a.at).cmp(&(&b.due, &b.at)));
    let due = |keep: &dyn Fn(&str) -> bool| -> Vec<Value> {
        open.iter()
            .filter(|t| t.due.as_deref().is_some_and(keep))
            .map(|t| brief(t))
            .collect()
    };
    json!({
        "today": today,
        "overdue": due(&|d| d < today),
        "dueToday": due(&|d| d == today),
        "inProgress": open.iter().filter(|t| t.state == "in-progress").map(|t| brief(t)).collect::<Vec<_>>(),
        "upcoming": due(&|d| d > today && d <= soon.as_str()),
    })
}

/// A tool's answer made fit to send back to the model: tasks briefly, and
/// long texts (plans, descriptions) cut.
pub fn trimmed(name: &str, value: Value) -> Value {
    if name == "list_tasks"
        && let Ok(tasks) = serde_json::from_value::<Vec<Task>>(value.clone())
    {
        let count = tasks.len();
        let listed: Vec<Value> = tasks.iter().take(LISTED_TASKS).map(brief).collect();
        return if count > LISTED_TASKS {
            json!({ "tasks": listed, "more": count - LISTED_TASKS })
        } else {
            json!({ "tasks": listed })
        };
    }
    cut(value)
}

fn cut(value: Value) -> Value {
    match value {
        Value::String(s) if s.chars().count() > LONGEST_TEXT => {
            let mut s: String = s.chars().take(LONGEST_TEXT).collect();
            s.push_str(" […]");
            Value::String(s)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(cut).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, cut(v))).collect()),
        other => other,
    }
}

/// What the model knows when a conversation starts.
pub struct Context {
    pub home: String,
    pub zone: Zone,
    pub tz: Option<String>,
    pub now: DateTime<Utc>,
    pub projects: Vec<Project>,
    pub tasks: Vec<Task>,
    /// A task the user opened the conversation from.
    pub about: Option<Task>,
}

/// How a conversation goes: spoken in the car, or Siri's one answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Spoken,
    Siri,
}

fn agenda_lines(label: &str, tasks: &[Value]) -> String {
    if tasks.is_empty() {
        return format!("{label}: none\n");
    }
    let mut out = format!("{label}:\n");
    for t in tasks.iter().take(AGENDA_IN_INSTRUCTIONS) {
        let mut line = format!(
            "- {} {}",
            t["id"].as_str().unwrap_or(""),
            t["title"].as_str().unwrap_or("")
        );
        if let Some(p) = t["project"].as_str() {
            line += &format!(" [{p}]");
        }
        if let Some(d) = t["due"].as_str() {
            line += &format!(" due {d}");
        }
        if let Some(a) = t["at"].as_str() {
            line += &format!(" {a}");
        }
        out += &line;
        out.push('\n');
    }
    if tasks.len() > AGENDA_IN_INSTRUCTIONS {
        out += &format!("- and {} more\n", tasks.len() - AGENDA_IN_INSTRUCTIONS);
    }
    out
}

/// The model's instructions: who it's for, how to talk, and what's on now.
pub fn instructions(context: &Context, mode: Mode) -> String {
    let slot = context.zone.slot(context.now);
    let today = slot.due.clone();
    let weekday = NaiveDate::parse_from_str(&today, "%Y-%m-%d")
        .map(|d| d.format("%A").to_string())
        .unwrap_or_default();
    let time = slot.at.clone().unwrap_or_default();
    let zone = context
        .tz
        .clone()
        .unwrap_or_else(|| "the home machine's".into());
    let how = match mode {
        Mode::Spoken => {
            "The user is talking to you out loud, often while driving, through CarPlay or the TUI-DO app. Everything you say is spoken: keep it short and natural, one to three sentences, with no lists, markdown, links, slugs or symbols. Say a task by its title, and its number only when it helps tell tasks apart (\"task 1352\"). Read out at most five tasks at a time and offer the rest. If you didn't catch something, ask. Don't read out tool results verbatim; summarize."
        }
        Mode::Siri => {
            "The user asked through Siri, which speaks your answer and shows it in a small panel. Answer in one to three short sentences of plain text, with no lists, markdown, links or slugs. Say a task by its title. If the question needs a back-and-forth, answer what you can and suggest opening TUI-DO."
        }
    };
    let agenda = agenda(&context.tasks, &today);
    let as_list = |key: &str| agenda[key].as_array().cloned().unwrap_or_default();
    let projects = context
        .projects
        .iter()
        .filter(|p| !p.archived)
        .map(|p| format!("- {} ({})", p.title, p.slug))
        .collect::<Vec<_>>()
        .join("\n");
    let about = context
        .about
        .as_ref()
        .map(|t| {
            format!(
                "\n## The task the user opened this from\n\n{} {} [{}], {}. Start from this task; \"this\" and \"it\" mean it.\n",
                t.id, t.title, t.project, t.state
            )
        })
        .unwrap_or_default();
    format!(
        "# TUI-DO voice

You're TUI-DO's voice assistant. TUI-DO is the user's own system for projects and tasks, where coding agents (Claude Code, Codex) work on tasks on the user's machines. You help the user keep track of it: what's due, what's in progress, what the agents are doing, and adding or changing tasks.

{how}

## Doing things

- Look things up with the tools rather than guessing. agenda covers today, overdue, in progress and the coming week.
- Add tasks with create_task: a short title, plus the project and due date when the user says them. Dates are YYYY-MM-DD; today is {today}.
- Before marking a task done, starting an agent or deleting anything, say what you're about to do and wait for a yes.
- Some jobs are bigger than your tools: setting up a project, work on another machine, looking into code or anything with many steps. Hand those to the Assistant with ask_assistant, and tell the user it's on it and its answer will be in the TUI-DO app.
- Tasks have IDs like 26-1352; the user says them as \"task 1352\". Pass \"1352\" and it's read as this year's.

## Now

It's {weekday} {today}, {time}, in {zone}. The TUI-DO home is {home}.

{overdue}{due_today}{in_progress}{upcoming}
## Projects

{projects}
{about}",
        home = context.home,
        overdue = agenda_lines("Overdue", &as_list("overdue")),
        due_today = agenda_lines("Due today", &as_list("dueToday")),
        in_progress = agenda_lines("In progress", &as_list("inProgress")),
        upcoming = agenda_lines("Coming up this week", &as_list("upcoming")),
    )
}

/// The Realtime session a conversation opens with.
pub fn realtime_session(instructions: String, language: Option<&str>) -> Value {
    let mut transcription = json!({ "model": "gpt-transcribe" });
    if let Some(language) = language.filter(|l| l.len() == 2) {
        transcription["language"] = json!(language);
    }
    json!({
        "type": "realtime",
        "model": REALTIME_MODEL,
        "instructions": instructions,
        "output_modalities": ["audio"],
        "reasoning": { "effort": "low" },
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": 24000 },
                "noise_reduction": { "type": "far_field" },
                "transcription": transcription,
                "turn_detection": {
                    "type": "semantic_vad",
                    "eagerness": "auto",
                    "create_response": true,
                    "interrupt_response": true,
                },
            },
            "output": {
                "format": { "type": "audio/pcm", "rate": 24000 },
                "voice": VOICE,
            },
        },
        "tools": definitions(),
        "tool_choice": "auto",
    })
}

/// A client secret the phone opens the conversation with.
pub struct Secret {
    pub value: String,
    pub expires_at: i64,
}

/// Mint a client secret for `session`.
pub async fn mint(key: &str, session: Value) -> anyhow::Result<Secret> {
    let body = json!({
        "expires_after": { "anchor": "created_at", "seconds": SECRET_SECONDS },
        "session": session,
    });
    let (status, body) = post(
        key,
        "https://api.openai.com/v1/realtime/client_secrets",
        &body,
        15,
    )
    .await
    .context("couldn't reach OpenAI")?;
    if status != 200 {
        bail!(
            "OpenAI didn't open a conversation ({status}): {}",
            reason(&body)
        );
    }
    let reply: Value = serde_json::from_str(&body).context("OpenAI's answer")?;
    let Some(value) = reply["value"].as_str() else {
        bail!("OpenAI's answer had no secret");
    };
    Ok(Secret {
        value: value.to_string(),
        expires_at: reply["expires_at"].as_i64().unwrap_or_default(),
    })
}

async fn post(key: &str, url: &str, body: &Value, seconds: u64) -> anyhow::Result<(u16, String)> {
    let config = [
        format!("url = {}", quoted(url)),
        format!(
            "header = {}",
            quoted(&format!("authorization: Bearer {key}"))
        ),
        format!("header = {}", quoted("content-type: application/json")),
        format!("data-binary = {}", quoted(&body.to_string())),
    ];
    curl(&config, Duration::from_secs(seconds)).await
}

/// A function call the model made: its id, the tool and its arguments.
#[derive(Debug, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Map<String, Value>,
}

/// The function calls in a Responses API answer.
pub fn calls(reply: &Value) -> Vec<Call> {
    reply["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "function_call")
        .map(|item| Call {
            id: item["call_id"].as_str().unwrap_or_default().to_string(),
            name: item["name"].as_str().unwrap_or_default().to_string(),
            arguments: item["arguments"]
                .as_str()
                .and_then(|a| serde_json::from_str(a).ok())
                .unwrap_or_default(),
        })
        .collect()
}

/// The text in a Responses API answer.
pub fn text(reply: &Value) -> String {
    reply["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "output_text")
        .filter_map(|part| part["text"].as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Siri's answer, and the response to continue from for a follow-up.
pub struct Answer {
    pub text: String,
    pub response_id: String,
}

/// Answer one of Siri's questions: the Responses API with the tools, each
/// call run by `run`, until it answers in words.
pub async fn ask<F, Fut>(
    key: &str,
    instructions: String,
    question: &str,
    previous: Option<&str>,
    tools: Vec<Value>,
    run: F,
) -> anyhow::Result<Answer>
where
    F: Fn(Call) -> Fut,
    Fut: std::future::Future<Output = Value>,
{
    let mut input = json!(question);
    let mut previous = previous.map(str::to_string);
    for _ in 0..ASK_ROUNDS {
        let mut body = json!({
            "model": ASK_MODEL,
            "reasoning": { "effort": "low" },
            "instructions": instructions,
            "input": input,
            "tools": tools,
            "max_output_tokens": 2048,
            "store": true,
            "service_tier": "priority",
        });
        if let Some(previous) = &previous {
            body["previous_response_id"] = json!(previous);
        }
        let (status, reply) = post(key, "https://api.openai.com/v1/responses", &body, 30)
            .await
            .context("couldn't reach OpenAI")?;
        if status != 200 {
            bail!("OpenAI didn't answer ({status}): {}", reason(&reply));
        }
        let reply: Value = serde_json::from_str(&reply).context("OpenAI's answer")?;
        let id = reply["id"].as_str().unwrap_or_default().to_string();
        let calls = calls(&reply);
        if calls.is_empty() {
            return Ok(Answer {
                text: text(&reply),
                response_id: id,
            });
        }
        let mut outputs = Vec::new();
        for call in calls {
            let call_id = call.id.clone();
            let output = run(call).await;
            outputs.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output.to_string(),
            }));
        }
        input = Value::Array(outputs);
        previous = Some(id);
    }
    bail!("it took too many steps to answer")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, state: &str, due: Option<&str>) -> Task {
        Task {
            slug: format!("{id}-t"),
            id: id.into(),
            title: format!("Task {id}"),
            state: state.into(),
            project: "tui-do".into(),
            due: due.map(str::to_string),
            ..Task::default()
        }
    }

    #[test]
    fn every_tool_should_be_defined_once_and_runnable() {
        let defs = definitions();
        let names: Vec<&str> = defs.iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(
            names.len(),
            WORKSPACE_TOOLS.len() + ASSISTANT_TOOLS.len() + 2
        );
        for name in &names {
            assert!(tool(name).is_some(), "{name} has no runner");
        }
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        for d in &defs {
            assert_eq!(d["type"], "function");
            assert_eq!(d["parameters"]["type"], "object");
        }
    }

    #[test]
    fn tools_the_voice_model_doesnt_have_should_not_run() {
        assert_eq!(tool("delete_task"), None);
        assert_eq!(tool("set_up_project"), None);
        assert_eq!(tool("publish_artifact"), None);
        assert_eq!(tool("start_agent"), Some(Tool::Assistant));
        assert_eq!(tool("list_tasks"), Some(Tool::Workspace));
    }

    #[test]
    fn a_locked_phone_should_only_read_and_add_tasks() {
        let names: Vec<String> = locked_definitions()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names.len(), LOCKED_TOOLS.len());
        for name in [
            "start_agent",
            "complete_task",
            "update_task",
            "ask_assistant",
        ] {
            assert!(!allowed_when_locked(name), "{name}");
        }
    }

    #[test]
    fn the_agenda_should_split_open_tasks_by_when_theyre_due() {
        let tasks = vec![
            task("26-1", "not-started", Some("2026-12-10")),
            task("26-2", "not-started", Some("2026-12-12")),
            task("26-3", "in-progress", None),
            task("26-4", "not-started", Some("2026-12-15")),
            task("26-5", "not-started", Some("2027-01-30")),
            task("26-6", "completed", Some("2026-12-12")),
        ];
        let a = agenda(&tasks, "2026-12-12");
        let ids = |key: &str| -> Vec<String> {
            a[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids("overdue"), ["26-1"]);
        assert_eq!(ids("dueToday"), ["26-2"]);
        assert_eq!(ids("inProgress"), ["26-3"]);
        assert_eq!(ids("upcoming"), ["26-4"]);
    }

    #[test]
    fn listed_tasks_should_come_back_briefly_and_long_texts_cut() {
        let tasks =
            serde_json::to_value(vec![task("26-1", "not-started", Some("2026-12-12"))]).unwrap();
        let out = trimmed("list_tasks", tasks);
        assert_eq!(out["tasks"][0]["id"], "26-1");
        assert!(out["tasks"][0].get("created").is_none());

        let long = "x".repeat(LONGEST_TEXT + 10);
        let out = trimmed("get_task", json!({ "plan": long }));
        assert!(out["plan"].as_str().unwrap().ends_with("[…]"));
    }

    #[test]
    fn instructions_should_carry_the_date_agenda_and_projects() {
        let context = Context {
            home: "cube".into(),
            zone: Zone::of(Some("Europe/Oslo")),
            tz: Some("Europe/Oslo".into()),
            now: "2026-12-12T09:30:00Z".parse().unwrap(),
            projects: vec![Project {
                slug: "tui-do".into(),
                title: "TUI-DO".into(),
                muted: false,
                archived: false,
                created: String::new(),
                machine: String::new(),
                directory: String::new(),
                remote: String::new(),
                content: None,
            }],
            tasks: vec![task("26-2", "not-started", Some("2026-12-12"))],
            about: None,
        };
        let text = instructions(&context, Mode::Spoken);
        assert!(text.contains("Saturday 2026-12-12, 10:30, in Europe/Oslo"));
        assert!(text.contains("- 26-2 Task 26-2 [tui-do] due 2026-12-12"));
        assert!(text.contains("- TUI-DO (tui-do)"));
        assert!(text.contains("Overdue: none"));
    }

    #[test]
    fn calls_and_text_should_be_read_from_a_responses_answer() {
        let reply = json!({
            "output": [
                { "type": "function_call", "call_id": "call_1", "name": "agenda", "arguments": "{}" },
                { "type": "function_call", "call_id": "call_2", "name": "get_task", "arguments": "{\"identifier\":\"1352\"}" },
                { "type": "message", "content": [{ "type": "output_text", "text": " Two things today. " }] },
            ]
        });
        let calls = calls(&reply);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].name, "get_task");
        assert_eq!(calls[1].arguments["identifier"], "1352");
        assert_eq!(text(&reply), "Two things today.");
    }

    #[test]
    fn the_realtime_session_should_carry_the_tools_and_language() {
        let s = realtime_session("hi".into(), Some("nb"));
        assert_eq!(s["model"], REALTIME_MODEL);
        assert_eq!(s["audio"]["input"]["transcription"]["language"], "nb");
        assert_eq!(s["audio"]["output"]["format"]["rate"], 24000);
        assert!(s["tools"].as_array().unwrap().len() > 5);
    }
}
