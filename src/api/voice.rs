//! Voice (see `crate::voice`): `POST /v0/voice/session` opens a spoken
//! conversation, `POST /v0/voice/tool` runs a tool the model called in it,
//! and `POST /v0/voice/ask` answers a question from Siri. All on the home,
//! with its OpenAI key.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{AppState, error};
use crate::dictation;
use crate::mcp::{CallOutcome, ForwardedCall, run_call};
use crate::voice::{self, Call, Context, Mode, Tool};
use crate::workspace::schedule::{Zone, valid_tz};
use crate::workspace::tasks::TaskFilter;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v0/voice/session", post(session))
        .route("/v0/voice/tool", post(tool))
        .route("/v0/voice/ask", post(ask))
}

/// What a client says about where it is.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Opening {
    /// The client's IANA time zone.
    tz: Option<String>,
    /// The language it speaks, as a two-letter code.
    language: Option<String>,
    /// A task the conversation is about.
    task: Option<String>,
}

/// The home's OpenAI key, or the reason there's none to say to the user.
fn key(state: &AppState) -> Result<String, Box<Response>> {
    if let Some(home) = &state.config.get().home {
        return Err(Box::new(error(
            StatusCode::CONFLICT,
            &format!("Voice runs on the TUI-DO home, {}.", home.name),
        )));
    }
    dictation::load(&state.core_dir).openai.ok_or_else(|| {
        Box::new(error(
            StatusCode::CONFLICT,
            "TUI-DO needs an OpenAI key for voice. Add one in Settings, under Dictation.",
        ))
    })
}

fn context(state: &AppState, opening: &Opening) -> Context {
    let tz = opening.tz.clone().filter(|tz| valid_tz(tz));
    let workspace = state.workspace.current();
    let (projects, tasks, about) = workspace.map_or_else(Default::default, |ws| {
        let about = opening
            .task
            .as_deref()
            .and_then(|t| ws.get_task(t).ok())
            .map(|d| d.task);
        (
            ws.list_projects().unwrap_or_default(),
            ws.list_tasks(&TaskFilter::default()).unwrap_or_default(),
            about,
        )
    });
    Context {
        home: state.config.get().device_name.clone(),
        zone: Zone::of(tz.as_deref()),
        tz,
        now: chrono::Utc::now(),
        projects,
        tasks,
        about,
    }
}

/// A client secret to open a Realtime conversation with, set up with the
/// instructions and tools.
async fn session(State(state): State<AppState>, Json(opening): Json<Opening>) -> Response {
    let key = match key(&state) {
        Ok(key) => key,
        Err(response) => return *response,
    };
    let instructions = voice::instructions(&context(&state, &opening), Mode::Spoken);
    let session = voice::realtime_session(instructions, opening.language.as_deref());
    match voice::mint(&key, session).await {
        Ok(secret) => Json(json!({
            "secret": secret.value,
            "expiresAt": secret.expires_at,
            "model": voice::REALTIME_MODEL,
        }))
        .into_response(),
        Err(err) => {
            tracing::warn!(err = %format!("{err:#}"), "couldn't open a voice conversation");
            error(StatusCode::BAD_GATEWAY, &format!("{err:#}"))
        }
    }
}

#[derive(Deserialize)]
struct ToolCall {
    name: String,
    #[serde(default)]
    arguments: Map<String, Value>,
    /// The client's time zone, for the agenda's today.
    #[serde(default)]
    tz: Option<String>,
}

/// Run a tool the voice model called. Always 200: a failed call is an
/// `error` the model hears.
async fn tool(State(state): State<AppState>, Json(call): Json<ToolCall>) -> Response {
    if let Err(response) = key(&state) {
        return *response;
    }
    let output = run(&state, &call.name, call.arguments, call.tz.as_deref()).await;
    Json(output).into_response()
}

/// A tool's output for the model: its result, trimmed, or `{error}`.
async fn run(
    state: &AppState,
    name: &str,
    arguments: Map<String, Value>,
    tz: Option<&str>,
) -> Value {
    let outcome = match voice::tool(name) {
        None => CallOutcome::Error(format!("There's no tool called {name}.")),
        Some(Tool::Agenda) => agenda(state, tz),
        Some(Tool::AskAssistant) => {
            let request = arguments
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match super::assistant::ask(state, request).await {
                Ok(started) => CallOutcome::Result(json!({
                    "asked": true,
                    "started": started,
                    "note": "The Assistant is working on it; its answer will be in the TUI-DO app.",
                })),
                Err(err) => CallOutcome::Error(err),
            }
        }
        Some(Tool::Assistant) => super::assistant::call_tool(state, name, arguments).await,
        Some(Tool::Workspace) => {
            run_call(
                Arc::clone(&state.workspace),
                Arc::clone(&state.sessions),
                Arc::clone(&state.config),
                Some(Arc::clone(&state.handoffs)),
                ForwardedCall {
                    name: name.to_string(),
                    arguments,
                    session: None,
                    assistant: false,
                },
            )
            .await
        }
    };
    match outcome {
        CallOutcome::Result(value) => voice::trimmed(name, value),
        CallOutcome::Error(message) => json!({ "error": message }),
    }
}

fn agenda(state: &AppState, tz: Option<&str>) -> CallOutcome {
    let Some(ws) = state.workspace.current() else {
        return CallOutcome::Error("The workspace isn't set up yet.".into());
    };
    let zone = Zone::of(tz.filter(|tz| valid_tz(tz)));
    let today = zone.slot(chrono::Utc::now()).due;
    match ws.list_tasks(&TaskFilter::default()) {
        Ok(tasks) => CallOutcome::Result(voice::agenda(&tasks, &today)),
        Err(err) => CallOutcome::Error(err.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Question {
    text: String,
    /// The answer this one follows up on.
    #[serde(default)]
    previous: Option<String>,
    /// Asked from a locked phone: only the tools that read or add a task.
    #[serde(default)]
    locked: bool,
    #[serde(flatten)]
    opening: Opening,
}

/// Answer a question from Siri, with the tools, in a few sentences.
async fn ask(State(state): State<AppState>, Json(question): Json<Question>) -> Response {
    let key = match key(&state) {
        Ok(key) => key,
        Err(response) => return *response,
    };
    let text = question.text.trim();
    if text.is_empty() {
        return error(StatusCode::BAD_REQUEST, "There was no question.");
    }
    let instructions = voice::instructions(&context(&state, &question.opening), Mode::Siri);
    let tz = question.opening.tz.clone();
    let locked = question.locked;
    let tools = if locked {
        voice::locked_definitions()
    } else {
        voice::definitions()
    };
    let runner = |call: Call| {
        let state = state.clone();
        let tz = tz.clone();
        async move {
            if locked && !voice::allowed_when_locked(&call.name) {
                return json!({ "error": "That needs the phone unlocked; ask again once it is." });
            }
            run(&state, &call.name, call.arguments, tz.as_deref()).await
        }
    };
    let asked = voice::ask(
        &key,
        instructions,
        text,
        question.previous.as_deref(),
        tools,
        runner,
    );
    match asked.await {
        Ok(answer) => Json(json!({
            "answer": answer.text,
            "responseId": answer.response_id,
        }))
        .into_response(),
        Err(err) => {
            tracing::warn!(err = %format!("{err:#}"), "couldn't answer a question");
            error(StatusCode::BAD_GATEWAY, &format!("{err:#}"))
        }
    }
}
