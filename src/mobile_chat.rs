//! Agent conversations for the phone (upstream `mobile.chat.*`, iOS PR #22086): the Claude Code or Codex
//! session a terminal's hooks bound to it (`surface.resume.set`) is read from its JSONL
//! transcript, in the wire shapes of upstream `CmuxAgentChat` (`ChatMessage`,
//! `ChatSessionDescriptor`, `ChatHistoryPage`, `ChatSessionEvent`).
//! Parsing follows upstream `ClaudeTranscriptParser`: one seq per transcript line, prose,
//! thoughts, tools folded with their result, Bash as a terminal capture, edits as file edits.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Agents whose transcript the host can read, by resume `kind`.
pub const AGENTS: &[&str] = &["claude", "codex"];

// `[Image: source: …]` names the host file of an image block, which the chat shows as an image.
const USER_NOISE_PREFIXES: &[&str] =
    &["<command-name>", "<local-command", "<system-reminder", "[Image: source: "];
const SUMMARY_ARGUMENT_KEYS: &[&str] = &[
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "command",
    "query",
    "url",
    "description",
    "prompt",
    "skill",
    "name",
];
// Upstream `TranscriptTextBudget` keeps phone payloads bounded the same way.
const MAX_BODY_CHARACTERS: usize = 64 * 1024;
const MAX_INPUT_DETAIL_CHARACTERS: usize = 4 * 1024;
const MAX_SUMMARY_ARGUMENT_CHARACTERS: usize = 120;
/// A transcript line longer than this (pasted images, huge tool output) is skipped unread.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Messages appended and earlier messages changed (a tool call got its result) by one read.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    pub appended: Vec<Value>,
    pub updated: Vec<Value>,
}

/// One agent transcript, read incrementally from the byte offset where the last read stopped.
#[derive(Default)]
pub struct ChatTranscript {
    codex: bool,
    pub turn_active: Option<bool>,
    /// Codex's last context and plan usage, see [`ChatTerminal::usage`].
    usage: Value,
    messages: Vec<Value>,
    pending: HashMap<String, Vec<usize>>,
    next_seq: i64,
    offset: u64,
    partial: Vec<u8>,
    last_timestamp: Option<String>,
}

impl ChatTranscript {
    pub fn for_agent(agent: &str) -> Self {
        Self { codex: agent == "codex", ..Self::default() }
    }

    /// Read what was written since the previous call; a file that shrank is read again whole.
    pub fn read_from(&mut self, path: &Path) -> std::io::Result<Change> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        if length < self.offset {
            *self = Self { codex: self.codex, ..Self::default() };
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::new();
        file.take(length - self.offset).read_to_end(&mut bytes)?;
        self.offset += bytes.len() as u64;
        Ok(self.feed(&bytes))
    }

    /// Parse complete lines of `bytes`, keeping a trailing partial line for the next call.
    pub fn feed(&mut self, bytes: &[u8]) -> Change {
        self.partial.extend_from_slice(bytes);
        let mut appended = Vec::new();
        let mut resolved = Vec::new();
        let mut start = 0;
        while let Some(end) = self.partial[start..].iter().position(|byte| *byte == b'\n') {
            let line = &self.partial[start..start + end];
            let seq = self.next_seq;
            self.next_seq += 1;
            if line.len() <= MAX_LINE_BYTES {
                if let Ok(root) = serde_json::from_slice::<Value>(line) {
                    let first = self.messages.len();
                    self.line(&root, seq, &mut resolved);
                    appended.extend(first..self.messages.len());
                }
            }
            start += end + 1;
        }
        self.partial.drain(..start);
        if self.partial.len() > MAX_LINE_BYTES {
            self.partial.clear();
        }
        let fresh: HashSet<usize> = appended.iter().copied().collect();
        let mut seen = HashSet::new();
        Change {
            appended: appended.iter().map(|&i| self.messages[i].clone()).collect(),
            updated: resolved
                .into_iter()
                .filter(|i| !fresh.contains(i) && seen.insert(*i))
                .map(|i| self.messages[i].clone())
                .collect(),
        }
    }

    /// `ChatHistoryPage`: the newest `limit` messages older than `before_seq`, oldest first.
    pub fn page(&self, before_seq: Option<i64>, limit: usize) -> Value {
        let older: Vec<&Value> = self
            .messages
            .iter()
            .filter(|message| before_seq.is_none_or(|before| seq_of(message) < before))
            .collect();
        let start = older.len().saturating_sub(limit);
        json!({"messages": older[start..], "has_more": start > 0})
    }

    fn line(&mut self, root: &Value, seq: i64, resolved: &mut Vec<usize>) {
        // Task-subagent traffic shares the file; its user lines are prompts nobody typed.
        if root["isSidechain"].as_bool() == Some(true) {
            return;
        }
        if let Some(stamp) = root["timestamp"].as_str() {
            self.last_timestamp = Some(wire_timestamp(stamp));
        }
        let timestamp = self
            .last_timestamp
            .clone()
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
        let line_id = root["uuid"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("line-{seq}"));
        if self.codex {
            self.codex_message(root, seq, &timestamp);
            return;
        }
        let content = &root["message"]["content"];
        let mut emitted = 0;
        let mut images = 0;
        match root["type"].as_str() {
            Some("user") if root["isMeta"].as_bool() != Some(true) => {
                if let Some(text) = content.as_str() {
                    self.user_prose(text, &line_id, &mut emitted, seq, &timestamp);
                }
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => self.user_prose(
                            block["text"].as_str().unwrap_or_default(),
                            &line_id,
                            &mut emitted,
                            seq,
                            &timestamp,
                        ),
                        Some("tool_result") => self.tool_result(block, resolved),
                        _ => {}
                    }
                    let role = if block["type"] == "image" { "user" } else { "agent" };
                    for _ in block_images(block) {
                        self.push(&line_id, &mut emitted, seq, role, &timestamp,
                            json!({"type": "image", "index": images}));
                        images += 1;
                    }
                }
            }
            Some("assistant") => {
                if let Some(text) = content.as_str() {
                    self.agent_text("prose", text, &line_id, &mut emitted, seq, &timestamp);
                }
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => self.agent_text(
                            "prose",
                            block["text"].as_str().unwrap_or_default(),
                            &line_id,
                            &mut emitted,
                            seq,
                            &timestamp,
                        ),
                        Some("thinking") => self.agent_text(
                            "thought",
                            block["thinking"].as_str().unwrap_or_default(),
                            &line_id,
                            &mut emitted,
                            seq,
                            &timestamp,
                        ),
                        Some("tool_use") => {
                            self.tool_use(block, &line_id, &mut emitted, seq, &timestamp)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// `info` and `rate_limits` are each absent from some reports: keep what was known.
    fn codex_usage(&mut self, payload: &Value) {
        if !self.usage.is_object() {
            self.usage = json!({});
        }
        let info = &payload["info"];
        if let (Some(used), Some(window)) = (
            info["last_token_usage"]["total_tokens"].as_f64(),
            info["model_context_window"].as_f64().filter(|window| *window > 0.0),
        ) {
            self.usage["context_percent"] = json!((used / window * 100.0).min(100.0));
        }
        let limits: Vec<Value> = ["primary", "secondary"]
            .into_iter()
            .filter_map(|name| {
                let window = &payload["rate_limits"][name];
                Some(json!({"minutes": window["window_minutes"].as_u64()?,
                    "percent": window["used_percent"].as_f64()?, "resets_at": window["resets_at"]}))
            })
            .collect();
        if !limits.is_empty() {
            self.usage["limits"] = json!(limits);
        }
    }

    // Use canonical messages only. Event mirrors duplicate replies, and tool output,
    // instructions and reasoning must never become chat bubbles.
    fn codex_message(&mut self, root: &Value, seq: i64, timestamp: &str) {
        if root["type"] == "event_msg" {
            match root["payload"]["type"].as_str() {
                Some("task_started") => self.turn_active = Some(true),
                Some("task_complete" | "turn_aborted") => self.turn_active = Some(false),
                Some("token_count") => self.codex_usage(&root["payload"]),
                _ => {}
            }
            return;
        }
        let mut emitted = 0;
        for (index, _) in generated_images(root).enumerate() {
            self.push(&format!("line-{seq}"), &mut emitted, seq, "agent", timestamp,
                json!({"type": "image", "index": index}));
        }
        let item = &root["payload"];
        if root["type"] != "response_item" || item["type"] != "message" {
            return;
        }
        let (user, kind) = match item["role"].as_str() {
            Some("user") => (true, "input_text"),
            Some("assistant") => (false, "output_text"),
            _ => return,
        };
        let Some(parts) = item["content"].as_array() else { return };
        let text = parts.iter()
            .filter(|part| part["type"] == kind)
            .filter_map(|part| part["text"].as_str())
            .filter(|text| !user || !["<user_instructions", "<environment_context", "<permissions",
                "<collaboration_mode", "<turn_aborted", "# AGENTS.md instructions", "<subagent_notification"]
                .iter().any(|prefix| text.trim_start().starts_with(prefix)))
            .collect::<Vec<_>>().join("\n");
        let id = format!("line-{seq}");
        if user {
            self.user_prose(&text, &id, &mut 0, seq, timestamp);
        } else {
            self.agent_text("prose", &text, &id, &mut 0, seq, timestamp);
        }
    }

    fn push(
        &mut self,
        line_id: &str,
        emitted: &mut usize,
        seq: i64,
        role: &str,
        timestamp: &str,
        kind: Value,
    ) -> usize {
        let id = if *emitted == 0 {
            line_id.to_owned()
        } else {
            format!("{line_id}#{emitted}")
        };
        *emitted += 1;
        self.messages.push(json!({
            "id": id, "seq": seq, "role": role, "timestamp": timestamp, "kind": kind,
        }));
        self.messages.len() - 1
    }

    fn user_prose(
        &mut self,
        text: &str,
        line_id: &str,
        emitted: &mut usize,
        seq: i64,
        timestamp: &str,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty()
            || USER_NOISE_PREFIXES
                .iter()
                .any(|prefix| trimmed.starts_with(prefix))
        {
            return;
        }
        let kind = json!({"type": "prose", "text": truncate(text, MAX_BODY_CHARACTERS)});
        self.push(line_id, emitted, seq, "user", timestamp, kind);
    }

    fn agent_text(
        &mut self,
        kind: &str,
        text: &str,
        line_id: &str,
        emitted: &mut usize,
        seq: i64,
        timestamp: &str,
    ) {
        if text.trim().is_empty() {
            return;
        }
        let kind = json!({"type": kind, "text": truncate(text, MAX_BODY_CHARACTERS)});
        self.push(line_id, emitted, seq, "agent", timestamp, kind);
    }

    fn tool_use(
        &mut self,
        block: &Value,
        line_id: &str,
        emitted: &mut usize,
        seq: i64,
        timestamp: &str,
    ) {
        let Some(name) = block["name"].as_str() else {
            return;
        };
        let input = &block["input"];
        let mut positions = Vec::new();
        for kind in tool_kinds(name, input) {
            positions.push(self.push(line_id, emitted, seq, "agent", timestamp, kind));
        }
        if let Some(call) = block["id"].as_str() {
            self.pending.insert(call.to_owned(), positions);
        }
    }

    fn tool_result(&mut self, block: &Value, resolved: &mut Vec<usize>) {
        let Some(positions) = block["tool_use_id"]
            .as_str()
            .and_then(|call| self.pending.remove(call))
        else {
            return;
        };
        let output = result_text(&block["content"]);
        let failed = block["is_error"].as_bool() == Some(true);
        for position in positions {
            let kind = &mut self.messages[position]["kind"];
            match kind["type"].as_str() {
                Some("terminal") => {
                    kind["is_running"] = json!(false);
                    if let Some(output) = &output {
                        kind["output"] = json!(truncate(output, MAX_BODY_CHARACTERS));
                        if let Some(code) = exit_code(output) {
                            kind["exit_code"] = json!(code);
                        }
                    }
                    if failed && kind.get("exit_code").is_none() {
                        kind["exit_code"] = json!(1);
                    }
                }
                Some("tool_use") => {
                    kind["status"] = json!(if failed { "failed" } else { "succeeded" });
                    if let Some(output) = &output {
                        kind["output"] = json!(truncate(output, MAX_BODY_CHARACTERS));
                    }
                }
                _ => continue,
            }
            resolved.push(position);
        }
    }
}

fn tool_kinds(name: &str, input: &Value) -> Vec<Value> {
    if name == "Bash" {
        if let Some(command) = input["command"].as_str() {
            return vec![json!({"type": "terminal", "command": command, "is_running": true})];
        }
    }
    if matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
        if let Some(edit) = file_edit(name, input) {
            return vec![edit];
        }
    }
    if name == "AskUserQuestion" {
        let questions: Vec<Value> = input["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|question| {
                let prompt = question["question"].as_str()?;
                let options: Vec<Value> = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        let label = option["label"].as_str()?;
                        Some(json!({"label": label, "detail": option["description"]}))
                    })
                    .collect();
                Some(json!({"type": "question", "prompt": prompt, "options": options}))
            })
            .collect();
        if !questions.is_empty() {
            return questions;
        }
    }
    let summary = SUMMARY_ARGUMENT_KEYS
        .iter()
        .find_map(|key| {
            input[*key]
                .as_str()
                .filter(|value| !value.trim().is_empty())
        })
        .map(|value| {
            let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
            format!(
                "{name} {}",
                truncate(&line, MAX_SUMMARY_ARGUMENT_CHARACTERS)
            )
        })
        .unwrap_or_else(|| name.to_owned());
    let mut kind =
        json!({"type": "tool_use", "tool_name": name, "summary": summary, "status": "running"});
    if !input.is_null() {
        kind["input_detail"] = json!(truncate(&input.to_string(), MAX_INPUT_DETAIL_CHARACTERS));
    }
    vec![kind]
}

/// Upstream `TranscriptDiffBuilder` in its simplest form: old lines removed, new lines added.
fn file_edit(name: &str, input: &Value) -> Option<Value> {
    let path = input["file_path"]
        .as_str()
        .or_else(|| input["notebook_path"].as_str())?;
    let pairs: Vec<(&str, &str)> = match name {
        "Write" => vec![("", input["content"].as_str().unwrap_or_default())],
        "MultiEdit" => input["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|edit| {
                (
                    edit["old_string"].as_str().unwrap_or_default(),
                    edit["new_string"].as_str().unwrap_or_default(),
                )
            })
            .collect(),
        _ => vec![(
            input["old_string"].as_str().unwrap_or_default(),
            input["new_string"]
                .as_str()
                .or_else(|| input["new_source"].as_str())
                .unwrap_or_default(),
        )],
    };
    let (mut additions, mut deletions, mut diff) = (0, 0, String::new());
    for (old, new) in pairs {
        for line in old.lines() {
            deletions += 1;
            diff.push_str(&format!("-{line}\n"));
        }
        for line in new.lines() {
            additions += 1;
            diff.push_str(&format!("+{line}\n"));
        }
    }
    let mut kind = json!({
        "type": "file_edit",
        "file_path": path,
        "operation": if name == "Write" { "write" } else { "edit" },
        "additions": additions,
        "deletions": deletions,
    });
    if !diff.is_empty() {
        kind["unified_diff"] = json!(truncate(&diff, MAX_BODY_CHARACTERS));
    }
    Some(kind)
}

fn result_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_owned());
    }
    let texts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter(|block| block["type"].as_str() == Some("text"))
        .filter_map(|block| block["text"].as_str())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn exit_code(output: &str) -> Option<i64> {
    let head: String = output.chars().take(200).collect();
    let rest = &head[head.find("Exit code")? + "Exit code".len()..];
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    let end = rest
        .char_indices()
        .find(|(index, c)| !(c.is_ascii_digit() || (*index == 0 && *c == '-')))
        .map_or(rest.len(), |(index, _)| index);
    rest[..end].parse().ok()
}

fn seq_of(message: &Value) -> i64 {
    message["seq"].as_i64().unwrap_or_default()
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Claude stamps milliseconds; upstream decodes plain ISO 8601 (`.iso8601`), so drop them.
fn wire_timestamp(stamp: &str) -> String {
    match (stamp.find('.'), stamp.rfind(['Z', '+'])) {
        (Some(dot), Some(zone)) if dot < zone => format!("{}{}", &stamp[..dot], &stamp[zone..]),
        _ => stamp.to_owned(),
    }
}

/// A session id is a single path component: Claude's UUIDs, never `..` or a separator.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Where Claude keeps a session: `<config>/projects/<cwd, every non-alphanumeric as '-'>/<id>.jsonl`,
/// else any project folder holding that id (the agent moved directory mid-session).
pub fn claude_transcript(
    config_dir: Option<&str>,
    cwd: Option<&str>,
    session_id: &str,
) -> Option<PathBuf> {
    if !valid_session_id(session_id) {
        return None;
    }
    let config = match config_dir {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".claude"),
    };
    let projects = config.join("projects");
    let file = format!("{session_id}.jsonl");
    if let Some(cwd) = cwd {
        let folder: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = projects.join(folder).join(&file);
        if path.is_file() {
            return Some(path);
        }
    }
    std::fs::read_dir(&projects)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&file))
        .find(|path| path.is_file())
}

/// Codex nests rollout files by local creation date. Match the complete UUID,
/// including for resumed threads whose current working directory changed.
fn codex_transcript(config: Option<&str>, id: &str) -> Option<PathBuf> {
    let uuid = uuid::Uuid::parse_str(id).ok()?;
    let home = config.map(PathBuf::from)
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".codex")))?;
    let root = home.join("sessions");
    let suffix = format!("-{uuid}.jsonl");
    let lookup = |dir: &Path| {
        std::fs::read_dir(dir).ok()?.flatten().find(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("rollout-") && name.ends_with(&suffix)
                && entry.file_type().is_ok_and(|ty| ty.is_file())
        }).map(|entry| entry.path())
    };
    // UUIDv7 encodes milliseconds. Try UTC first to avoid walking old sessions.
    if uuid.get_version_num() == 7 {
        let stamp = iso8601((uuid.as_u128() >> 80) as i64 / 1000);
        if let Some(path) = lookup(&root.join(stamp[..10].replace('-', "/"))) {
            return Some(path);
        }
    }
    fn dirs(root: &Path) -> impl Iterator<Item = PathBuf> {
        std::fs::read_dir(root).into_iter().flatten().flatten()
            .filter(|e| e.file_type().is_ok_and(|ty| ty.is_dir()))
            .map(|e| e.path())
    }
    dirs(&root).flat_map(|year| dirs(&year)).flat_map(|month| dirs(&month))
        .find_map(|day| lookup(&day))
}

/// One terminal running a readable agent session, as the GTK side reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatTerminal {
    pub session_id: String,
    pub agent: String,
    pub workspace_id: String,
    pub terminal_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub config_dir: Option<String>,
    /// `idle`, `working` or `needs_input` (upstream `ChatAgentState`).
    pub state: &'static str,
}

impl ChatTerminal {
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            session_id: value["session_id"].as_str()?.to_owned(),
            agent: value["agent"].as_str()?.to_owned(),
            workspace_id: value["workspace_id"].as_str()?.to_owned(),
            terminal_id: value["terminal_id"].as_str()?.to_owned(),
            // Claude animates a spinner glyph before its title; it is not a title change.
            title: value["title"]
                .as_str()
                .unwrap_or_default()
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .to_owned(),
            cwd: value["cwd"].as_str().map(str::to_owned),
            config_dir: value["config_dir"].as_str().map(str::to_owned),
            state: match value["state"].as_str() {
                Some("working") => "working",
                Some("needs_input") => "needs_input",
                _ => "idle",
            },
        })
    }

    pub fn transcript(&self) -> Option<PathBuf> {
        match self.agent.as_str() {
            "codex" => codex_transcript(self.config_dir.as_deref(), &self.session_id),
            "claude" => claude_transcript(
                self.config_dir.as_deref(),
                self.cwd.as_deref(),
                &self.session_id,
            ),
            _ => None,
        }
    }

    /// `{context_percent?, limits?: [{minutes, percent, resets_at}]}`: from the transcript for
    /// Codex, from what the status line kept for Claude. A window past its reset is dropped.
    pub fn usage(&self, transcript: &ChatTranscript, now: i64) -> Value {
        let mut usage = if self.agent == "claude" {
            cmux_platform::paths::agent_usage_file(&self.session_id)
                .and_then(|file| cmux_platform::filesystem::read_text_bounded(&file, 16 * 1024).ok())
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default()
        } else {
            transcript.usage.clone()
        };
        if let Some(limits) = usage.get_mut("limits").and_then(Value::as_array_mut) {
            limits.retain(|limit| limit["resets_at"].as_i64().is_none_or(|at| at > now));
        }
        usage
    }

    /// `ChatSessionDescriptor`; `since` and `last_activity_at` come from the transcript's mtime.
    pub fn descriptor(&self, last_activity: Option<&str>) -> Value {
        let mut state = Map::new();
        state.insert("state".into(), json!(self.state));
        if self.state != "idle" {
            state.insert(
                "since".into(),
                json!(last_activity.unwrap_or("1970-01-01T00:00:00Z")),
            );
        }
        let mut descriptor = json!({
            "session_id": self.session_id,
            "agent_kind": self.agent,
            "kind": "agent",
            "title": self.title,
            "workspace_id": self.workspace_id,
            "terminal_id": self.terminal_id,
            "state": state,
            "version": 0,
        });
        if let Some(cwd) = &self.cwd {
            descriptor["cwd"] = json!(cwd);
        }
        if let Some(at) = last_activity {
            descriptor["last_activity_at"] = json!(at);
        }
        descriptor
    }
}

/// A file's modification time as ISO 8601 UTC, for `last_activity_at`.
pub fn modified_at(path: &Path) -> Option<String> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let seconds = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(iso8601(seconds))
}

fn iso8601(seconds: i64) -> String {
    // Civil-from-days (Howard Hinnant), enough for a UTC stamp without a date crate.
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(values: &[Value]) -> Vec<u8> {
        values
            .iter()
            .map(|value| format!("{value}\n"))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    /// Prose, thinking and a Bash call become messages with one seq per line; the result folds in.
    fn claude_lines_become_messages_and_results_fold_in() {
        let mut transcript = ChatTranscript::default();
        let change = transcript.feed(&lines(&[
            json!({"type": "user", "uuid": "u1", "timestamp": "2026-10-27T17:00:00.123Z",
                "message": {"content": "liste les fichiers"}}),
            json!({"type": "assistant", "uuid": "a1", "timestamp": "2026-10-27T17:00:01.000Z",
            "message": {"content": [
                {"type": "thinking", "thinking": "je regarde"},
                {"type": "text", "text": "Je lance ls."},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}},
            ]}}),
        ]));
        let kinds: Vec<_> = change
            .appended
            .iter()
            .map(|m| m["kind"]["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["prose", "thought", "prose", "terminal"]);
        assert_eq!(change.appended[0]["role"], "user");
        assert_eq!(change.appended[0]["timestamp"], "2026-10-27T17:00:00Z");
        assert_eq!(change.appended[3]["id"], "a1#2");
        assert_eq!(change.appended[3]["seq"], 1);
        assert_eq!(change.appended[3]["kind"]["is_running"], true);

        let change = transcript.feed(&lines(&[json!({"type": "user", "uuid": "u2",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "a\nb"}]}})]));
        assert!(change.appended.is_empty());
        assert_eq!(change.updated.len(), 1);
        assert_eq!(change.updated[0]["id"], "a1#2");
        assert_eq!(change.updated[0]["kind"]["is_running"], false);
        assert_eq!(change.updated[0]["kind"]["output"], "a\nb");
    }

    #[test]
    /// A line split across two reads is parsed once complete; noise, meta and sidechain lines are skipped.
    fn partial_lines_wait_and_noise_is_skipped() {
        let mut transcript = ChatTranscript::default();
        let bytes = lines(&[
            json!({"type": "user", "message": {"content": "<command-name>/clear</command-name>"}}),
            json!({"type": "user", "isMeta": true, "message": {"content": "caveat"}}),
            json!({"type": "assistant", "isSidechain": true, "message": {"content": [{"type": "text", "text": "sub"}]}}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [{"type": "text", "text": "fini"}]}}),
        ]);
        let cut = bytes.len() - 10;
        assert_eq!(transcript.feed(&bytes[..cut]), Change::default());
        let change = transcript.feed(&bytes[cut..]);
        assert_eq!(change.appended.len(), 1);
        assert_eq!(change.appended[0]["seq"], 3);
        assert_eq!(change.appended[0]["kind"]["text"], "fini");
    }

    #[test]
    /// Edits carry line counts; generic tools a summary; a failed result marks the tool failed.
    fn edits_and_generic_tools() {
        let mut transcript = ChatTranscript::default();
        transcript.feed(&lines(&[
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "tool_use", "id": "e", "name": "Edit",
                    "input": {"file_path": "/p/a.rs", "old_string": "x\ny", "new_string": "z"}},
                {"type": "tool_use", "id": "g", "name": "Grep", "input": {"pattern": "fn  main"}},
            ]}}),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "g", "is_error": true, "content": [{"type": "text", "text": "boom"}]}]}}),
        ]));
        let page = transcript.page(None, 10);
        let edit = &page["messages"][0]["kind"];
        assert_eq!(edit["type"], "file_edit");
        assert_eq!(
            (edit["additions"].as_i64(), edit["deletions"].as_i64()),
            (Some(1), Some(2))
        );
        assert_eq!(edit["unified_diff"], "-x\n-y\n+z\n");
        let tool = &page["messages"][1]["kind"];
        assert_eq!(tool["summary"], "Grep fn main");
        assert_eq!(tool["status"], "failed");
        assert_eq!(tool["output"], "boom");
    }

    #[test]
    /// Pages walk back from the newest message; has_more says whether older ones remain.
    fn history_pages_walk_back() {
        let mut transcript = ChatTranscript::default();
        let values: Vec<Value> = (0..5)
            .map(|n| json!({"type": "assistant", "uuid": format!("a{n}"), "message": {"content": format!("m{n}")}}))
            .collect();
        transcript.feed(&lines(&values));
        let page = transcript.page(None, 2);
        assert_eq!(page["messages"][0]["kind"]["text"], "m3");
        assert_eq!(page["has_more"], true);
        let page = transcript.page(Some(3), 10);
        assert_eq!(page["messages"].as_array().unwrap().len(), 3);
        assert_eq!(page["has_more"], false);
    }

    #[test]
    /// The file is read from where the last read stopped, and again whole after it shrank.
    fn reads_resume_at_the_offset() {
        let dir = std::env::temp_dir().join(format!("cmux-chat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let line = |text: &str| {
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"content": text}})
            )
        };
        std::fs::write(&path, line("un")).unwrap();
        let mut transcript = ChatTranscript::default();
        assert_eq!(transcript.read_from(&path).unwrap().appended.len(), 1);
        std::fs::write(&path, line("un") + &line("deux")).unwrap();
        let change = transcript.read_from(&path).unwrap();
        assert_eq!(change.appended.len(), 1);
        assert_eq!(change.appended[0]["kind"]["text"], "deux");
        std::fs::write(&path, line("neuf")).unwrap();
        let change = transcript.read_from(&path).unwrap();
        assert_eq!(change.appended[0]["kind"]["text"], "neuf");
        assert_eq!(change.appended[0]["seq"], 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    /// The transcript sits in the cwd's project folder, found by id elsewhere; ids never escape it.
    fn transcript_path_follows_claude_layout() {
        let config = std::env::temp_dir().join(format!("cmux-claude-{}", std::process::id()));
        let folder = config.join("projects/-home-u-projets-mon-app");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("abc-1.jsonl"), "").unwrap();
        let config_dir = config.to_str();
        assert_eq!(
            claude_transcript(config_dir, Some("/home/u/projets/mon_app"), "abc-1"),
            Some(folder.join("abc-1.jsonl"))
        );
        assert_eq!(
            claude_transcript(config_dir, Some("/ailleurs"), "abc-1"),
            Some(folder.join("abc-1.jsonl"))
        );
        assert_eq!(claude_transcript(config_dir, None, "../abc-1"), None);
        std::fs::remove_dir_all(&config).unwrap();
    }

    #[test]
    fn descriptor_and_stamps() {
        let terminal = ChatTerminal::from_value(&json!({"session_id": "s", "agent": "claude",
            "workspace_id": "w", "terminal_id": "t", "title": "Claude", "state": "working"}))
        .unwrap();
        let descriptor = terminal.descriptor(Some("2026-10-27T17:00:00Z"));
        assert_eq!(
            descriptor["state"],
            json!({"state": "working", "since": "2026-10-27T17:00:00Z"})
        );
        assert_eq!(descriptor["agent_kind"], "claude");
        let spinning = ChatTerminal::from_value(&json!({"session_id": "s", "agent": "claude",
            "workspace_id": "w", "terminal_id": "t", "title": "◐ Suite du travail"}))
        .unwrap();
        assert_eq!(spinning.title, "Suite du travail");
        assert_eq!(iso8601(1_793_120_400), "2026-10-27T17:00:00Z");
        assert_eq!(exit_code("Exit code 127\nnot found"), Some(127));
        assert_eq!(exit_code("ok"), None);
        assert_eq!(
            wire_timestamp("2026-10-27T17:00:00.5+02:00"),
            "2026-10-27T17:00:00+02:00"
        );
    }
}

// Only the PNG returned with Codex's generation receipt. Never interpret paths
// in chat text or expose other tool images (for example desktop captures).
fn generated_images(root: &Value) -> impl Iterator<Item = &str> {
    let item = &root["payload"];
    let parts = item["output"].as_array().map(Vec::as_slice).unwrap_or_default();
    let generated = root["type"] == "response_item"
        && matches!(item["type"].as_str(), Some("function_call_output" | "custom_tool_call_output"))
        && parts.iter().any(|part| part["type"] == "input_text"
            && part["text"].as_str().is_some_and(|s| s.starts_with("Generated images are saved to ")));
    parts.iter().filter(move |p| generated && p["type"] == "input_image")
        .filter_map(|p| p["image_url"].as_str()?.strip_prefix("data:image/png;base64,"))
}

/// Base64 images of one Claude content block: the block itself (sent by the user) or those a
/// tool returned. Only the formats the preview can decode.
fn block_images(block: &Value) -> impl Iterator<Item = &str> {
    let returned = (block["type"] == "tool_result")
        .then(|| block["content"].as_array())
        .flatten();
    std::iter::once(block)
        .chain(returned.into_iter().flatten())
        .filter(|part| part["type"] == "image" && part["source"]["type"] == "base64")
        .filter(|part| {
            matches!(part["source"]["media_type"].as_str(), Some("image/png" | "image/jpeg"))
        })
        .filter_map(|part| part["source"]["data"].as_str())
}

/// Images of a Claude user line, in the order `ChatTranscript::line` numbers them.
fn claude_images(root: &Value) -> impl Iterator<Item = &str> {
    let shown = root["type"] == "user" && root["isMeta"] != true && root["isSidechain"] != true;
    let blocks = root["message"]["content"].as_array().filter(|_| shown);
    blocks.into_iter().flatten().flat_map(block_images)
}

/// Re-read just the requested line from a bound terminal. Keep base64 out of
/// both the timeline and subscription events, even for long-lived sessions.
pub fn image_page(path: &Path, seq: u64, index: usize, preview: bool, offset: usize) -> Option<Value> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::io::{BufRead, BufReader, Cursor};
    let mut file = BufReader::new(std::fs::File::open(path).ok()?);
    for _ in 0..seq {
        if file.skip_until(b'\n').ok()? == 0 { return None; }
    }
    let mut line = Vec::new();
    file.take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut line).ok()?;
    if line.last() != Some(&b'\n') { return None; }
    let root: Value = serde_json::from_slice(&line).ok()?;
    let encoded = generated_images(&root).chain(claude_images(&root)).nth(index)?;
    if preview {
        let bytes = STANDARD.decode(encoded).ok()?;
        let format = image::guess_format(&bytes).ok()?;
        let reader = image::ImageReader::with_format(Cursor::new(&bytes), format);
        let (w,h) = reader.into_dimensions().ok()?;
        if u64::from(w) * u64::from(h) > 16_000_000 { return None; }
        let bitmap = image::load_from_memory_with_format(&bytes, format).ok()?;
        let small = bitmap.thumbnail(640, 640).to_rgb8();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 86).encode_image(&small).ok()?;
        return Some(json!({"data": STANDARD.encode(jpeg), "more": false}));
    }
    const PAGE: usize = 1024 * 1024;
    let end = offset.saturating_add(PAGE).min(encoded.len());
    let data = encoded.get(offset..end).filter(|s| !s.is_empty())?;
    Some(json!({"data": data, "more": end < encoded.len()}))
}

#[cfg(test)]
mod codex_mobile_tests {
    use super::*;

    #[test]
    fn only_generated_pngs_have_a_card() {
        let mut transcript = ChatTranscript::for_agent("codex");
        let saved = "Generated images are saved to example";
        for (kind, marker, count) in [
            ("function_call_output", "screenshot", 0),
            ("custom_tool_call_output", "screenshot", 0),
            ("function_call_output", saved, 1),
            ("custom_tool_call_output", saved, 1),
        ] {
            let item = json!({"type":"response_item","payload":{"type":kind,
                "output":[{"type":"input_image","image_url":"data:image/png;base64,abcd"},
                    {"type":"input_text","text":marker}]}});
            let delta = transcript.feed(format!("{item}\n").as_bytes());
            assert_eq!(delta.appended.len(), count);
            if count == 1 {
                assert_eq!(delta.appended[0]["kind"], json!({"type":"image","index":0}));
            }
        }
    }

    #[test]
    fn codex_turns_are_visible_even_without_hooks() {
        let mut transcript = ChatTranscript::for_agent("codex");
        for (event, active) in [("task_started", true), ("turn_aborted", false),
            ("task_started", true), ("task_complete", false)] {
            let line = json!({"type":"event_msg","payload":{"type":event}});
            let delta = transcript.feed(format!("{line}\n").as_bytes());
            assert!(delta.appended.is_empty());
            assert_eq!(transcript.turn_active, Some(active));
        }
    }

    #[test]
    fn codex_usage_keeps_the_last_report_and_drops_a_reset_window() {
        let mut transcript = ChatTranscript::for_agent("codex");
        for payload in [
            json!({"type":"token_count","info":{"last_token_usage":{"total_tokens":50},"model_context_window":200},
                "rate_limits":{"primary":{"used_percent":82.0,"window_minutes":300,"resets_at":100},
                    "secondary":{"used_percent":31.0,"window_minutes":10080,"resets_at":900}}}),
            json!({"type":"token_count","info":null,"rate_limits":null}),
        ] {
            let line = json!({"type":"event_msg","payload":payload});
            transcript.feed(format!("{line}\n").as_bytes());
        }
        let terminal = ChatTerminal::from_value(&json!({"session_id":"s","agent":"codex",
            "workspace_id":"w","terminal_id":"t"})).unwrap();
        let week = json!({"minutes":10080,"percent":31.0,"resets_at":900});
        assert_eq!(terminal.usage(&transcript, 50)["limits"].as_array().unwrap().len(), 2);
        assert_eq!(terminal.usage(&transcript, 500), json!({"context_percent":25.0,"limits":[week]}));
    }
}
