//! Images an agent looked at or sent, kept with its session so the apps can
//! show them beside the terminal, which can't draw them.
//!
//! An agent sees an image when it reads one (Claude's `Read`), when a tool
//! hands it one (a screenshot from a browser or the screen), and it sends
//! one to the user with Claude's `SendUserFile`. Every hook of a TUI-DO
//! session runs `tui-do-core hook` (see `hooks`), which on `PostToolUse`
//! saves those images in the session's media folder and adds a line for each
//! to the folder's `index.jsonl`. The session tells clients about each new
//! line (`sessionMedia`), and the API serves the list and the images.
//!
//! The image kept is the one the agent saw: a large one comes resized, as the
//! Claude app shows it too. Each is named after its content, so an image
//! seen again isn't kept twice. A session's images go when it's removed, and
//! any image after a week.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How long an image is kept if its session isn't removed.
pub const KEEP: Duration = crate::uploads::KEEP;
/// The largest image kept.
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;
/// The list of a session's images, one line each, in the order they came.
pub const INDEX: &str = "index.jsonl";

/// How an image came to the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The agent looked at it.
    Seen,
    /// The agent sent it to the user.
    Sent,
    /// Someone opened it from the terminal.
    Opened,
}

/// One image of a session, as the index keeps it and clients get it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// Its file in the session's media folder, named after its content.
    pub name: String,
    /// When it was kept (ISO 8601).
    pub at: String,
    pub kind: Kind,
    /// The tool it came through; none when it was opened from the terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The file it came from, as the agent named it; none for an image a
    /// tool made (a screenshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// What the agent said with an image it sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    #[serde(rename = "type")]
    pub media_type: String,
    /// In bytes.
    pub size: u64,
}

/// An image a hook's input carries or names, not saved yet.
#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub bytes: Vec<u8>,
    pub kind: Kind,
    pub source: Option<String>,
    pub caption: Option<String>,
}

/// The type and file extension of an image the apps can show, from its
/// first bytes; none for anything else.
pub fn image_type(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

/// The type of an image kept under this name.
pub fn type_of_name(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1 {
        "png" => Some("image/png"),
        "jpg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Whether a name can be one of a media folder's images: a plain file name,
/// so a request can't reach outside the folder.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && type_of_name(name).is_some()
}

/// The images a `PostToolUse` hook's input carries or names: the ones the
/// tool gave the model, and the image files Claude's `SendUserFile` sends.
pub fn found(input: &serde_json::Value) -> Vec<Found> {
    let tool = input["tool_name"].as_str().unwrap_or_default();
    let tool_input = &input["tool_input"];
    let cwd = input["cwd"].as_str().map(Path::new);
    let source = ["file_path", "path"]
        .iter()
        .find_map(|key| tool_input[key].as_str())
        .map(str::to_string);
    let mut blocks = Vec::new();
    image_blocks(&input["tool_response"], 0, &mut blocks);
    let mut images: Vec<Found> = blocks
        .into_iter()
        .map(|bytes| Found {
            bytes,
            kind: Kind::Seen,
            source: source.clone(),
            caption: None,
        })
        .collect();
    if tool == "SendUserFile" {
        let caption = tool_input["caption"]
            .as_str()
            .map(str::trim)
            .filter(|caption| !caption.is_empty())
            .map(str::to_string);
        let files = tool_input["files"].as_array().into_iter().flatten();
        for file in files.filter_map(serde_json::Value::as_str) {
            if let Some(bytes) = read_image(&resolve(file, cwd)) {
                images.push(Found {
                    bytes,
                    kind: Kind::Sent,
                    source: Some(file.to_string()),
                    caption: caption.clone(),
                });
            }
        }
    } else if images.is_empty()
        && tool == "view_image"
        && let Some(path) = &source
        && let Some(bytes) = read_image(&resolve(path, cwd))
    {
        // Codex's, which may hand its hook only the path
        images.push(Found {
            bytes,
            kind: Kind::Seen,
            source: source.clone(),
            caption: None,
        });
    }
    images
}

/// A path as the agent gave it, from the folder it works in.
fn resolve(path: &str, cwd: Option<&Path>) -> PathBuf {
    let path = crate::session::expand_home(path);
    match cwd {
        Some(cwd) if path.is_relative() => cwd.join(path),
        _ => path,
    }
}

/// The file at a path, if it's an image small enough to keep.
pub fn read_image(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    image_type(&bytes).is_some().then_some(bytes)
}

/// Collect the images in a tool's result, however deep, in the shapes the
/// agents hand their hooks.
fn image_blocks(value: &serde_json::Value, depth: usize, out: &mut Vec<Vec<u8>>) {
    if depth > 8 {
        return;
    }
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                image_blocks(item, depth + 1, out);
            }
        }
        serde_json::Value::Object(fields) => {
            if let Some(bytes) = image_block(value) {
                out.push(bytes);
                return;
            }
            for field in fields.values() {
                image_blocks(field, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// The image one block of a tool's result is, if it's one.
fn image_block(block: &serde_json::Value) -> Option<Vec<u8>> {
    let data = match block["type"].as_str() {
        // Claude's `Read`: `{ type, file: { base64, type } }`; a content
        // block, as Claude gives an MCP tool's: `{ type, source: { data } }`;
        // MCP's own: `{ type, data, mimeType }`
        Some("image") => block["file"]["base64"]
            .as_str()
            .or_else(|| block["source"]["data"].as_str())
            .or_else(|| block["data"].as_str())?,
        // OpenAI's, as Codex may give it: `{ type, image_url: "data:…" }`
        Some("input_image") => block["image_url"]
            .as_str()
            .or_else(|| block["image_url"]["url"].as_str())
            .and_then(data_url)?,
        // Claude's `Bash`, when what a command printed is an image
        _ if block["isImage"] == true => data_url(block["stdout"].as_str()?)?,
        _ => return None,
    };
    decode(data)
}

/// The base64 in a `data:` URL.
fn data_url(url: &str) -> Option<&str> {
    let (header, data) = url.trim().strip_prefix("data:")?.split_once(',')?;
    header.ends_with(";base64").then_some(data)
}

/// Base64 that's an image small enough to keep.
fn decode(data: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    if data.len() as u64 > MAX_BYTES / 3 * 4 + 4 {
        return None;
    }
    let data: String = data.split_ascii_whitespace().collect();
    let bytes = STANDARD
        .decode(&data)
        .or_else(|_| STANDARD_NO_PAD.decode(data.trim_end_matches('=')))
        .ok()?;
    image_type(&bytes).is_some().then_some(bytes)
}

/// The start of an image's name: the file it came from, else the tool. In
/// ASCII, so it's the same in every URL.
fn stem(source: Option<&str>, tool: Option<&str>) -> String {
    let from_file = source
        .and_then(|path| Path::new(path).file_stem())
        .map(|stem| stem.to_string_lossy().into_owned());
    // An MCP tool's own name, without its server's
    let from_tool = tool.map(|tool| tool.rsplit("__").next().unwrap_or(tool).to_lowercase());
    let raw = from_file.or(from_tool).unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        "image".into()
    } else {
        cleaned.into()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The name an image is kept under: where it came from, and its content.
pub fn name_for(image: &Found, tool: Option<&str>) -> Option<String> {
    let (_, ext) = image_type(&image.bytes)?;
    let hash = hex(&Sha256::digest(&image.bytes)[..6]);
    Some(format!(
        "{}-{hash}.{ext}",
        stem(image.source.as_deref(), tool)
    ))
}

/// Keep an image in a session's media folder and add it to the index.
/// Returns the item kept, or None when the folder has the same image. An
/// image the agent sends after it looked at it is said again, as sent, with
/// what the agent said with it; the index's last line for it is the one.
pub fn save(
    folder: &Path,
    image: &Found,
    tool: Option<&str>,
    at: i64,
) -> anyhow::Result<Option<Item>> {
    let (media_type, _) = image_type(&image.bytes).context("not an image")?;
    let name = name_for(image, tool).context("not an image")?;
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let path = folder.join(&name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(err) = file.write_all(&image.bytes) {
                // Half an image would stand in for the whole one from now on
                let _ = std::fs::remove_file(&path);
                return Err(err).with_context(|| format!("writing {}", path.display()));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let kept = list(folder).into_iter().find(|item| item.name == name);
            let news = image.kind == Kind::Sent
                && kept.is_none_or(|kept| kept.kind != Kind::Sent || kept.caption != image.caption);
            if !news {
                return Ok(None);
            }
        }
        Err(err) => return Err(err).with_context(|| format!("creating {}", path.display())),
    }
    let item = Item {
        name,
        at: crate::format::js::iso_string(at),
        kind: image.kind,
        tool: tool.map(str::to_string),
        source: image.source.clone(),
        caption: image.caption.clone(),
        media_type: media_type.to_string(),
        size: image.bytes.len() as u64,
    };
    let mut line = serde_json::to_string(&item)?;
    line.push('\n');
    // One write, so hooks running at once can't tear each other's lines
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join(INDEX))
        .and_then(|mut index| index.write_all(line.as_bytes()))
        .with_context(|| format!("adding {} to the index", item.name))?;
    Ok(Some(item))
}

/// What `tui-do-core hook` does with a `PostToolUse` hook's input: keep the
/// images in it. Never fails: a hook mustn't change what the agent does.
pub fn keep(folder: &Path, input: &serde_json::Value, at: i64) {
    let tool = input["tool_name"].as_str();
    let mut saved = false;
    for image in found(input) {
        saved |= matches!(save(folder, &image, tool, at), Ok(Some(_)));
    }
    if saved {
        crate::uploads::prune_folder(folder, KEEP);
    }
}

/// A session's images, in the order they came; one said again (sent after
/// it was seen) as it was said last, where it was said last. An image
/// that's gone (pruned) is left out.
pub fn list(folder: &Path) -> Vec<Item> {
    let Ok(index) = std::fs::read_to_string(folder.join(INDEX)) else {
        return Vec::new();
    };
    let mut names = std::collections::HashSet::new();
    let mut items: Vec<Item> = index
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Item>(line).ok())
        .filter(|item| valid_name(&item.name) && folder.join(&item.name).is_file())
        .filter(|item| names.insert(item.name.clone()))
        .collect();
    items.reverse();
    items
}

/// Delete a session's images.
pub fn remove(folder: &Path) {
    let _ = std::fs::remove_dir_all(folder);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A PNG's first bytes are enough to be taken for one.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR rest of a png";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0 rest of a jpeg";

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("media-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn post_tool_use(
        tool: &str,
        tool_input: serde_json::Value,
        response: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "hook_event_name": "PostToolUse",
            "cwd": "/work",
            "tool_name": tool,
            "tool_input": tool_input,
            "tool_response": response,
        })
    }

    #[test]
    fn an_image_claude_read_should_be_found_with_its_file() {
        let input = post_tool_use(
            "Read",
            json!({ "file_path": "/tmp/shots/home.png" }),
            json!({ "type": "image", "file": { "base64": b64(PNG), "type": "image/png", "originalSize": 31 } }),
        );
        assert_eq!(
            found(&input),
            [Found {
                bytes: PNG.to_vec(),
                kind: Kind::Seen,
                source: Some("/tmp/shots/home.png".into()),
                caption: None,
            }]
        );
    }

    #[test]
    fn a_screenshot_tool_s_images_should_be_found_in_every_shape() {
        // As Claude hands its hook an MCP tool's result
        let claude = post_tool_use(
            "mcp__claude-in-chrome__computer",
            json!({ "action": "screenshot" }),
            json!([
                { "type": "text", "text": "Here's the page" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": b64(PNG) } },
            ]),
        );
        let images = found(&claude);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bytes, PNG);
        assert_eq!(images[0].source, None);
        // MCP's own shape, and OpenAI's, deeper down
        let codex = post_tool_use(
            "mcp__shots__take",
            json!({}),
            json!({ "result": { "content": [
                { "type": "image", "data": b64(JPEG), "mimeType": "image/jpeg" },
                { "type": "input_image", "image_url": format!("data:image/png;base64,{}", b64(PNG)) },
            ] } }),
        );
        let images: Vec<_> = found(&codex).into_iter().map(|f| f.bytes).collect();
        assert_eq!(images, [JPEG.to_vec(), PNG.to_vec()]);
    }

    #[test]
    fn an_image_a_command_printed_should_be_found() {
        let input = post_tool_use(
            "Bash",
            json!({ "command": "cat shot.png | base64" }),
            json!({ "stdout": format!("data:image/png;base64,{}\n", b64(PNG)), "stderr": "", "isImage": true }),
        );
        assert_eq!(found(&input).len(), 1);
    }

    #[test]
    fn what_isn_t_an_image_should_be_left() {
        let text = post_tool_use(
            "Read",
            json!({ "file_path": "/work/notes.md" }),
            json!({ "type": "text", "file": { "content": "{\"type\":\"image\"}" } }),
        );
        assert!(found(&text).is_empty());
        // Said to be one, but it's a PDF
        let pdf = post_tool_use(
            "mcp__x__y",
            json!({}),
            json!([{ "type": "image", "data": b64(b"%PDF-1.7"), "mimeType": "image/png" }]),
        );
        assert!(found(&pdf).is_empty());
        let broken = post_tool_use(
            "Read",
            json!({}),
            json!({ "type": "image", "file": { "base64": "not base64!" } }),
        );
        assert!(found(&broken).is_empty());
    }

    #[test]
    fn images_sent_to_the_user_should_be_read_from_their_files() {
        let dir = temp();
        std::fs::write(dir.join("after.png"), PNG).expect("write");
        std::fs::write(dir.join("report.md"), "# Report").expect("write");
        let mut input = post_tool_use(
            "SendUserFile",
            json!({ "files": ["after.png", "report.md", "missing.png"], "caption": " Before vs after ", "status": "normal" }),
            json!({ "sent": 3 }),
        );
        input["cwd"] = dir.display().to_string().into();
        assert_eq!(
            found(&input),
            [Found {
                bytes: PNG.to_vec(),
                kind: Kind::Sent,
                source: Some("after.png".into()),
                caption: Some("Before vs after".into()),
            }]
        );
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn codex_s_view_image_should_read_the_file_when_it_hands_over_only_the_path() {
        let dir = temp();
        let path = dir.join("ui.jpg");
        std::fs::write(&path, JPEG).expect("write");
        let input = post_tool_use(
            "view_image",
            json!({ "path": path.display().to_string() }),
            json!("attached local image"),
        );
        let images = found(&input);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bytes, JPEG);
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn an_image_should_be_kept_once_and_listed() {
        let dir = temp();
        let folder = dir.join("task");
        let seen = Found {
            bytes: PNG.to_vec(),
            kind: Kind::Seen,
            source: Some("/tmp/Screen Shot 1.png".into()),
            caption: None,
        };
        let item = save(&folder, &seen, Some("Read"), 0)
            .expect("saves")
            .expect("new");
        assert!(item.name.starts_with("Screen-Shot-1-"), "{}", item.name);
        assert!(item.name.ends_with(".png"));
        assert_eq!(item.at, "1970-01-01T00:00:00.000Z");
        assert_eq!(item.media_type, "image/png");
        assert_eq!(item.size, PNG.len() as u64);
        assert_eq!(std::fs::read(folder.join(&item.name)).expect("kept"), PNG);
        // Seen again: nothing new
        assert_eq!(save(&folder, &seen, Some("Read"), 1).expect("saves"), None);

        let shot = Found {
            bytes: JPEG.to_vec(),
            kind: Kind::Seen,
            source: None,
            caption: None,
        };
        let second = save(&folder, &shot, Some("mcp__computer-use__screenshot"), 2)
            .expect("saves")
            .expect("new");
        assert!(second.name.starts_with("screenshot-"), "{}", second.name);
        assert!(second.name.ends_with(".jpg"));
        assert_eq!(list(&folder), [item.clone(), second.clone()]);

        // Pruned: no longer listed
        std::fs::remove_file(folder.join(&item.name)).expect("remove");
        assert_eq!(list(&folder), [second]);
        remove(&folder);
        assert!(list(&folder).is_empty());
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn an_image_sent_after_it_was_seen_should_be_said_again_as_sent() {
        let dir = temp();
        let seen = Found {
            bytes: PNG.to_vec(),
            kind: Kind::Seen,
            source: Some("/work/shots/home.png".into()),
            caption: None,
        };
        let other = Found {
            bytes: JPEG.to_vec(),
            kind: Kind::Seen,
            source: Some("/work/shots/menu.jpg".into()),
            caption: None,
        };
        let first = save(&dir, &seen, Some("Read"), 0)
            .expect("saves")
            .expect("new");
        save(&dir, &other, Some("Read"), 1).expect("saves");
        let sent = Found {
            kind: Kind::Sent,
            source: Some("shots/home.png".into()),
            caption: Some("After".into()),
            ..seen
        };
        let again = save(&dir, &sent, Some("SendUserFile"), 2)
            .expect("saves")
            .expect("news");
        assert_eq!(again.name, first.name);
        assert_eq!(again.kind, Kind::Sent);
        assert_eq!(again.caption.as_deref(), Some("After"));
        // Once, where it was said last
        let listed = list(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1], again);
        // The same again is no news; seen again doesn't take it back
        assert_eq!(
            save(&dir, &sent, Some("SendUserFile"), 3).expect("saves"),
            None
        );
        let seen_again = Found {
            kind: Kind::Seen,
            caption: None,
            ..sent
        };
        assert_eq!(
            save(&dir, &seen_again, Some("Read"), 4).expect("saves"),
            None
        );
        assert_eq!(list(&dir)[1].kind, Kind::Sent);
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn the_hook_should_keep_what_a_tool_showed_the_agent() {
        let dir = temp();
        let input = post_tool_use(
            "Read",
            json!({ "file_path": "/tmp/home.png" }),
            json!({ "type": "image", "file": { "base64": b64(PNG), "type": "image/png" } }),
        );
        keep(&dir, &input, 5);
        keep(&dir, &input, 6);
        let items = list(&dir);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tool.as_deref(), Some("Read"));
        assert_eq!(items[0].source.as_deref(), Some("/tmp/home.png"));
        assert_eq!(items[0].kind, Kind::Seen);
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    fn names_should_stay_inside_the_folder() {
        assert!(valid_name("home-0a1b2c3d4e5f.png"));
        assert!(!valid_name("../secret.png"));
        assert!(!valid_name(".hidden.png"));
        assert!(!valid_name("index.jsonl"));
        assert!(!valid_name("a/b.png"));
        assert!(!valid_name(""));
        assert_eq!(stem(Some("/tmp/..png"), None), "image");
        assert_eq!(
            stem(None, Some("mcp__chrome__take_screenshot")),
            "take_screenshot"
        );
        assert_eq!(
            stem(Some("~/Desktop/Ünïcode shot.PNG"), None),
            "n-code-shot"
        );
        assert_eq!(stem(None, None), "image");
    }

    #[test]
    fn item_should_say_its_fields_as_clients_read_them() {
        let item = Item {
            name: "home-0a1b2c3d4e5f.png".into(),
            at: "2026-12-02T08:00:00.000Z".into(),
            kind: Kind::Sent,
            tool: Some("SendUserFile".into()),
            source: Some("shots/home.png".into()),
            caption: Some("After".into()),
            media_type: "image/png".into(),
            size: 31,
        };
        assert_eq!(
            serde_json::to_value(&item).expect("json"),
            json!({
                "name": "home-0a1b2c3d4e5f.png",
                "at": "2026-12-02T08:00:00.000Z",
                "kind": "sent",
                "tool": "SendUserFile",
                "source": "shots/home.png",
                "caption": "After",
                "type": "image/png",
                "size": 31,
            })
        );
    }
}
