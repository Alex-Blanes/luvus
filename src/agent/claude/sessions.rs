use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::super::SessionInfo;

pub(in crate::agent) fn base() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    super::super::home().join(".claude")
}

pub(crate) fn project_dir(base: &Path, cwd: &Path) -> PathBuf {
    let encoded: String = cwd
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    base.join("projects").join(encoded)
}

fn newest_jsonl(dir: &Path) -> Option<(SystemTime, PathBuf, String)> {
    newest_jsonls(dir, 1).into_iter().next()
}

/// The `n` most recently written transcripts in one project folder, newest
/// first, as `(modified, path, session id)`.
fn newest_jsonls(dir: &Path, n: usize) -> Vec<(SystemTime, PathBuf, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(SystemTime, PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_string();
            let modified = entry.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, path, stem))
        })
        .collect();
    found.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
    found.truncate(n);
    found
}

/// Sessions the AGENTS history takes from each project folder (this fork).
/// One was not enough: the newest transcript in a folder is usually the agent
/// still running there, which the sidebar hides as live — and the conversation
/// you closed a moment before, one step older, never reached the list.
const RECENT_PER_PROJECT: usize = 3;

pub(in crate::agent) fn list(base: &Path, cwd: &Path) -> Vec<String> {
    let dir = project_dir(base, cwd);
    let mut found: Vec<(SystemTime, String)> = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let (Some(stem), Ok(modified)) = (
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string),
            entry.metadata().and_then(|metadata| metadata.modified()),
        ) else {
            continue;
        };
        found.push((modified, stem));
    }
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.into_iter().map(|(_, id)| id).collect()
}

pub(in crate::agent) fn latest(base: &Path, cwd: &Path) -> Option<String> {
    newest_jsonl(&project_dir(base, cwd)).map(|(_, _, id)| id)
}

/// Bytes read from each end of a transcript to name it. Claude writes its title
/// entries again as the file grows, so the newest one is always near the end.
const TITLE_WINDOW: u64 = 64 * 1024;

/// The newest conversations started in `cwd`, newest first, each with its title
/// (this fork). Subagent transcripts and sessions without a single prompt are
/// not conversations and are left out. Never reads a whole transcript.
pub(in crate::agent) fn conversations(
    base: &Path,
    cwd: &Path,
    limit: usize,
) -> Vec<(SessionInfo, Option<String>)> {
    newest_jsonls(&resolved_project_dir(base, cwd), usize::MAX)
        .into_iter()
        .filter(|(_, _, id)| !id.starts_with("agent-"))
        // shortcut: a folder whose newest transcripts are nearly all empty shows
        // fewer than `limit`, raise this if that ever happens for real.
        .take(limit * 4)
        .filter_map(|(updated, path, id)| {
            let title = transcript_title(&path)?;
            let session = SessionInfo {
                agent: "claude".to_string(),
                session_id: id,
                cwd: cwd.to_path_buf(),
                updated,
            };
            Some((session, title))
        })
        .take(limit)
        .collect()
}

/// The title of one conversation started in `cwd` (this fork).
pub(in crate::agent) fn title(base: &Path, cwd: &Path, session_id: &str) -> Option<String> {
    transcript_title(&resolved_project_dir(base, cwd).join(format!("{session_id}.jsonl")))?
}

/// Claude names the folder after its resolved cwd, while a workspace may be
/// open through a symlink. Windows is left as is: `canonicalize` would turn
/// the path into its `\\?\` form.
fn resolved_project_dir(base: &Path, cwd: &Path) -> PathBuf {
    let real = (!cfg!(windows)).then(|| cwd.canonicalize().ok()).flatten();
    project_dir(base, real.as_deref().unwrap_or(cwd))
}

/// A transcript's name: the one the user gave it, else Claude's own, else its
/// first prompt, else its last. `None` when it holds no conversation at all;
/// `Some(None)` when it does but its name is out of the two windows.
fn transcript_title(path: &Path) -> Option<Option<String>> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let tail = read_window(&mut file, len.saturating_sub(TITLE_WINDOW))?;
    let (mut custom, mut generated, mut last_prompt) = (None, None, None);
    // Claude writes `last-prompt` without a prompt in a session only its own
    // notifications ever spoke to.
    let mut unprompted = false;
    for line in tail.lines() {
        if !line.contains("-title\"") && !line.contains("\"last-prompt\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (slot, key) = match entry.get("type").and_then(serde_json::Value::as_str) {
            Some("custom-title") => (&mut custom, "customTitle"),
            Some("ai-title") => (&mut generated, "aiTitle"),
            Some("last-prompt") => (&mut last_prompt, "lastPrompt"),
            _ => continue,
        };
        let text = entry.get(key).and_then(serde_json::Value::as_str);
        if key == "lastPrompt" {
            unprompted = text.is_none();
        }
        if let Some(text) = text {
            *slot = one_line(text);
        }
    }
    let title = custom
        .or(generated)
        .or_else(|| {
            if len <= TITLE_WINDOW {
                first_prompt(&tail)
            } else {
                first_prompt(&read_window(&mut file, 0)?)
            }
        })
        .or(last_prompt);
    (title.is_some() || (len > TITLE_WINDOW && !unprompted)).then_some(title)
}

fn read_window(file: &mut std::fs::File, from: u64) -> Option<String> {
    use std::io::{Read, Seek};

    file.seek(std::io::SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(TITLE_WINDOW).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The first thing the user typed, skipping what Claude records as a user
/// message on its own (`<command-name>`, `<local-command-stdout>`, tool results).
fn first_prompt(text: &str) -> Option<String> {
    text.lines()
        .filter(|line| line.contains("\"type\":\"user\""))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| {
            entry.get("type").and_then(serde_json::Value::as_str) == Some("user")
                && entry.get("isMeta").and_then(serde_json::Value::as_bool) != Some(true)
        })
        .find_map(|entry| {
            let content = entry.get("message")?.get("content")?;
            let text = content.as_str().or_else(|| {
                content
                    .as_array()?
                    .iter()
                    .find_map(|part| part.get("text")?.as_str())
            })?;
            one_line(text).filter(|text| !text.starts_with('<'))
        })
}

/// `text` on a single line and no longer than any sidebar can show.
fn one_line(text: &str) -> Option<String> {
    let line: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    (!line.is_empty()).then_some(line)
}

fn transcript_cwd(path: &Path) -> Option<PathBuf> {
    use std::io::BufRead;

    let file = std::fs::File::open(path).ok()?;
    for line in std::io::BufReader::new(file)
        .lines()
        .take(30)
        .map_while(Result::ok)
    {
        if let Some(cwd) = json_string_field(&line, "cwd") {
            return Some(PathBuf::from(cwd));
        }
    }
    None
}

fn json_string_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

pub(in crate::agent) fn recent(base: &Path, limit: usize) -> Vec<SessionInfo> {
    let Ok(entries) = std::fs::read_dir(base.join("projects")) else {
        return Vec::new();
    };
    let mut directories: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata
                .is_dir()
                .then(|| Some((metadata.modified().ok()?, entry.path())))?
        })
        .collect();
    directories.sort_by_key(|directory| std::cmp::Reverse(directory.0));
    directories.truncate(limit);
    directories
        .into_iter()
        .flat_map(|(_, directory)| newest_jsonls(&directory, RECENT_PER_PROJECT))
        .filter_map(|(updated, path, id)| {
            Some(SessionInfo {
                agent: "claude".to_string(),
                session_id: id,
                cwd: transcript_cwd(&path)?,
                updated,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversations_are_titled_and_leave_out_what_is_not_one() {
        let root = std::env::temp_dir().join(format!("luvus-claude-convs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        #[cfg(unix)]
        let work = work.canonicalize().unwrap();
        let dir = project_dir(&root, &work);
        std::fs::create_dir_all(&dir).unwrap();
        let prompt = |text: &str| {
            serde_json::json!({"type":"user","message":{"role":"user","content":text}}).to_string()
        };
        let write = |id: &str, age: u64, lines: &[String]| {
            let path = dir.join(format!("{id}.jsonl"));
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - std::time::Duration::from_secs(age))
                .unwrap();
        };
        // Far larger than the two windows read from it: the title sits at the end.
        let filler = serde_json::json!({"type":"assistant","text":"x".repeat(4000)}).to_string();
        let mut long = vec![prompt("first words")];
        long.extend(std::iter::repeat_n(filler, 100));
        let mut titled = long.clone();
        titled.push(r#"{"type":"ai-title","aiTitle":"old name"}"#.into());
        titled.push(r#"{"type":"ai-title","aiTitle":"icono de la app"}"#.into());
        write("titled", 1, &titled);
        titled.push(r#"{"type":"custom-title","customTitle":"mine"}"#.into());
        titled.push(r#"{"type":"ai-title","aiTitle":"not mine"}"#.into());
        write("renamed", 2, &titled);
        write("untitled", 3, &long);
        write("nameless", 4, &long[1..]);
        write(
            "commands",
            5,
            &[
                r#"{"type":"user","isMeta":true,"message":{"content":"caveat"}}"#.into(),
                prompt("<command-name>/model</command-name>"),
                r#"{"type":"user","message":{"content":[{"type":"text","text":"two\nlines"}]}}"#
                    .into(),
            ],
        );
        write("empty", 6, &[r#"{"type":"mode","mode":"normal"}"#.into()]);
        let mut woken = vec![prompt("<task-notification>done</task-notification>")];
        woken.extend_from_slice(&long[1..]);
        woken.push(r#"{"type":"last-prompt","sessionId":"woken"}"#.into());
        write("woken", 6, &woken);
        write("agent-abc", 0, &[prompt("a subagent")]);

        let found: Vec<_> = conversations(&root, &work, 10)
            .into_iter()
            .map(|(session, title)| (session.session_id, title))
            .collect();
        let row = |id: &str, title: Option<&str>| (id.to_string(), title.map(str::to_string));
        assert_eq!(
            found,
            vec![
                row("titled", Some("icono de la app")),
                row("renamed", Some("mine")),
                row("untitled", Some("first words")),
                row("nameless", None),
                row("commands", Some("two lines")),
            ]
        );
        assert_eq!(conversations(&root, &work, 2).len(), 2);

        // A workspace open through a symlink finds the resolved folder's.
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&work, &link).unwrap();
            assert_eq!(conversations(&root, &link, 10).len(), found.len());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
