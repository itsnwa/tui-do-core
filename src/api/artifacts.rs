//! Built-in TUI-DO Artifacts web viewer, raw file server, and standalone HTML
//! exporter, served directly from the workspace under `/artifacts/*`.
//!
//! Authentication accepts either the core's own token or any active paired
//! client token (via `?token=`, `Authorization: Bearer`, or a derived
//! `HttpOnly; Path=/artifacts` cookie). Visiting any `/artifacts/*` URL with
//! `?token=` sets the cookie and redirects to the clean URL so relative assets
//! inside the preview iframe authenticate automatically without keeping tokens
//! in the address bar — and the cookie is never accepted by `/v0/*` or `/mcp`.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use sha2::{Digest, Sha256};

use super::{AppState, constant_time_eq};
use crate::artifacts::{ArtifactMeta, content_type, export_standalone_html, read_file, read_meta};
use crate::workspace::tasks::{Task, TaskArtifact, TaskFilter};

const COOKIE_NAME: &str = "tui_do_artifacts";

pub fn routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/artifacts",
            get(|| async { Redirect::temporary("/artifacts/") }),
        )
        .route("/artifacts/", get(gallery))
        .route("/artifacts/t/{task}", get(task_viewer))
        .route("/artifacts/t/{task}/{slug}", get(artifact_viewer))
        .route("/artifacts/raw/{task}/{slug}", get(raw_redirect))
        .route("/artifacts/raw/{task}/{slug}/", get(raw_index))
        .route("/artifacts/raw/{task}/{slug}/{*path}", get(raw_file))
        .route("/artifacts/export/{task}/{slug}", get(export_html))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_artifacts_auth,
        ))
}

fn sign_subject(core_token: &str, subject: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(core_token.as_bytes());
    hasher.update(b":tui-do-artifacts-v1:");
    hasher.update(subject.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{subject}.{hex}")
}

fn verify_cookie(state: &AppState, raw_cookie_header: &str) -> bool {
    for part in raw_cookie_header.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else {
            continue;
        };
        if name.trim() != COOKIE_NAME {
            continue;
        }
        let val = val.trim();
        let Some((subject, _sig)) = val.split_once('.') else {
            continue;
        };
        let active = subject == "owner" || state.clients.is_active(subject);
        if !active {
            continue;
        }
        let expected = sign_subject(&state.token, subject);
        if constant_time_eq(val.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }
    false
}

fn subject_for_token(state: &AppState, token: &str) -> Option<String> {
    if constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
        return Some("owner".into());
    }
    state.clients.authenticate(token)
}

fn query_token(req: &Request) -> Option<String> {
    req.uri()
        .query()?
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .map(str::to_string)
}

fn strip_token_query(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let Some(query) = uri.query() else {
        return path.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.starts_with("token="))
        .collect();
    if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

async fn require_artifacts_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(tok) = query_token(&req) {
        let Some(subject) = subject_for_token(&state, &tok) else {
            return (StatusCode::UNAUTHORIZED, "missing or wrong token").into_response();
        };
        let cookie_val = sign_subject(&state.token, &subject);
        let location = strip_token_query(req.uri());
        let mut res = Redirect::temporary(&location).into_response();
        let cookie = format!("{COOKIE_NAME}={cookie_val}; HttpOnly; SameSite=Lax; Path=/artifacts");
        if let Ok(val) = HeaderValue::from_str(&cookie) {
            res.headers_mut().append(header::SET_COOKIE, val);
        }
        return res;
    }

    if let Some(bearer) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        && subject_for_token(&state, bearer).is_some()
    {
        return next.run(req).await;
    }

    if let Some(cookie_hdr) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        && verify_cookie(&state, cookie_hdr)
    {
        return next.run(req).await;
    }

    (
        StatusCode::UNAUTHORIZED,
        Html(render_error_page(
            "Sign in required",
            "Open this artifact from the TUI-DO Mac or iPhone app to view it.",
        )),
    )
        .into_response()
}

type GalleryItem = (TaskArtifact, Option<ArtifactMeta>);

struct GalleryGroup {
    task: Task,
    items: Vec<GalleryItem>,
}

// --- Handlers ---

async fn gallery(State(state): State<AppState>) -> Response {
    let Some(ws) = state.workspace.current() else {
        return (
            StatusCode::CONFLICT,
            Html(render_error_page(
                "No workspace",
                "Workspace not configured yet.",
            )),
        )
            .into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let tasks = ws.list_tasks(&TaskFilter::default()).unwrap_or_default();
        let mut groups: Vec<GalleryGroup> = Vec::new();
        for task in tasks {
            if task.artifacts.is_empty() {
                continue;
            }
            let items: Vec<GalleryItem> = task
                .artifacts
                .iter()
                .rev()
                .map(|a| {
                    let meta = read_meta(&ws, &task.slug, &a.slug);
                    (a.clone(), meta)
                })
                .collect();
            groups.push(GalleryGroup { task, items });
        }
        groups.sort_by(|a, b| {
            let latest = |items: &[GalleryItem]| {
                items
                    .iter()
                    .filter_map(|(a, m)| {
                        m.as_ref()
                            .map(|m| m.updated_at.as_str())
                            .or(a.created.as_deref())
                    })
                    .max()
                    .unwrap_or("")
                    .to_string()
            };
            latest(&b.items).cmp(&latest(&a.items))
        });
        render_gallery(&groups)
    })
    .await;

    match result {
        Ok(html) => Html(html).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn task_viewer(State(state): State<AppState>, Path(task_ref): Path<String>) -> Response {
    render_viewer_for(&state, task_ref, None).await
}

async fn artifact_viewer(
    State(state): State<AppState>,
    Path((task_ref, slug)): Path<(String, String)>,
) -> Response {
    render_viewer_for(&state, task_ref, Some(slug)).await
}

async fn render_viewer_for(
    state: &AppState,
    task_ref: String,
    requested_slug: Option<String>,
) -> Response {
    let Some(ws) = state.workspace.current() else {
        return (
            StatusCode::CONFLICT,
            Html(render_error_page(
                "No workspace",
                "Workspace not configured yet.",
            )),
        )
            .into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let Some(task_slug) = ws.find_task(&task_ref).ok().flatten() else {
            return Err((
                StatusCode::NOT_FOUND,
                render_error_page("Task not found", &format!("No task \"{task_ref}\".")),
            ));
        };
        let Ok(detail) = ws.get_task(&task_slug) else {
            return Err((
                StatusCode::NOT_FOUND,
                render_error_page("Task not found", &format!("Couldn't load \"{task_ref}\".")),
            ));
        };
        let task = detail.task;
        if task.artifacts.is_empty() {
            return Err((
                StatusCode::NOT_FOUND,
                render_error_page(
                    &format!("No artifacts for {}", task_label(&task)),
                    "Nothing has been published for this task yet.",
                ),
            ));
        }
        let current = match &requested_slug {
            Some(slug) => task.artifacts.iter().find(|a| &a.slug == slug),
            None => task.artifacts.last(),
        };
        let Some(current) = current else {
            let slug = requested_slug.as_deref().unwrap_or("");
            return Err((
                StatusCode::NOT_FOUND,
                render_error_page(
                    "Artifact not found",
                    &format!("No artifact \"{slug}\" on task {}.", task_label(&task)),
                ),
            ));
        };
        if let Some(ext_url) = &current.url {
            return Ok(ViewerOutcome::Redirect(ext_url.clone()));
        }
        let meta = read_meta(&ws, &task.slug, &current.slug);
        if meta.is_none() {
            return Err((
                StatusCode::NOT_FOUND,
                render_error_page(
                    "Artifact files missing",
                    &format!(
                        "The files for \"{}\" aren't on this machine yet.",
                        current.title
                    ),
                ),
            ));
        }
        Ok(ViewerOutcome::Html(render_viewer(&task, current)))
    })
    .await;

    match result {
        Ok(Ok(ViewerOutcome::Html(html))) => Html(html).into_response(),
        Ok(Ok(ViewerOutcome::Redirect(url))) => Redirect::temporary(&url).into_response(),
        Ok(Err((status, html))) => (status, Html(html)).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

enum ViewerOutcome {
    Html(String),
    Redirect(String),
}

async fn raw_redirect(Path((task, slug)): Path<(String, String)>) -> Response {
    Redirect::temporary(&format!("/artifacts/raw/{task}/{slug}/")).into_response()
}

async fn raw_index(
    State(state): State<AppState>,
    Path((task, slug)): Path<(String, String)>,
) -> Response {
    serve_raw(&state, task, slug, None).await
}

async fn raw_file(
    State(state): State<AppState>,
    Path((task, slug, path)): Path<(String, String, String)>,
) -> Response {
    serve_raw(&state, task, slug, Some(path)).await
}

async fn serve_raw(
    state: &AppState,
    task_ref: String,
    artifact_slug: String,
    rel_path: Option<String>,
) -> Response {
    let Some(ws) = state.workspace.current() else {
        return (StatusCode::CONFLICT, "Workspace not configured").into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let task_slug = ws.find_task(&task_ref).ok().flatten().unwrap_or(task_ref);
        let meta = read_meta(&ws, &task_slug, &artifact_slug)?;
        let target = rel_path
            .filter(|p| !p.is_empty())
            .unwrap_or(meta.entrypoint);
        let bytes = read_file(&ws, &task_slug, &artifact_slug, &target)?;
        Some((content_type(&target), bytes))
    })
    .await;

    match result {
        Ok(Some((mime, bytes))) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-cache"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "Artifact file not found").into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn export_html(
    State(state): State<AppState>,
    Path((task_ref, artifact_slug)): Path<(String, String)>,
) -> Response {
    let Some(ws) = state.workspace.current() else {
        return (StatusCode::CONFLICT, "Workspace not configured").into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let task_slug = ws.find_task(&task_ref).ok().flatten().unwrap_or(task_ref);
        let task_id = ws
            .get_task(&task_slug)
            .ok()
            .map(|d| d.task.id)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| task_slug.clone());
        let Some(meta) = read_meta(&ws, &task_slug, &artifact_slug) else {
            return Err((StatusCode::NOT_FOUND, "Artifact not found".to_string()));
        };
        let html = export_standalone_html(&ws, &task_slug, &meta)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let filename = format!("{task_id}-{}.html", meta.slug);
        Ok((filename, html))
    })
    .await;

    match result {
        Ok(Ok((filename, html))) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{filename}\""),
                ),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            html,
        )
            .into_response(),
        Ok(Err((status, msg))) => (status, msg).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

// --- HTML Templates ---

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn task_label(task: &Task) -> &str {
    if task.id.is_empty() {
        &task.slug
    } else {
        &task.id
    }
}

fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

const BASE_STYLES: &str = r#"
:root {
  --bg: #fafafa;
  --surface: #ffffff;
  --surface-2: #f3f3f5;
  --border: #e5e5e8;
  --border-strong: #d4d4d8;
  --text: #141417;
  --text-2: #52525b;
  --text-3: #8a8a94;
  --accent: #d97706;
  --accent-bg: rgba(217, 119, 6, 0.10);
  --shadow-frame: 0 20px 60px rgba(0, 0, 0, 0.12), 0 0 0 1px rgba(0, 0, 0, 0.08);
  --ease-out: cubic-bezier(0.23, 1, 0.32, 1);
  --mono: ui-monospace, "SF Mono", "Berkeley Mono", Menlo, Monaco, Consolas, monospace;
  --sans: -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", Roboto, sans-serif;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0c0c0e;
    --surface: #141417;
    --surface-2: #1c1c21;
    --border: #26262c;
    --border-strong: #36363f;
    --text: #f4f4f6;
    --text-2: #a1a1aa;
    --text-3: #71717a;
    --accent: #f59e0b;
    --accent-bg: rgba(245, 158, 11, 0.14);
    --shadow-frame: 0 24px 64px rgba(0, 0, 0, 0.55), 0 0 0 1px rgba(255, 255, 255, 0.10);
  }
}
* { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  background: var(--bg);
  color: var(--text);
  font-family: var(--sans);
  -webkit-font-smoothing: antialiased;
  text-rendering: optimizeLegibility;
}
a { color: inherit; text-decoration: none; }
button { font: inherit; color: inherit; background: none; border: none; cursor: pointer; }
.btn {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 30px;
  padding: 0 10px;
  border-radius: 7px;
  font-size: 12.5px;
  font-weight: 500;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text);
  white-space: nowrap;
  transition: transform 140ms var(--ease-out), background-color 140ms ease, border-color 140ms ease;
}
.btn:active { transform: scale(0.97); }
@media (hover: hover) and (pointer: fine) {
  .btn:hover { background: var(--surface-2); border-color: var(--border-strong); }
}
.btn-accent {
  background: var(--accent-bg);
  border-color: transparent;
  color: var(--accent);
}
@media (hover: hover) and (pointer: fine) {
  .btn-accent:hover { background: var(--accent-bg); border-color: var(--accent); }
}
.mono { font-family: var(--mono); }
@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after {
    transition-duration: 0.01ms !important;
    animation-duration: 0.01ms !important;
  }
}
"#;

fn render_gallery(groups: &[GalleryGroup]) -> String {
    let mut projects: Vec<String> = groups
        .iter()
        .filter(|g| !g.task.project.is_empty())
        .map(|g| g.task.project.clone())
        .collect();
    projects.sort();
    projects.dedup();
    let total: usize = groups.iter().map(|g| g.items.len()).sum();

    let cards = if groups.is_empty() {
        r#"<div class="empty">
          <div class="empty-title">No artifacts published yet</div>
          <p class="empty-sub">Ask Claude Code, Codex, or Antigravity to publish a design mockup using TUI-DO's <code class="mono">publish_artifact</code> tool.</p>
        </div>"#
            .to_string()
    } else {
        let mut buf = String::new();
        for GalleryGroup { task, items } in groups {
            let label = task_label(task);
            let mut search_parts = vec![
                label.to_lowercase(),
                task.title.to_lowercase(),
                task.project.to_lowercase(),
            ];
            let mut rows = String::new();
            for (art, meta) in items {
                search_parts.push(art.title.to_lowercase());
                search_parts.push(art.slug.to_lowercase());
                if let Some(d) = &art.description {
                    search_parts.push(d.to_lowercase());
                }
                let view_url = art
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("/artifacts/t/{}/{}", task.slug, art.slug));
                let external_attr = if art.url.is_some() {
                    r#" target="_blank" rel="noopener""#
                } else {
                    ""
                };
                let export_btn = if art.url.is_none() {
                    format!(
                        r#"<a class="btn" href="/artifacts/export/{}/{}" download title="Export standalone HTML"><svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg><span>Export HTML</span></a>"#,
                        esc(&task.slug),
                        esc(&art.slug),
                    )
                } else {
                    String::new()
                };
                let mut meta_bits: Vec<String> = Vec::new();
                if let Some(author) = art
                    .author
                    .as_deref()
                    .or_else(|| meta.as_ref().and_then(|m| m.author.as_deref()))
                {
                    meta_bits.push(esc(author));
                }
                if let Some(m) = meta {
                    let fc = if m.files.len() == 1 {
                        "1 file".to_string()
                    } else {
                        format!("{} files", m.files.len())
                    };
                    meta_bits.push(fc);
                    meta_bits.push(format_bytes(m.size_bytes));
                } else if art.url.is_some() {
                    meta_bits.push("external link".into());
                }
                let desc_html = art
                    .description
                    .as_deref()
                    .map(|d| format!(r#"<div class="artifact-desc">{}</div>"#, esc(d)))
                    .unwrap_or_default();
                let meta_html = if meta_bits.is_empty() {
                    String::new()
                } else {
                    format!(
                        r#"<div class="artifact-meta mono">{}</div>"#,
                        meta_bits.join(" <span>·</span> ")
                    )
                };
                rows.push_str(&format!(
                    r#"<div class="artifact-row">
                      <a class="artifact-main" href="{view}"{ext}>
                        <div class="artifact-title">{title}</div>
                        {desc}
                        {meta_html}
                      </a>
                      <div class="artifact-actions">
                        {export_btn}
                        <a class="btn btn-accent" href="{view}"{ext}>Open</a>
                      </div>
                    </div>"#,
                    view = esc(&view_url),
                    ext = external_attr,
                    title = esc(&art.title),
                    desc = desc_html,
                    meta_html = meta_html,
                    export_btn = export_btn,
                ));
            }
            let project_pill = if task.project.is_empty() {
                String::new()
            } else {
                format!(
                    r#"<span class="project-pill mono">{}</span>"#,
                    esc(&task.project)
                )
            };
            buf.push_str(&format!(
                r#"<section class="task-group" data-project="{proj}" data-search="{search}">
                  <div class="task-header">
                    <a class="task-id mono" href="/artifacts/t/{slug}">{label}</a>
                    {project_pill}
                    <a class="task-title" href="/artifacts/t/{slug}">{title}</a>
                    <span class="task-count mono">{count}</span>
                  </div>
                  <div class="artifact-list">{rows}</div>
                </section>"#,
                proj = esc(&task.project),
                search = esc(&search_parts.join(" ")),
                slug = esc(&task.slug),
                label = esc(label),
                project_pill = project_pill,
                title = esc(&task.title),
                count = items.len(),
                rows = rows,
            ));
        }
        buf
    };

    let pills = if projects.len() > 1 {
        let mut p = String::from(
            r#"<div class="pills" role="group" aria-label="Filter by project"><button class="pill active" data-project="">All</button>"#,
        );
        for proj in &projects {
            p.push_str(&format!(
                r#"<button class="pill mono" data-project="{v}">{v}</button>"#,
                v = esc(proj)
            ));
        }
        p.push_str("</div>");
        p
    } else {
        String::new()
    };

    let task_word = if groups.len() == 1 { "task" } else { "tasks" };
    let art_word = if total == 1 { "artifact" } else { "artifacts" };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>TUI-DO Artifacts</title>
  <style>
    {BASE_STYLES}
    .shell {{ max-width: 920px; margin: 0 auto; padding: 28px 20px 64px; }}
    .topbar {{ display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 20px; }}
    .brand {{ display: flex; align-items: center; gap: 10px; }}
    .brand-title {{ font-size: 16px; font-weight: 600; letter-spacing: -0.01em; }}
    .brand-sep {{ color: var(--text-3); }}
    .stats {{ font-size: 12px; color: var(--text-3); }}
    .controls {{ display: flex; flex-wrap: wrap; align-items: center; gap: 10px; margin-bottom: 24px; }}
    .search {{ flex: 1 1 240px; height: 36px; padding: 0 12px; border-radius: 8px; border: 1px solid var(--border); background: var(--surface); color: var(--text); font: inherit; font-size: 13.5px; outline: none; transition: border-color 140ms ease; }}
    .search:focus {{ border-color: var(--accent); }}
    .pills {{ display: flex; flex-wrap: wrap; gap: 6px; }}
    .pill {{ height: 30px; padding: 0 10px; border-radius: 999px; font-size: 12px; border: 1px solid var(--border); background: var(--surface); color: var(--text-2); transition: transform 140ms var(--ease-out), background-color 140ms ease, color 140ms ease, border-color 140ms ease; }}
    .pill:active {{ transform: scale(0.97); }}
    .pill.active {{ background: var(--accent-bg); border-color: transparent; color: var(--accent); font-weight: 500; }}
    .groups {{ display: flex; flex-direction: column; gap: 16px; }}
    .task-group {{ background: var(--surface); border: 1px solid var(--border); border-radius: 12px; overflow: hidden; }}
    .task-header {{ display: flex; align-items: center; gap: 8px; padding: 11px 14px; background: var(--surface-2); border-bottom: 1px solid var(--border); font-size: 13px; }}
    .task-id {{ font-size: 12px; font-weight: 600; color: var(--accent); flex-shrink: 0; }}
    .project-pill {{ font-size: 11px; padding: 1px 6px; border-radius: 5px; border: 1px solid var(--border); background: var(--surface); color: var(--text-2); flex-shrink: 0; }}
    .task-title {{ font-weight: 500; color: var(--text); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; flex: 1; }}
    .task-count {{ font-size: 11.5px; color: var(--text-3); flex-shrink: 0; }}
    .artifact-list {{ display: flex; flex-direction: column; }}
    .artifact-row {{ display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 12px 14px; border-bottom: 1px solid var(--border); transition: background-color 140ms ease; }}
    .artifact-row:last-child {{ border-bottom: none; }}
    @media (hover: hover) and (pointer: fine) {{ .artifact-row:hover {{ background: var(--surface-2); }} }}
    .artifact-main {{ flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 3px; }}
    .artifact-title {{ font-size: 14px; font-weight: 500; color: var(--text); }}
    .artifact-desc {{ font-size: 12.5px; color: var(--text-2); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
    .artifact-meta {{ display: flex; flex-wrap: wrap; gap: 6px; font-size: 11.5px; color: var(--text-3); margin-top: 2px; }}
    .artifact-actions {{ display: flex; align-items: center; gap: 6px; flex-shrink: 0; }}
    .empty {{ text-align: center; padding: 56px 20px; background: var(--surface); border: 1px dashed var(--border-strong); border-radius: 12px; }}
    .empty-title {{ font-size: 15px; font-weight: 600; margin-bottom: 6px; }}
    .empty-sub {{ font-size: 13px; color: var(--text-2); margin: 0; line-height: 1.5; }}
    .hidden {{ display: none !important; }}
    @media (max-width: 600px) {{
      .shell {{ padding: 18px 14px 48px; }}
      .artifact-row {{ flex-direction: column; align-items: stretch; gap: 10px; }}
      .artifact-actions {{ justify-content: flex-end; }}
    }}
  </style>
</head>
<body>
  <div class="shell">
    <header class="topbar">
      <div class="brand">
        <span class="brand-title mono">tui-do <span class="brand-sep">/</span> artifacts</span>
      </div>
      <div class="stats mono">{group_count} {task_word} · {total} {art_word}</div>
    </header>
    <div class="controls">
      <input id="search" class="search" type="search" placeholder="Search tasks, projects, mockups… (/)" autocomplete="off" />
      {pills}
    </div>
    <main class="groups" id="groups">{cards}</main>
  </div>
  <script>
    const search = document.getElementById("search");
    const groups = [...document.querySelectorAll(".task-group")];
    const pills = [...document.querySelectorAll(".pill")];
    let activeProject = "";
    function applyFilter() {{
      const q = (search.value || "").trim().toLowerCase();
      for (const el of groups) {{
        const mp = !activeProject || el.dataset.project === activeProject;
        const mq = !q || (el.dataset.search || "").includes(q);
        el.classList.toggle("hidden", !(mp && mq));
      }}
    }}
    search?.addEventListener("input", applyFilter);
    for (const pill of pills) {{
      pill.addEventListener("click", () => {{
        activeProject = pill.dataset.project || "";
        for (const p of pills) p.classList.toggle("active", p === pill);
        applyFilter();
      }});
    }}
    window.addEventListener("keydown", (e) => {{
      if (e.key === "/" && document.activeElement !== search && !e.metaKey && !e.ctrlKey) {{
        e.preventDefault();
        search?.focus();
      }}
    }});
  </script>
</body>
</html>"#,
        group_count = groups.len(),
        task_word = task_word,
        total = total,
        art_word = art_word,
        pills = pills,
        cards = cards,
    )
}

fn render_viewer(task: &Task, current: &TaskArtifact) -> String {
    let label = task_label(task);
    let raw_url = format!("/artifacts/raw/{}/{}/", task.slug, current.slug);
    let export_url = format!("/artifacts/export/{}/{}", task.slug, current.slug);

    let switcher = if task.artifacts.len() <= 1 {
        format!(
            r#"<span class="current-title" title="{t}">{t}</span>"#,
            t = esc(&current.title)
        )
    } else if task.artifacts.len() <= 4 {
        let tabs: String = task
            .artifacts
            .iter()
            .map(|a| {
                let href = a
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("/artifacts/t/{}/{}", task.slug, a.slug));
                let active = if a.slug == current.slug {
                    " active"
                } else {
                    ""
                };
                format!(
                    r#"<a class="tab{active}" href="{h}" title="{t}">{t}</a>"#,
                    h = esc(&href),
                    t = esc(&a.title),
                )
            })
            .collect();
        let options: String = task
            .artifacts
            .iter()
            .map(|a| {
                let href = a
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("/artifacts/t/{}/{}", task.slug, a.slug));
                let sel = if a.slug == current.slug {
                    " selected"
                } else {
                    ""
                };
                format!(
                    r#"<option value="{h}"{sel}>{t}</option>"#,
                    h = esc(&href),
                    t = esc(&a.title),
                )
            })
            .collect();
        format!(
            r#"<div class="tabs" role="tablist">{tabs}</div><select class="tab-select" aria-label="Switch artifact" onchange="if(this.value)location.href=this.value">{options}</select>"#
        )
    } else {
        let options: String = task
            .artifacts
            .iter()
            .map(|a| {
                let href = a
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("/artifacts/t/{}/{}", task.slug, a.slug));
                let sel = if a.slug == current.slug {
                    " selected"
                } else {
                    ""
                };
                format!(
                    r#"<option value="{h}"{sel}>{t}</option>"#,
                    h = esc(&href),
                    t = esc(&a.title),
                )
            })
            .collect();
        format!(
            r#"<select class="tab-select always-show" aria-label="Switch artifact" onchange="if(this.value)location.href=this.value">{options}</select>"#
        )
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <title>{title} · {label} · TUI-DO Artifacts</title>
  <style>
    {BASE_STYLES}
    html, body {{ height: 100%; overflow: hidden; }}
    .app {{ display: flex; flex-direction: column; height: 100%; }}
    .bar {{ height: 46px; padding: 0 12px; display: flex; align-items: center; justify-content: space-between; gap: 10px; background: var(--surface); border-bottom: 1px solid var(--border); flex-shrink: 0; z-index: 10; }}
    .app.chrome-hidden .bar {{ display: none; }}
    .bar-left, .bar-center, .bar-right {{ display: flex; align-items: center; gap: 8px; min-width: 0; }}
    .bar-left {{ flex: 1; }}
    .bar-right {{ flex-shrink: 0; }}
    .back {{ display: inline-flex; align-items: center; justify-content: center; width: 28px; height: 28px; border-radius: 6px; color: var(--text-2); flex-shrink: 0; transition: transform 140ms var(--ease-out), background-color 140ms ease, color 140ms ease; }}
    .back:active {{ transform: scale(0.95); }}
    @media (hover: hover) and (pointer: fine) {{ .back:hover {{ background: var(--surface-2); color: var(--text); }} }}
    .task-badge {{ font-size: 12px; font-weight: 600; color: var(--accent); background: var(--accent-bg); padding: 3px 7px; border-radius: 6px; flex-shrink: 0; }}
    .current-title {{ font-size: 13.5px; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
    .tabs {{ display: flex; align-items: center; gap: 2px; padding: 2px; background: var(--surface-2); border: 1px solid var(--border); border-radius: 8px; min-width: 0; overflow-x: auto; }}
    .tab {{ font-size: 12px; font-weight: 500; padding: 4px 9px; border-radius: 6px; color: var(--text-2); white-space: nowrap; max-width: 180px; overflow: hidden; text-overflow: ellipsis; transition: background-color 140ms ease, color 140ms ease; }}
    .tab.active {{ background: var(--surface); color: var(--text); box-shadow: 0 1px 2px rgba(0,0,0,0.08); }}
    .tab-select {{ display: none; height: 30px; max-width: 220px; padding: 0 8px; border-radius: 7px; border: 1px solid var(--border); background: var(--surface); color: var(--text); font: inherit; font-size: 12.5px; }}
    .tab-select.always-show {{ display: inline-block; }}
    .viewport-group {{ display: flex; align-items: center; gap: 2px; padding: 2px; background: var(--surface-2); border: 1px solid var(--border); border-radius: 8px; }}
    .vp-btn {{ font-size: 11.5px; font-weight: 500; padding: 4px 8px; border-radius: 6px; color: var(--text-2); transition: background-color 140ms ease, color 140ms ease, transform 140ms var(--ease-out); }}
    .vp-btn:active {{ transform: scale(0.96); }}
    .vp-btn.active {{ background: var(--surface); color: var(--text); box-shadow: 0 1px 2px rgba(0,0,0,0.08); }}
    .stage {{ flex: 1; min-height: 0; display: flex; justify-content: center; align-items: stretch; background: var(--bg); overflow: auto; padding: 0; transition: padding 180ms var(--ease-out); }}
    .stage.framed {{ padding: 20px; }}
    .frame {{ width: 100%; height: 100%; border: none; background: #ffffff; transition: width 200ms var(--ease-out), border-radius 200ms var(--ease-out), box-shadow 200ms var(--ease-out); }}
    .stage.framed .frame {{ border-radius: 12px; box-shadow: var(--shadow-frame); }}
    .restore-pill {{ display: none; position: fixed; right: 14px; bottom: 14px; z-index: 20; height: 32px; padding: 0 11px; border-radius: 999px; font-size: 12px; font-weight: 500; background: var(--surface); color: var(--text); border: 1px solid var(--border-strong); box-shadow: 0 6px 20px rgba(0,0,0,0.2); align-items: center; gap: 6px; transition: transform 140ms var(--ease-out); }}
    .restore-pill:active {{ transform: scale(0.96); }}
    .app.chrome-hidden .restore-pill {{ display: inline-flex; }}
    @media (max-width: 860px) {{ .bar-center {{ display: none; }} }}
    @media (max-width: 640px) {{
      .tabs {{ display: none; }}
      .tab-select {{ display: inline-block; max-width: 150px; }}
      .btn-label-desktop {{ display: none; }}
    }}
  </style>
</head>
<body>
  <div class="app" id="app">
    <header class="bar">
      <div class="bar-left">
        <a class="back" href="/artifacts/" title="All artifacts" aria-label="All artifacts">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="15 18 9 12 15 6"/></svg>
        </a>
        <span class="task-badge mono">{label}</span>
        {switcher}
      </div>
      <div class="bar-center">
        <div class="viewport-group mono" role="group" aria-label="Preview width">
          <button class="vp-btn active" data-width="">Full</button>
          <button class="vp-btn" data-width="1280px">1280</button>
          <button class="vp-btn" data-width="768px">768</button>
          <button class="vp-btn" data-width="390px">390</button>
        </div>
      </div>
      <div class="bar-right">
        <a class="btn btn-accent" href="{export_url}" download title="Export as standalone HTML file for sharing">
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
          <span>Export HTML</span>
        </a>
        <a class="btn" href="{raw_url}" target="_blank" rel="noopener" title="Open raw artifact without toolbar">
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>
          <span class="btn-label-desktop">Raw</span>
        </a>
        <button class="btn" id="toggle-chrome" title="Hide toolbar (h)" aria-label="Hide toolbar">
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="18 15 12 9 6 15"/></svg>
        </button>
      </div>
    </header>
    <main class="stage" id="stage">
      <iframe
        id="frame"
        class="frame"
        src="{raw_url}"
        title="{title}"
        sandbox="allow-scripts allow-forms allow-popups allow-modals allow-downloads allow-same-origin"
      ></iframe>
    </main>
    <button class="restore-pill mono" id="restore-chrome" title="Show toolbar (h)">{label} · Show bar</button>
  </div>
  <script>
    const app = document.getElementById("app");
    const stage = document.getElementById("stage");
    const frame = document.getElementById("frame");
    const vpBtns = [...document.querySelectorAll(".vp-btn")];
    for (const btn of vpBtns) {{
      btn.addEventListener("click", () => {{
        const w = btn.dataset.width || "";
        for (const b of vpBtns) b.classList.toggle("active", b === btn);
        if (w) {{ stage.classList.add("framed"); frame.style.width = w; }}
        else {{ stage.classList.remove("framed"); frame.style.width = "100%"; }}
      }});
    }}
    function toggleChrome() {{ app.classList.toggle("chrome-hidden"); }}
    document.getElementById("toggle-chrome")?.addEventListener("click", toggleChrome);
    document.getElementById("restore-chrome")?.addEventListener("click", toggleChrome);
    window.addEventListener("keydown", (e) => {{
      if (e.key === "h" && !e.metaKey && !e.ctrlKey && !e.altKey) toggleChrome();
    }});
  </script>
</body>
</html>"#,
        title = esc(&current.title),
        label = esc(label),
        switcher = switcher,
        export_url = esc(&export_url),
        raw_url = esc(&raw_url),
    )
}

fn render_error_page(title: &str, message: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{title} · TUI-DO Artifacts</title>
  <style>
    {BASE_STYLES}
    body {{ display: grid; place-items: center; min-height: 100vh; padding: 20px; }}
    .card {{ max-width: 420px; width: 100%; padding: 28px; border-radius: 12px; border: 1px solid var(--border); background: var(--surface); text-align: center; }}
    h1 {{ font-size: 16px; margin: 0 0 8px; }}
    p {{ font-size: 13.5px; color: var(--text-2); margin: 0 0 18px; line-height: 1.5; }}
  </style>
</head>
<body>
  <div class="card">
    <h1>{title}</h1>
    <p>{message}</p>
    <a class="btn btn-accent" href="/artifacts/">Back to all artifacts</a>
  </div>
</body>
</html>"#,
        title = esc(title),
        message = esc(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_token_query_removes_only_token_param() {
        let uri: axum::http::Uri = "/artifacts/t/26-1391/sidebar?token=secret".parse().unwrap();
        assert_eq!(strip_token_query(&uri), "/artifacts/t/26-1391/sidebar");

        let uri2: axum::http::Uri = "/artifacts/?foo=1&token=secret&bar=2".parse().unwrap();
        assert_eq!(strip_token_query(&uri2), "/artifacts/?foo=1&bar=2");
    }

    #[test]
    fn sign_subject_is_deterministic_and_subject_scoped() {
        let a = sign_subject("core-secret", "owner");
        let b = sign_subject("core-secret", "owner");
        let c = sign_subject("core-secret", "client-1");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("owner."));
        assert!(c.starts_with("client-1."));
        assert!(!a.contains("core-secret"));
    }
}
