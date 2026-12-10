//! Workspace-native HTML design mockups and web artifacts for tasks.
//!
//! Files live under `<workspace>/artifacts/<task-slug>/<artifact-slug>/`
//! (`meta.json` + `files/<rel-path>`), replicate to every core in the fleet
//! alongside `tasks/`, `plans/` and `attachments/`, and are served directly by
//! `tui-do-core` under `/artifacts/*` with built-in standalone HTML export.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use rmcp::model::JsonObject;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::workspace::shared::SharedWorkspace;
use crate::workspace::tasks::TaskArtifact;
use crate::workspace::{Workspace, dates, slug};

const MAX_FILES: usize = 250;
const MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactFilePayload {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishArtifactRequest {
    #[serde(alias = "task_id")]
    pub task_id: String,
    pub title: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub files: Option<BTreeMap<String, ArtifactFilePayload>>,
    /// External URL to attach directly without storing files in the workspace.
    #[serde(default)]
    pub url: Option<String>,
}

/// On-disk metadata stored at `artifacts/<task-slug>/<slug>/meta.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactMeta {
    pub slug: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub entrypoint: String,
    pub files: Vec<String>,
    pub size_bytes: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishArtifactResult {
    pub artifact: TaskArtifact,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_path: Option<String>,
    pub task_slug: String,
    pub task_id: String,
}

/// Turn a title into a URL-safe slug (`"Sidebar Concept"` -> `"sidebar-concept"`).
pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = true;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "artifact".into()
    } else {
        trimmed
    }
}

/// Validate a workspace-relative artifact file path (no traversal, no hidden files).
pub fn normalize_rel_path(raw: &str) -> Result<String, String> {
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err("file path cannot be empty".into());
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("invalid UTF-8 in file path {raw:?}"))?;
                if s.is_empty() || s.starts_with('.') || s.contains('\0') {
                    return Err(format!("invalid file path {raw:?}"));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid file path {raw:?}"));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("invalid file path {raw:?}"));
    }
    Ok(parts.join("/"))
}

pub fn content_type(rel_path: &str) -> &'static str {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt") => "text/plain; charset=utf-8",
        Some("md" | "markdown") => "text/markdown; charset=utf-8",
        Some("xml") => "application/xml; charset=utf-8",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn is_text_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm" | "css" | "js" | "mjs" | "json" | "svg" | "txt" | "md" | "xml")
    )
}

fn collect_dir(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, ArtifactFilePayload>,
    total_bytes: &mut usize,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("couldn't read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || name_str == "node_modules" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_dir(root, &path, out, total_bytes)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if out.len() >= MAX_FILES {
            return Err(format!(
                "artifact directory has more than {MAX_FILES} files"
            ));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        *total_bytes = total_bytes.saturating_add(bytes.len());
        if *total_bytes > MAX_TOTAL_BYTES {
            return Err(format!(
                "artifact exceeds {} MB limit",
                MAX_TOTAL_BYTES / (1024 * 1024)
            ));
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|e| format!("relative path error: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        let payload = if is_text_extension(&path) {
            match String::from_utf8(bytes) {
                Ok(text) => ArtifactFilePayload {
                    content: text,
                    encoding: Some("utf8".into()),
                },
                Err(err) => ArtifactFilePayload {
                    content: base64::engine::general_purpose::STANDARD.encode(err.into_bytes()),
                    encoding: Some("base64".into()),
                },
            }
        } else {
            ArtifactFilePayload {
                content: base64::engine::general_purpose::STANDARD.encode(bytes),
                encoding: Some("base64".into()),
            }
        };
        out.insert(rel, payload);
    }
    Ok(())
}

/// Resolve a `file_path` argument on the local machine (where the agent ran)
/// into inline `html` or `files` payloads so the call can be forwarded to a
/// remote home core without needing shared filesystem access.
pub fn inline_file_path_arg(arguments: &mut JsonObject) -> Result<(), String> {
    let Some(raw) = arguments
        .get("file_path")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(());
    };
    let path = expand_tilde(&raw);
    let meta = std::fs::metadata(&path)
        .map_err(|e| format!("couldn't read file_path {}: {e}", path.display()))?;

    if meta.is_file() {
        if meta.len() as usize > MAX_TOTAL_BYTES {
            return Err(format!(
                "file {} exceeds {} MB limit",
                path.display(),
                MAX_TOTAL_BYTES / (1024 * 1024)
            ));
        }
        let html = std::fs::read_to_string(&path)
            .map_err(|e| format!("reading {} as UTF-8 HTML: {e}", path.display()))?;
        arguments.insert("html".into(), Json::String(html));
    } else if meta.is_dir() {
        let mut files = BTreeMap::new();
        let mut total = 0usize;
        collect_dir(&path, &path, &mut files, &mut total)?;
        if files.is_empty() {
            return Err(format!("directory {} contains no files", path.display()));
        }
        let value =
            serde_json::to_value(&files).map_err(|e| format!("serializing artifact files: {e}"))?;
        arguments.insert("files".into(), value);
    } else {
        return Err(format!(
            "file_path {} is neither a regular file nor a directory",
            path.display()
        ));
    }

    arguments.remove("file_path");
    Ok(())
}

fn validate_external_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("url must start with http:// or https://".into());
    }
    Ok(trimmed.to_string())
}

fn artifact_dir(ws: &Workspace, task_slug: &str, artifact_slug: &str) -> Result<PathBuf, String> {
    slug::validate(task_slug).map_err(|e| e.to_string())?;
    slug::validate(artifact_slug).map_err(|e| e.to_string())?;
    Ok(ws.artifacts_dir(task_slug).join(artifact_slug))
}

/// Read an artifact's `meta.json` from the workspace.
pub fn read_meta(ws: &Workspace, task_slug: &str, artifact_slug: &str) -> Option<ArtifactMeta> {
    let dir = artifact_dir(ws, task_slug, artifact_slug).ok()?;
    let text = std::fs::read_to_string(dir.join("meta.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Read a raw file from an artifact in the workspace.
pub fn read_file(
    ws: &Workspace,
    task_slug: &str,
    artifact_slug: &str,
    rel_path: &str,
) -> Option<Vec<u8>> {
    let normalized = normalize_rel_path(rel_path).ok()?;
    let files_root = artifact_dir(ws, task_slug, artifact_slug)
        .ok()?
        .join("files");
    let target = files_root.join(&normalized);
    if !target.starts_with(&files_root) {
        return None;
    }
    std::fs::read(target).ok()
}

/// Save artifact files atomically under `<workspace>/artifacts/<task-slug>/<slug>/`.
pub fn save_files(
    ws: &Workspace,
    task_slug: &str,
    artifact_slug: &str,
    req: &PublishArtifactRequest,
) -> Result<ArtifactMeta, String> {
    let target_dir = artifact_dir(ws, task_slug, artifact_slug)?;
    let parent_dir = ws.artifacts_dir(task_slug);
    std::fs::create_dir_all(&parent_dir).map_err(|e| format!("creating artifacts dir: {e}"))?;

    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if let Some(files) = &req.files {
        for (raw_path, spec) in files {
            let rel = normalize_rel_path(raw_path)?;
            let bytes = if spec.encoding.as_deref() == Some("base64") {
                base64::engine::general_purpose::STANDARD
                    .decode(&spec.content)
                    .map_err(|e| format!("file {raw_path:?} isn't valid base64: {e}"))?
            } else {
                spec.content.as_bytes().to_vec()
            };
            entries.insert(rel, bytes);
        }
    }
    if let Some(html) = &req.html
        && !html.is_empty()
    {
        let entry = match &req.entrypoint {
            Some(ep) => normalize_rel_path(ep)?,
            None => "index.html".into(),
        };
        entries.insert(entry, html.as_bytes().to_vec());
    }
    if entries.is_empty() {
        return Err("Provide html, file_path, files, or url".into());
    }
    if entries.len() > MAX_FILES {
        return Err(format!("too many files (max {MAX_FILES})"));
    }
    let size_bytes: usize = entries.values().map(Vec::len).sum();
    if size_bytes > MAX_TOTAL_BYTES {
        return Err(format!(
            "artifact exceeds {} MB limit",
            MAX_TOTAL_BYTES / (1024 * 1024)
        ));
    }

    let mut entrypoint = match &req.entrypoint {
        Some(ep) => normalize_rel_path(ep)?,
        None => "index.html".into(),
    };
    if !entries.contains_key(&entrypoint) {
        if let Some(first_html) = entries
            .keys()
            .find(|k| k.to_ascii_lowercase().ends_with(".html"))
            .cloned()
        {
            entrypoint = first_html;
        } else {
            return Err(format!(
                "entrypoint {entrypoint:?} not found and no .html file was provided"
            ));
        }
    }

    let existing = read_meta(ws, task_slug, artifact_slug);
    let now = dates::now_iso();
    let meta = ArtifactMeta {
        slug: artifact_slug.to_string(),
        title: req.title.trim().to_string(),
        description: req
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        author: req
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        entrypoint,
        files: entries.keys().cloned().collect(),
        size_bytes,
        created_at: existing
            .as_ref()
            .map(|m| m.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };

    // Dot-prefixed staging directory is invisible to replica::manifest until swapped in
    let nonce = uuid::Uuid::new_v4();
    let tmp_dir = parent_dir.join(format!(".{artifact_slug}.tmp-{nonce}"));
    let old_dir = parent_dir.join(format!(".{artifact_slug}.old-{nonce}"));

    let stage_result = (|| -> Result<(), String> {
        let files_dir = tmp_dir.join("files");
        std::fs::create_dir_all(&files_dir).map_err(|e| format!("staging dir: {e}"))?;
        for (rel, bytes) in &entries {
            let dest = files_dir.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("staging subdir: {e}"))?;
            }
            std::fs::write(&dest, bytes).map_err(|e| format!("writing {rel}: {e}"))?;
        }
        let meta_json =
            serde_json::to_string_pretty(&meta).map_err(|e| format!("serializing meta: {e}"))?;
        std::fs::write(tmp_dir.join("meta.json"), format!("{meta_json}\n"))
            .map_err(|e| format!("writing meta.json: {e}"))?;

        let moved_old = if target_dir.exists() {
            std::fs::rename(&target_dir, &old_dir)
                .map_err(|e| format!("moving old artifact: {e}"))?;
            true
        } else {
            false
        };

        if let Err(err) = std::fs::rename(&tmp_dir, &target_dir) {
            if moved_old {
                let _ = std::fs::rename(&old_dir, &target_dir);
            }
            return Err(format!("committing artifact: {err}"));
        }

        if moved_old {
            let _ = std::fs::remove_dir_all(&old_dir);
        }
        Ok(())
    })();

    if let Err(err) = stage_result {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(err);
    }

    Ok(meta)
}

/// Remove an artifact's stored files from the workspace (and its parent dir if empty).
pub fn delete_files(ws: &Workspace, task_slug: &str, artifact_slug: &str) {
    let Ok(dir) = artifact_dir(ws, task_slug, artifact_slug) else {
        return;
    };
    let _ = std::fs::remove_dir_all(&dir);
    let parent = ws.artifacts_dir(task_slug);
    if let Ok(mut entries) = std::fs::read_dir(&parent)
        && entries.next().is_none()
    {
        let _ = std::fs::remove_dir(&parent);
    }
}

/// Publish an artifact into the workspace (or attach an external URL) and
/// link it on the task.
pub fn publish(
    workspace: &SharedWorkspace,
    req: PublishArtifactRequest,
) -> Result<PublishArtifactResult, String> {
    let title = req.title.trim().to_string();
    if title.is_empty() {
        return Err("title is required".into());
    }
    let has_content = req.html.as_deref().is_some_and(|h| !h.is_empty())
        || req.files.as_ref().is_some_and(|f| !f.is_empty());
    let external_url = req
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(validate_external_url)
        .transpose()?;

    if !has_content && external_url.is_none() {
        return Err("Provide html, file_path, files, or url".into());
    }

    let Some(ws) = workspace.current() else {
        return Err("Workspace not configured. Please select a workspace folder first.".into());
    };

    let task_slug = ws
        .find_task(&req.task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Task not found: \"{}\"", req.task_id))?;
    let task = ws.get_task(&task_slug).map_err(|e| e.to_string())?.task;
    let task_id = if task.id.is_empty() {
        task.slug.clone()
    } else {
        task.id.clone()
    };

    let artifact_slug = req
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(slugify)
        .unwrap_or_else(|| slugify(&title));

    let (artifact, raw_path, export_path) = if has_content {
        let meta = save_files(&ws, &task.slug, &artifact_slug, &req)?;
        let artifact = TaskArtifact {
            slug: meta.slug.clone(),
            title: meta.title,
            url: None,
            description: meta.description,
            author: meta.author,
            created: Some(meta.created_at),
        };
        let raw_path = Some(format!("/artifacts/raw/{}/{}/", task.slug, artifact_slug));
        let export_path = Some(format!("/artifacts/export/{}/{}", task.slug, artifact_slug));
        (artifact, raw_path, export_path)
    } else {
        let artifact = TaskArtifact {
            slug: artifact_slug.clone(),
            title,
            url: external_url,
            description: req
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            author: req
                .author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            created: None,
        };
        (artifact, None, None)
    };

    let updated = ws
        .upsert_artifact(&task.slug, artifact.clone())
        .map_err(|e| e.to_string())?;
    let saved = updated
        .task
        .artifacts
        .into_iter()
        .find(|a| a.slug == artifact.slug)
        .unwrap_or(artifact);

    let path = saved
        .url
        .clone()
        .unwrap_or_else(|| format!("/artifacts/t/{}/{}", task.slug, saved.slug));

    Ok(PublishArtifactResult {
        artifact: saved,
        path,
        raw_path,
        export_path,
        task_slug: task.slug,
        task_id,
    })
}

/// Remove an artifact from a task and delete its workspace files.
pub fn delete(
    workspace: &SharedWorkspace,
    task_ref: &str,
    artifact_slug: &str,
) -> Result<Json, String> {
    let Some(ws) = workspace.current() else {
        return Err("Workspace not configured. Please select a workspace folder first.".into());
    };
    let (updated, removed) = ws
        .remove_artifact(task_ref, artifact_slug)
        .map_err(|e| e.to_string())?;
    delete_files(&ws, &updated.task.slug, artifact_slug);
    let task_id = if updated.task.id.is_empty() {
        updated.task.slug.clone()
    } else {
        updated.task.id.clone()
    };
    Ok(json!({
        "deleted": removed.is_some(),
        "taskSlug": updated.task.slug,
        "taskId": task_id,
        "slug": artifact_slug,
    }))
}

// --- Standalone HTML Export ---

static SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").expect("valid regex"));
static CSS_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"url\(\s*['"]?([^)'"\s]+)['"]?\s*\)"#).expect("valid regex"));
static LINK_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<link\b[^>]*>").expect("valid regex"));
static SCRIPT_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script\b([^>]*)>\s*</script>").expect("valid regex"));
static MEDIA_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<(?:img|source|video|audio|embed)\b[^>]*>").expect("regex"));
static SRC_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bsrc\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#).expect("regex"));
static END_STYLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</style").expect("valid regex"));
static END_SCRIPT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</script").expect("valid regex"));

fn is_external_ref(r: &str) -> bool {
    let t = r.trim();
    t.is_empty() || t.starts_with('#') || t.starts_with("//") || SCHEME_RE.is_match(t)
}

fn resolve_local(from_file: &str, reference: &str) -> Option<String> {
    if is_external_ref(reference) {
        return None;
    }
    let clean = reference.trim().split(['?', '#']).next()?.trim();
    if clean.is_empty() {
        return None;
    }
    let joined = if let Some(abs) = clean.strip_prefix('/') {
        abs.to_string()
    } else {
        match Path::new(from_file).parent().and_then(Path::to_str) {
            Some("") | None => clean.to_string(),
            Some(base) => format!("{base}/{clean}"),
        }
    };
    normalize_rel_path(&joined).ok()
}

fn get_attr(tag: &str, attr: &str) -> Option<String> {
    let pattern = format!(r#"(?i)\b{attr}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#);
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(tag)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))
        .map(|m| m.as_str().to_string())
}

fn data_uri(rel_path: &str, bytes: &[u8]) -> String {
    let mime = content_type(rel_path)
        .split(';')
        .next()
        .unwrap_or("application/octet-stream");
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime};base64,{b64}")
}

fn inline_css_urls(
    css: &str,
    css_file: &str,
    ws: &Workspace,
    task_slug: &str,
    artifact_slug: &str,
) -> String {
    CSS_URL_RE
        .replace_all(css, |caps: &regex::Captures<'_>| {
            let reference = &caps[1];
            if let Some(target) = resolve_local(css_file, reference)
                && let Some(bytes) = read_file(ws, task_slug, artifact_slug, &target)
            {
                return format!("url(\"{}\")", data_uri(&target, &bytes));
            }
            caps[0].to_string()
        })
        .into_owned()
}

/// Bundle an artifact (including local CSS, JS, and images) into a single
/// self-contained HTML file that can be downloaded and shared anywhere.
pub fn export_standalone_html(
    ws: &Workspace,
    task_slug: &str,
    meta: &ArtifactMeta,
) -> Result<String, String> {
    let entry_bytes = read_file(ws, task_slug, &meta.slug, &meta.entrypoint)
        .ok_or_else(|| format!("entrypoint {:?} missing", meta.entrypoint))?;
    let mut html =
        String::from_utf8(entry_bytes).map_err(|e| format!("entrypoint isn't valid UTF-8: {e}"))?;

    // 1. Inline local <link rel="stylesheet" href="..."> and icons
    html = LINK_TAG_RE
        .replace_all(&html, |caps: &regex::Captures<'_>| {
            let tag = &caps[0];
            let rel = get_attr(tag, "rel")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let Some(href) = get_attr(tag, "href") else {
                return tag.to_string();
            };
            if rel.split_whitespace().any(|r| r == "stylesheet") {
                if let Some(target) = resolve_local(&meta.entrypoint, &href)
                    && let Some(bytes) = read_file(ws, task_slug, &meta.slug, &target)
                    && let Ok(css) = String::from_utf8(bytes)
                {
                    let inlined = inline_css_urls(&css, &target, ws, task_slug, &meta.slug);
                    let safe = END_STYLE_RE.replace_all(&inlined, "<\\/style");
                    return format!("<style data-inlined-from=\"{target}\">\n{safe}\n</style>");
                }
            } else if (rel.contains("icon") || rel.contains("apple-touch-icon"))
                && let Some(target) = resolve_local(&meta.entrypoint, &href)
                && let Some(bytes) = read_file(ws, task_slug, &meta.slug, &target)
            {
                return tag.replacen(&href, &data_uri(&target, &bytes), 1);
            }
            tag.to_string()
        })
        .into_owned();

    // 2. Inline local <script ... src="..."></script>
    html = SCRIPT_TAG_RE
        .replace_all(&html, |caps: &regex::Captures<'_>| {
            let full = &caps[0];
            let attrs = &caps[1];
            let Some(src) = get_attr(full, "src") else {
                return full.to_string();
            };
            if let Some(target) = resolve_local(&meta.entrypoint, &src)
                && let Some(bytes) = read_file(ws, task_slug, &meta.slug, &target)
                && let Ok(js) = String::from_utf8(bytes)
            {
                let stripped = SRC_ATTR_RE.replace_all(attrs, "").trim().to_string();
                let safe = END_SCRIPT_RE.replace_all(&js, "<\\/script");
                let open = if stripped.is_empty() {
                    "<script>".to_string()
                } else {
                    format!("<script {stripped}>")
                };
                return format!("{open}\n{safe}\n</script>");
            }
            full.to_string()
        })
        .into_owned();

    // 3. Inline local src="..." on media elements
    html = MEDIA_TAG_RE
        .replace_all(&html, |caps: &regex::Captures<'_>| {
            let tag = &caps[0];
            let Some(src) = get_attr(tag, "src") else {
                return tag.to_string();
            };
            if let Some(target) = resolve_local(&meta.entrypoint, &src)
                && let Some(bytes) = read_file(ws, task_slug, &meta.slug, &target)
            {
                return tag.replacen(&src, &data_uri(&target, &bytes), 1);
            }
            tag.to_string()
        })
        .into_owned();

    Ok(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::tasks::CreateTask;

    #[test]
    fn slugify_turns_titles_into_url_slugs() {
        assert_eq!(slugify("Sidebar Navigation v2!"), "sidebar-navigation-v2");
        assert_eq!(slugify("   "), "artifact");
    }

    #[test]
    fn normalize_rel_path_rejects_traversal_and_dotfiles() {
        assert_eq!(
            normalize_rel_path("./assets/logo.png").unwrap(),
            "assets/logo.png"
        );
        assert!(normalize_rel_path("../escape.html").is_err());
        assert!(normalize_rel_path(".hidden").is_err());
    }

    #[test]
    fn inline_file_path_packs_single_html_and_directories() {
        let tmp = std::env::temp_dir().join(format!("tui-do-art-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("bundle/assets")).unwrap();
        std::fs::write(tmp.join("single.html"), "<h1>Hello</h1>").unwrap();
        std::fs::write(tmp.join("bundle/index.html"), "<link href='style.css'>").unwrap();
        std::fs::write(tmp.join("bundle/style.css"), "body{}").unwrap();
        std::fs::write(tmp.join("bundle/.hidden"), "ignored").unwrap();
        std::fs::write(tmp.join("bundle/assets/dot.png"), [0x89, 0x50, 0x4E, 0x47]).unwrap();

        let mut single_args = JsonObject::new();
        single_args.insert(
            "file_path".into(),
            Json::String(tmp.join("single.html").display().to_string()),
        );
        inline_file_path_arg(&mut single_args).unwrap();
        assert_eq!(single_args["html"], "<h1>Hello</h1>");
        assert!(!single_args.contains_key("file_path"));

        let mut dir_args = JsonObject::new();
        dir_args.insert(
            "file_path".into(),
            Json::String(tmp.join("bundle").display().to_string()),
        );
        inline_file_path_arg(&mut dir_args).unwrap();
        assert!(!dir_args.contains_key("file_path"));
        let files = dir_args["files"].as_object().unwrap();
        assert!(files.contains_key("index.html"));
        assert!(files.contains_key("style.css"));
        assert!(files.contains_key("assets/dot.png"));
        assert!(!files.contains_key(".hidden"));
        assert_eq!(files["assets/dot.png"]["encoding"], "base64");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn workspace_artifact_saves_and_exports_standalone_html() {
        let root = std::env::temp_dir().join(format!("tui-do-art-ws-{}", uuid::Uuid::new_v4()));
        let ws = Workspace::open(root.clone()).unwrap();
        let task = ws
            .create_task(CreateTask {
                title: "Design test".into(),
                ..CreateTask::default()
            })
            .unwrap()
            .task;

        let mut files = BTreeMap::new();
        files.insert(
            "index.html".into(),
            ArtifactFilePayload {
                content: r#"<!doctype html><html><head><link rel="stylesheet" href="./style.css"></head><body><img src="assets/dot.png"><script src="./app.js"></script></body></html>"#.into(),
                encoding: Some("utf8".into()),
            },
        );
        files.insert(
            "style.css".into(),
            ArtifactFilePayload {
                content: "body { background: url(assets/dot.png); }".into(),
                encoding: Some("utf8".into()),
            },
        );
        files.insert(
            "app.js".into(),
            ArtifactFilePayload {
                content: r#"console.log("hi </script>");"#.into(),
                encoding: Some("utf8".into()),
            },
        );
        files.insert(
            "assets/dot.png".into(),
            ArtifactFilePayload {
                content: base64::engine::general_purpose::STANDARD.encode([0x89, 0x50, 0x4E, 0x47]),
                encoding: Some("base64".into()),
            },
        );

        let meta = save_files(
            &ws,
            &task.slug,
            "sidebar",
            &PublishArtifactRequest {
                task_id: task.id.clone(),
                title: "Sidebar".into(),
                files: Some(files),
                ..PublishArtifactRequest::default()
            },
        )
        .unwrap();

        let exported = export_standalone_html(&ws, &task.slug, &meta).unwrap();
        assert!(exported.contains("<style data-inlined-from=\"style.css\">"));
        assert!(exported.contains("data:image/png;base64,"));
        assert!(exported.contains(r#"console.log("hi <\/script>");"#));
        assert!(!exported.contains(r#"href="./style.css""#));
        assert!(!exported.contains(r#"src="./app.js""#));

        delete_files(&ws, &task.slug, "sidebar");
        assert!(read_meta(&ws, &task.slug, "sidebar").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
