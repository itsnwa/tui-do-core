//! Sets up the coding agents installed on this machine (Claude Code, Codex,
//! Antigravity) to use the `tui-do` CLI: ensures the `tui-do` symlink is on
//! `$PATH`, writes the workflow instructions into each agent's global
//! instructions file, configures CLI permissions / sandbox rules, and removes
//! any legacy `tui-do` MCP server registration. Codex and Antigravity also get
//! the hooks their sessions report their status with.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};

/// Prefix shared by both the current heading (`## TUI-DO Task Workflow`) and
/// the legacy heading (`## TUI-DO Task Workflow (MCP Server)`), so updating
/// replaces either in place.
const MARKER: &str = "## TUI-DO Task Workflow";

const CLAUDE_CLI_PERMISSION: &str = "Bash(tui-do:*)";
const LEGACY_CLAUDE_MCP_PERMISSION: &str = "mcp__tui-do__*";
const CLAUDE_SANDBOX_EXCLUDED: &str = "tui-do";

const GEMINI_CLI_PERMISSIONS: [&str; 2] = ["command(tui-do)", "unsandboxed(tui-do)"];
const LEGACY_GEMINI_MCP_PERMISSION: &str = "mcp(tui-do/*)";

/// Codex execpolicy rule file managed by TUI-DO (`~/.codex/rules/tui-do.rules`).
const CODEX_RULES_FILE: &str = "tui-do.rules";
const CODEX_RULES_CONTENT: &str = "\
# Managed by TUI-DO — allows coding agents to run the tui-do CLI without prompting.
prefix_rule(
    pattern = [\"tui-do\"],
    decision = \"allow\",
    justification = \"TUI-DO CLI talks to the local tui-do-core daemon\",
)
";

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Setup {
    pub claude: bool,
    pub codex: bool,
    pub gemini: bool,
    /// Codex's hook was added or changed: Codex asks the user to review it
    /// (`/hooks`) before it runs it.
    pub codex_hook_to_review: bool,
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// Where agents' own installers and Homebrew put their commands. macOS runs
/// the core through a login shell that isn't interactive, so it misses a
/// folder added to PATH in `~/.zshrc`, as Claude Code's installer has the
/// user do.
fn install_dirs(home: &Path) -> [PathBuf; 3] {
    [
        home.join(".local/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
    ]
}

/// `path` with the `dirs` it lacks added at the end, so what the user's own
/// PATH finds comes first.
fn path_with(path: &OsStr, dirs: &[PathBuf]) -> Option<OsString> {
    // An empty PATH would split into one empty entry, the current folder
    let mut entries: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|entry| !entry.as_os_str().is_empty())
        .collect();
    for dir in dirs {
        if !entries.contains(dir) {
            entries.push(dir.clone());
        }
    }
    std::env::join_paths(entries).ok()
}

/// Add the folders agents are installed in to this process's PATH, so the
/// core finds the same agents as the user's terminal.
///
/// # Safety
///
/// It changes the environment: no other thread may be running yet.
pub unsafe fn extend_path() {
    let Ok(home) = home() else {
        return;
    };
    let current = std::env::var_os("PATH").unwrap_or_default();
    if let Some(path) = path_with(&current, &install_dirs(&home)) {
        // SAFETY: the caller has no other thread running
        unsafe { std::env::set_var("PATH", path) };
    }
}

fn installed(cli: &str) -> bool {
    Command::new(cli)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_best_effort(cli: &str, args: &[&str]) {
    let _ = Command::new(cli).args(args).output();
}

/// Put `section` (which starts with [`MARKER`]) into a markdown file,
/// replacing an earlier version (including the legacy MCP Server heading).
pub fn write_section(path: &Path, section: &str) -> anyhow::Result<()> {
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let section = section.trim_end();
    let updated = match current.find(MARKER) {
        Some(start) => {
            let body = start + MARKER.len();
            let end = current[body..]
                .find("\n## ")
                .map_or(current.len(), |i| body + i);
            format!("{}{section}\n{}", &current[..start], &current[end..])
        }
        None if current.trim().is_empty() => format!("{section}\n"),
        None => format!("{}\n\n{section}\n", current.trim_end()),
    };
    if updated != current {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, updated)?;
    }
    Ok(())
}

/// Update `permissions.allow` (adding `add`, removing `remove`) and optionally
/// `sandbox.excludedCommands` in an agent's JSON settings file.
fn update_json_settings(
    settings: &Path,
    add: &[&str],
    remove: &[&str],
    exclude_sandbox: Option<&str>,
) -> anyhow::Result<()> {
    let mut json: Value = match std::fs::read_to_string(settings) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} isn't valid JSON", settings.display()))?,
        _ => json!({}),
    };
    let object = json
        .as_object_mut()
        .context("settings aren't a JSON object")?;
    let mut changed = false;

    let permissions = object.entry("permissions").or_insert_with(|| json!({}));
    let allow = permissions
        .as_object_mut()
        .context("permissions isn't an object")?
        .entry("allow")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("permissions.allow isn't a list")?;
    let before_len = allow.len();
    allow.retain(|v| !v.as_str().is_some_and(|s| remove.contains(&s)));
    if allow.len() != before_len {
        changed = true;
    }
    for entry in add {
        if !allow.iter().any(|v| v == *entry) {
            allow.push((*entry).into());
            changed = true;
        }
    }

    if let Some(cmd) = exclude_sandbox {
        let sandbox = object.entry("sandbox").or_insert_with(|| json!({}));
        if let Some(sandbox_obj) = sandbox.as_object_mut() {
            let excluded = sandbox_obj
                .entry("excludedCommands")
                .or_insert_with(|| json!([]));
            if let Some(list) = excluded.as_array_mut()
                && !list.iter().any(|v| v == cmd)
            {
                list.push(cmd.into());
                changed = true;
            }
        }
    }

    if changed {
        if let Some(dir) = settings.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(settings, serde_json::to_string_pretty(&json)? + "\n")?;
    }
    Ok(())
}

/// Write TUI-DO's execpolicy rule into `<codex_home>/rules/tui-do.rules`.
fn write_codex_rules(codex_home: &Path) -> anyhow::Result<()> {
    let path = codex_home.join("rules").join(CODEX_RULES_FILE);
    if std::fs::read_to_string(&path).ok().as_deref() == Some(CODEX_RULES_CONTENT) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, CODEX_RULES_CONTENT)?;
    Ok(())
}

/// Set up every agent installed here. `instructions` is the workflow section.
pub fn setup(instructions: &str, core_dir: &Path) -> anyhow::Result<Setup> {
    let exe = crate::update::own_path(core_dir)?;
    crate::cli::ensure_symlinks(&exe);
    let home = home()?;
    let mut done = Setup::default();
    if installed("claude") {
        // Remove legacy MCP server registration so Claude doesn't load 24 tool schemas
        run_best_effort("claude", &["mcp", "remove", "--scope", "user", "tui-do"]);
        write_section(&home.join(".claude/CLAUDE.md"), instructions)?;
        update_json_settings(
            &home.join(".claude/settings.json"),
            &[CLAUDE_CLI_PERMISSION],
            &[LEGACY_CLAUDE_MCP_PERMISSION],
            Some(CLAUDE_SANDBOX_EXCLUDED),
        )?;
        done.claude = true;
    }
    if installed("codex") {
        run_best_effort("codex", &["mcp", "remove", "tui-do"]);
        let codex_home = crate::hooks::codex_home().unwrap_or_else(|| home.join(".codex"));
        write_section(&codex_home.join("AGENTS.md"), instructions)?;
        write_codex_rules(&codex_home)?;
        done.codex = true;
        done.codex_hook_to_review = install_codex_hook(&exe);
    }
    if installed("agy") {
        run_best_effort("agy", &["mcp", "remove", "tui-do"]);
        write_section(&home.join(".gemini/GEMINI.md"), instructions)?;
        update_json_settings(
            &home.join(".gemini/antigravity-cli/settings.json"),
            &GEMINI_CLI_PERMISSIONS,
            &[LEGACY_GEMINI_MCP_PERMISSION],
            None,
        )?;
        install_gemini_hook(&exe);
        done.gemini = true;
    }
    tracing::info!(
        claude = done.claude,
        codex = done.codex,
        gemini = done.gemini,
        "agents set up for TUI-DO"
    );
    Ok(done)
}

/// Put the hook Antigravity sessions report with into `~/.gemini/config/hooks.json`.
pub fn install_gemini_hook(exe: &Path) -> bool {
    let Some(dir) = crate::hooks::gemini_config_dir() else {
        return false;
    };
    match crate::hooks::install_gemini(&dir.join("hooks.json"), exe) {
        Ok(changed) => changed,
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "couldn't add TUI-DO's hook to Antigravity");
            false
        }
    }
}

/// Put the hook Codex sessions report with into Codex's own `hooks.json`.
/// True if it's new or changed there. A file that can't be changed is left
/// as it is: Codex then reports the end of each turn only, as before.
pub fn install_codex_hook(exe: &Path) -> bool {
    let Some(codex) = crate::hooks::codex_home() else {
        return false;
    };
    match crate::hooks::install_codex(&codex.join("hooks.json"), exe) {
        Ok(changed) => {
            if changed {
                tracing::info!(
                    "Codex's hooks.json has TUI-DO's hook; review it in Codex with /hooks"
                );
            }
            changed
        }
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "couldn't add TUI-DO's hook to Codex");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_with_should_add_only_missing_folders_after_the_users_own() {
        let dirs = install_dirs(Path::new("/Users/me"));
        assert_eq!(
            path_with(OsStr::new("/opt/homebrew/bin:/usr/bin"), &dirs),
            Some("/opt/homebrew/bin:/usr/bin:/Users/me/.local/bin:/usr/local/bin".into())
        );
        assert_eq!(
            path_with(OsStr::new(""), &dirs),
            Some("/Users/me/.local/bin:/opt/homebrew/bin:/usr/local/bin".into())
        );
    }

    #[test]
    fn write_section_should_replace_only_its_own_section() {
        let path = std::env::temp_dir().join(format!("tui-do-agents-{}.md", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            format!("# Mine\n\nkeep\n\n{MARKER} (MCP Server)\n\nold\n\n## After\n\nalso keep\n"),
        )
        .expect("write");
        write_section(&path, &format!("{MARKER}\n\nnew")).expect("section");
        let text = std::fs::read_to_string(&path).expect("read");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            text,
            format!("# Mine\n\nkeep\n\n{MARKER}\n\nnew\n\n## After\n\nalso keep\n")
        );
    }

    #[test]
    fn update_json_settings_should_replace_mcp_with_cli_and_sandbox_exclusion() {
        let path =
            std::env::temp_dir().join(format!("tui-do-settings-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"permissions":{"allow":["Read(/tmp/**)","mcp__tui-do__*"]}}"#,
        )
        .expect("write");
        update_json_settings(
            &path,
            &[CLAUDE_CLI_PERMISSION],
            &[LEGACY_CLAUDE_MCP_PERMISSION],
            Some(CLAUDE_SANDBOX_EXCLUDED),
        )
        .expect("update");
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            parsed["permissions"]["allow"],
            json!(["Read(/tmp/**)", "Bash(tui-do:*)"])
        );
        assert_eq!(parsed["sandbox"]["excludedCommands"], json!(["tui-do"]));
    }

    #[test]
    fn write_codex_rules_should_create_prefix_rule_file() {
        let dir = std::env::temp_dir().join(format!("tui-do-codex-{}", uuid::Uuid::new_v4()));
        write_codex_rules(&dir).expect("write");
        let text = std::fs::read_to_string(dir.join("rules/tui-do.rules")).expect("read");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains(r#"pattern = ["tui-do"]"#));
        assert!(text.contains(r#"decision = "allow""#));
    }
}
