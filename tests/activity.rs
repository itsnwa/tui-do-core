//! What a task shows, across two real cores: a home with the tasks, and a
//! machine in its fleet with the task's agent session.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

const BINARY: &str = env!("CARGO_BIN_EXE_tui-do-core");
const TOKEN: &str = "test-token";

struct Core {
    process: Child,
    root: PathBuf,
    address: String,
    client: reqwest::Client,
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        // Its sessions' holders outlive it
        let _ = Command::new("/usr/bin/pkill")
            .args(["-f", &format!("hold {}/", self.root.display())])
            .status();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Core {
    /// A core in a folder of its own, with these machines in its fleet.
    async fn start(devices: Value) -> Self {
        let name = uuid::Uuid::new_v4().simple().to_string();
        // Short: socket paths are limited to 104 bytes and TMPDIR can be long
        let root = PathBuf::from("/tmp").join(format!("tda-{}", &name[..8]));
        let core_dir = root.join(".tui-do/core");
        std::fs::create_dir_all(&core_dir).expect("creates the core folder");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("finds a free port")
            .port();
        std::fs::write(core_dir.join("token"), TOKEN).expect("writes the token");
        let fleet = json!({ "generation": 1, "devices": devices });
        std::fs::write(core_dir.join("fleet.json"), fleet.to_string()).expect("writes the fleet");
        // The login shell agents are started in: it shows what's typed, and
        // never runs it
        let shell = root.join("shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf '$ '\nexec cat\n").expect("writes the shell");
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755))
            .expect("makes the shell run");
        let process = Command::new(BINARY)
            .env("HOME", &root)
            .env("SHELL", &shell)
            .env("TUI_DO_CORE_DIR", &core_dir)
            .env("TUI_DO_CORE_ADDR", format!("127.0.0.1:{port}"))
            .env_remove("XPC_SERVICE_NAME")
            .env_remove("INVOCATION_ID")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("starts the core");
        let core = Self {
            process,
            root,
            address: format!("http://127.0.0.1:{port}"),
            client: reqwest::Client::new(),
        };
        assert!(
            eventually(async || core.request("GET", "/v0/device", None).await.is_ok()).await,
            "the core should start"
        );
        core
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.address))
            .bearer_auth(TOKEN);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let text = response.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("{path} answered {status}: {text}"));
        }
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> Value {
        self.request(method, path, Some(body))
            .await
            .expect("the request should work")
    }

    /// Wait for a task's activity to show this word, and return it.
    async fn shows(&self, task: &str, word: &str) -> Option<Value> {
        let mut activity = Value::Null;
        eventually(async || {
            let all = self.request("GET", "/v0/activity", None).await;
            activity = all.map(|all| all[task].clone()).unwrap_or_default();
            activity["state"] == word
        })
        .await
        .then_some(activity)
    }
}

/// Poll for up to fifteen seconds.
async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..150 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// What Claude's hooks say up to an open permission prompt; then it sits there.
const ASKS_PERMISSION: &str = r#"
hook() { printf '%s' "$1" | "$TUI_DO_CORE_EXE" hook; }
hook '{"hook_event_name":"UserPromptSubmit","session_id":"s1"}'
hook '{"hook_event_name":"PreToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"t1","tool_input":{"command":"make"}}'
hook '{"hook_event_name":"PermissionRequest","session_id":"s1","tool_name":"Bash","tool_input":{"command":"make"}}'
cat
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_task_should_show_what_its_agent_on_another_machine_needs() {
    let machine = Core::start(json!([])).await;
    let home = Core::start(json!([{
        "id": "machine",
        "name": "Machine",
        "address": machine.address,
        "token": TOKEN,
        "platform": "",
        "addedAt": "",
    }]))
    .await;
    let workspace = home.root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("creates the workspace");
    let path = json!({ "path": workspace.to_string_lossy() });
    home.call("PUT", "/v0/workspace", path).await;

    let task = home
        .call("POST", "/v0/tasks", json!({ "title": "Build it" }))
        .await;
    let slug = task["slug"].as_str().expect("a slug").to_string();
    let fresh = home.shows(&slug, "not-started").await.expect("not started");
    assert!(fresh.get("device").is_none());

    // Its agent starts on the machine and asks for a permission
    let started = json!({ "state": "in-progress", "device": "machine" });
    home.call("PATCH", &format!("/v0/tasks/{slug}"), started)
        .await;
    assert!(home.shows(&slug, "paused").await.is_some());
    let session =
        json!({ "id": slug, "argv": ["/bin/sh", "-c", ASKS_PERMISSION], "agent": "claude" });
    machine.call("POST", "/v0/sessions", session).await;

    let asks = home.shows(&slug, "needs-you").await.expect("needs you");
    assert_eq!(asks["device"], "machine");
    assert_eq!(asks["agent"], "claude");
    assert_eq!(asks["reachable"], true);
    assert_eq!(asks["status"]["state"], "blocked");
    assert_eq!(asks["status"]["detail"], "Allow Bash: make?");
    assert!(asks["seq"].as_u64() > fresh["seq"].as_u64());

    // The home lists the machine's session without asking the machine
    let sessions = home
        .request("GET", "/v0/fleet/sessions", None)
        .await
        .expect("sessions");
    let listed = sessions.as_array().expect("a list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["device"], "machine");
    assert_eq!(listed[0]["status"]["state"], "blocked");

    // The machine drops off: the task keeps what was last heard, marked so
    drop(machine);
    let lost = eventually(async || {
        let all = home.request("GET", "/v0/activity", None).await;
        all.is_ok_and(|all| all[&slug]["reachable"] == false)
    })
    .await;
    assert!(lost, "the machine going away wasn't noticed");
    let all = home
        .request("GET", "/v0/activity", None)
        .await
        .expect("activity");
    assert_eq!(all[&slug]["state"], "needs-you");
    let sessions = home
        .request("GET", "/v0/fleet/sessions", None)
        .await
        .expect("sessions");
    assert_eq!(sessions, json!([]));

    // Completing it is the last word
    let done = json!({ "state": "completed" });
    home.call("PATCH", &format!("/v0/tasks/{slug}"), done).await;
    assert!(home.shows(&slug, "done").await.is_some());
}

/// `tui-do` as the agent in a session runs it, its output in a file.
async fn tui_do(machine: &Core, session: &str, args: &str) -> String {
    let out = machine.root.join(format!("{}.out", uuid::Uuid::new_v4()));
    let typed = format!(
        "\"$TUI_DO_CORE_EXE\" cli {args} > {out}.part 2>&1; mv {out}.part {out}\n",
        out = out.display()
    );
    let input = format!("{}/v0/sessions/{session}/input", machine.address);
    let sent = machine.client.post(input).bearer_auth(TOKEN);
    let sent = sent.json(&json!({ "data": typed })).send().await;
    assert!(sent.is_ok_and(|res| res.status().is_success()));
    assert!(
        eventually(async || out.exists()).await,
        "no answer to {args}"
    );
    std::fs::read_to_string(out).expect("reads the output")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_should_start_another_task_in_that_tasks_own_session() {
    let machine = Core::start(json!([])).await;
    let home = Core::start(json!([{
        "id": "machine",
        "name": "Machine",
        "address": machine.address,
        "token": TOKEN,
        "mcpToken": "runner-token",
        "platform": "",
        "addedAt": "",
    }]))
    .await;
    let workspace = home.root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("creates the workspace");
    let path = json!({ "path": workspace.to_string_lossy() });
    home.call("PUT", "/v0/workspace", path).await;
    let link = json!({
        "address": home.address, "token": "runner-token", "id": "home", "name": "Home",
        "generation": 1,
    });
    let linked = machine
        .client
        .put(format!("{}/v0/fleet/home", machine.address))
        .bearer_auth(TOKEN)
        .json(&link)
        .send()
        .await
        .expect("links the home");
    assert!(linked.status().is_success(), "{}", linked.status());

    // A project on the machine, with two tasks; an agent is on the first
    let folder = machine.root.join("code");
    std::fs::create_dir_all(&folder).expect("creates the project's folder");
    let project = json!({
        "title": "Code", "directory": folder.to_string_lossy(), "machine": "machine",
    });
    home.call("POST", "/v0/projects", project).await;
    let mut tasks = Vec::new();
    for title in ["First", "Next"] {
        let new = json!({ "title": title, "project": "code" });
        tasks.push(home.call("POST", "/v0/tasks", new).await);
    }
    let text = |task: &Value, key: &str| task[key].as_str().expect("text").to_string();
    let (first, next) = (text(&tasks[0], "slug"), text(&tasks[1], "slug"));
    let (first_id, next_id) = (text(&tasks[0], "id"), text(&tasks[1], "id"));
    let session = json!({ "id": first, "argv": ["/bin/sh"], "agent": "codex" });
    machine.call("POST", "/v0/sessions", session).await;

    // Started the usual way, the next task is left alone
    let refused = tui_do(&machine, &first, &format!("start {next_id}")).await;
    assert!(refused.contains("OTHER_TASKS_TERMINAL"), "{refused}");
    assert!(
        refused.contains(&format!("start-agent {next_id}")),
        "{refused}"
    );
    assert!(home.shows(&next, "not-started").await.is_some());

    // Its own agent gets it, the same kind, in the project's folder
    let started = tui_do(&machine, &first, &format!("start-agent {next_id}")).await;
    assert!(
        started.starts_with(&format!("Started codex on {next_id} — Next")),
        "{started}"
    );
    let typed = eventually(async || {
        let path = format!("/v0/sessions/{next}/snapshot");
        let screen = machine.request("GET", &path, None).await;
        screen.is_ok_and(|s| {
            let data = s["data"].as_str().unwrap_or_default().replace("\r\n", "");
            data.contains("codex") && data.contains("Start working on task")
        })
    })
    .await;
    assert!(typed, "the agent's command wasn't typed");
    let task = home
        .request("GET", &format!("/v0/tasks/{next}"), None)
        .await;
    assert_eq!(task.expect("the task")["state"], "in-progress");

    // Once is enough, and its own task has this terminal already
    let again = tui_do(&machine, &first, &format!("start-agent {next_id}")).await;
    assert!(again.contains("already has a running terminal"), "{again}");
    let own = tui_do(&machine, &first, &format!("start-agent {first_id}")).await;
    assert!(own.contains("already that task's"), "{own}");

    // The user can still have it here
    let here = tui_do(&machine, &first, &format!("start {next_id} --here")).await;
    assert!(
        here.starts_with(&format!("Task {next_id} [in-progress]")),
        "{here}"
    );
}
