//! Native agent hook installation and bounded session payload ingestion.
use super::{
    args::{ClaudeHookEvent, CodexHookEvent, JsonHookEvent, RovoHookEvent},
    socket_client::SocketClient,
    CliError,
};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

const MARKER: &str = "# cmux-gtk-claude-session-v1";

struct JsonProvider {
    name: &'static str,
    display: &'static str,
    binary: &'static str,
    directory: &'static str,
    directory_env: Option<&'static str>,
    environment: &'static [&'static str],
    file: &'static str,
    resume_prefix: &'static [&'static str],
    start_event: &'static str,
    prompt_event: Option<&'static str>,
    stop_event: &'static str,
    notification_event: Option<&'static str>,
    end_event: Option<&'static str>,
}

struct ResumeCommand<'a> {
    kind: &'a str,
    executable: &'a str,
    prefix: &'a [&'a str],
    environment: &'a [&'a str],
}

/// Claude's PermissionRequest hook timeout; the client deadline and the Feed wait end before it,
/// so a silent phone hands the decision back to Claude's own dialog (macOS keeps 120 s / 118 / 115).
const PERMISSION_HOOK_TIMEOUT_SECS: u64 = 125;
pub const PERMISSION_CLIENT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(118);
const PERMISSION_DECISION_WAIT_SECS: u64 = 115;

const CLAUDE_RESUME: ResumeCommand<'static> = ResumeCommand {
    kind: "claude",
    executable: "claude",
    prefix: &["--resume"],
    environment: &["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"],
};

const CODEX_RESUME: ResumeCommand<'static> = ResumeCommand {
    kind: "codex",
    executable: "codex",
    prefix: &["resume"],
    environment: &["CODEX_HOME"],
};

fn json_provider(name: &str) -> Option<JsonProvider> {
    Some(match name {
        "grok" => JsonProvider {
            name: "grok",
            display: "Grok",
            binary: "grok",
            directory: ".grok/hooks",
            directory_env: Some("GROK_HOME"),
            environment: &["GROK_HOME"],
            file: "cmux-session.json",
            resume_prefix: &["-r"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: Some("Notification"),
            // Grok emits SessionEnd at a turn boundary, so it must not clear durable identity.
            end_event: None,
        },
        "gemini" => JsonProvider {
            name: "gemini",
            display: "Gemini",
            binary: "gemini",
            directory: ".gemini",
            directory_env: None,
            environment: &[],
            file: "settings.json",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: Some("BeforeAgent"),
            stop_event: "AfterAgent",
            notification_event: None,
            end_event: Some("SessionEnd"),
        },
        "kiro" => JsonProvider {
            name: "kiro",
            display: "Kiro",
            binary: "kiro-cli",
            directory: ".kiro/agents",
            directory_env: Some("KIRO_HOME"),
            environment: &["KIRO_HOME"],
            file: "cmux.json",
            resume_prefix: &["chat", "--resume-id"],
            start_event: "agentSpawn",
            prompt_event: Some("userPromptSubmit"),
            stop_event: "stop",
            notification_event: None,
            end_event: None,
        },
        "antigravity" => JsonProvider {
            name: "antigravity",
            display: "Antigravity",
            binary: "agy",
            directory: ".gemini/config",
            directory_env: None,
            environment: &[],
            file: "hooks.json",
            resume_prefix: &["--conversation"],
            start_event: "SessionStart",
            prompt_event: Some("PreInvocation"),
            stop_event: "Stop",
            notification_event: Some("Notification"),
            // Antigravity reports SessionEnd at a turn boundary.
            end_event: None,
        },
        "hermes-agent" => JsonProvider {
            name: "hermes-agent",
            display: "Hermes Agent",
            binary: "hermes",
            directory: ".hermes",
            directory_env: Some("HERMES_HOME"),
            environment: &["HERMES_HOME"],
            file: "config.yaml",
            resume_prefix: &["--resume"],
            start_event: "on_session_start",
            prompt_event: Some("pre_llm_call"),
            stop_event: "post_llm_call",
            notification_event: Some("pre_approval_request"),
            end_event: Some("on_session_finalize"),
        },
        "kimi" => JsonProvider {
            name: "kimi",
            display: "Kimi Code",
            binary: "kimi",
            directory: ".kimi-code",
            directory_env: Some("KIMI_CODE_HOME"),
            environment: &["KIMI_CODE_HOME", "KIMI_SHARE_DIR"],
            file: "config.toml",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: Some("SessionEnd"),
        },
        "copilot" => JsonProvider {
            name: "copilot",
            display: "Copilot",
            binary: "copilot",
            directory: ".copilot",
            directory_env: Some("COPILOT_HOME"),
            environment: &["COPILOT_HOME"],
            file: "config.json",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: None,
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: Some("SessionEnd"),
        },
        "codebuddy" => JsonProvider {
            name: "codebuddy",
            display: "CodeBuddy",
            binary: "codebuddy",
            directory: ".codebuddy",
            directory_env: Some("CODEBUDDY_CONFIG_DIR"),
            environment: &["CODEBUDDY_CONFIG_DIR"],
            file: "settings.json",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: None,
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: Some("SessionEnd"),
        },
        "factory" => JsonProvider {
            name: "factory",
            display: "Factory",
            binary: "droid",
            directory: ".factory",
            directory_env: None,
            environment: &[],
            file: "settings.json",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: None,
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: Some("SessionEnd"),
        },
        "qoder" => JsonProvider {
            name: "qoder",
            display: "Qoder",
            binary: "qodercli",
            directory: ".qoder",
            directory_env: Some("QODER_CONFIG_DIR"),
            environment: &["QODER_CONFIG_DIR"],
            file: "settings.json",
            resume_prefix: &["--resume"],
            start_event: "SessionStart",
            prompt_event: None,
            stop_event: "Stop",
            notification_event: None,
            end_event: Some("SessionEnd"),
        },
        "opencode" => JsonProvider {
            name: "opencode",
            display: "OpenCode",
            binary: "opencode",
            directory: ".config/opencode",
            directory_env: Some("OPENCODE_CONFIG_DIR"),
            environment: &["OPENCODE_CONFIG_DIR"],
            file: "plugins/cmux-session.js",
            resume_prefix: &["--session"],
            start_event: "SessionStart",
            prompt_event: None,
            stop_event: "Stop",
            notification_event: None,
            end_event: Some("SessionEnd"),
        },
        "cursor" => JsonProvider {
            name: "cursor",
            display: "Cursor",
            binary: "cursor-agent",
            directory: ".cursor",
            directory_env: None,
            environment: &[],
            file: "hooks.json",
            resume_prefix: &["--resume"],
            start_event: "beforeSubmitPrompt",
            prompt_event: Some("beforeSubmitPrompt"),
            stop_event: "stop",
            notification_event: None,
            end_event: None,
        },
        "pi" => JsonProvider {
            name: "pi",
            display: "Pi",
            binary: "pi",
            directory: ".pi/agent",
            directory_env: Some("PI_CODING_AGENT_DIR"),
            environment: &["PI_CODING_AGENT_DIR"],
            file: "extensions/cmux-session.ts",
            resume_prefix: &["--session"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: Some("SessionEnd"),
        },
        "omp" => JsonProvider {
            name: "omp",
            display: "OMP",
            binary: "omp",
            directory: ".omp/agent",
            directory_env: Some("PI_CODING_AGENT_DIR"),
            environment: &["PI_CODING_AGENT_DIR", "PI_CONFIG_DIR"],
            file: "extensions/cmux-omp-session.ts",
            resume_prefix: &["--session"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: None,
            end_event: None,
        },
        "campfire" => JsonProvider {
            name: "campfire",
            display: "Campfire",
            binary: "campfire",
            directory: ".campfire/agent",
            directory_env: Some("CAMPFIRE_CODING_AGENT_DIR"),
            environment: &["CAMPFIRE_CODING_AGENT_DIR"],
            file: "extensions/cmux-campfire-session.ts",
            resume_prefix: &["--session"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: Some("Notification"),
            end_event: None,
        },
        "amp" => JsonProvider {
            name: "amp",
            display: "Amp",
            binary: "amp",
            directory: ".config/amp",
            directory_env: None,
            environment: &[],
            file: "plugins/cmux-session.ts",
            resume_prefix: &["threads", "continue"],
            start_event: "SessionStart",
            prompt_event: Some("UserPromptSubmit"),
            stop_event: "Stop",
            notification_event: None,
            end_event: None,
        },
        "rovodev" => JsonProvider {
            name: "rovodev",
            display: "Rovo Dev",
            binary: "acli",
            directory: ".rovodev",
            directory_env: None,
            environment: &["CMUX_ROVODEV_SESSIONS_DIR"],
            file: "config.yml",
            resume_prefix: &["rovodev", "run", "--restore"],
            start_event: "on_tool_permission",
            prompt_event: Some("on_tool_permission"),
            stop_event: "on_complete",
            notification_event: None,
            end_event: None,
        },
        _ => return None,
    })
}

/// Quote one literal argument for a POSIX hook command, including embedded apostrophes.
fn shell_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Merge only cmux-owned handlers into supported session events, retaining user settings and hooks.
fn merge_claude_hooks(settings: &mut Value, binary: &Path) -> Result<(), CliError> {
    let object = settings
        .as_object_mut()
        .ok_or_else(|| CliError::Command("agent settings must be an object".into()))?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| CliError::Command("agent hooks must be an object".into()))?;
    for (event, command, timeout) in [
        ("SessionStart", "session-start", 10),
        ("UserPromptSubmit", "prompt-submit", 10),
        ("SessionEnd", "session-end", 10),
        ("Stop", "stop", 10),
        ("Notification", "notification", 10),
        ("PermissionRequest", "permission-request", PERMISSION_HOOK_TIMEOUT_SECS),
    ] {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| CliError::Command(format!("{event} hooks must be an array")))?;
        entries.retain_mut(|entry| {
            if let Some(handlers) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                let was_empty = handlers.is_empty();
                handlers.retain(|handler| {
                    !handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.ends_with(MARKER))
                });
                return was_empty || !handlers.is_empty();
            }
            true
        });
        entries.push(json!({"hooks": [{"type": "command", "command": format!("{} hooks claude {} {}", shell_argument(&binary.to_string_lossy()), command, MARKER), "timeout": timeout}]}));
    }
    merge_status_line(object, binary);
    Ok(())
}

const STATUS_LINE: &str = " hooks status-line";

/// Claude Code reports plan limits only to its status line: ours keeps them for the phone, then
/// runs the one the user had, so what the terminal shows does not change.
fn merge_status_line(settings: &mut serde_json::Map<String, Value>, binary: &Path) {
    let line = settings
        .entry("statusLine")
        .or_insert_with(|| json!({"type": "command", "command": ""}));
    let Some(command) = line["command"].as_str() else {
        return;
    };
    let arguments = match command.split_once(STATUS_LINE) {
        Some((_, arguments)) if command.ends_with(MARKER) => arguments.to_owned(),
        _ if command.is_empty() => format!(" {MARKER}"),
        _ => format!(" --then {} {MARKER}", shell_argument(command)),
    };
    line["command"] = json!(format!(
        "{}{STATUS_LINE}{arguments}",
        shell_argument(&binary.to_string_lossy())
    ));
}

/// Usage in the shape the phone reads; what Claude did not report is left out, never zero.
fn claude_usage(payload: &Value) -> Value {
    let mut usage = json!({});
    if let Some(percent) = payload["context_window"]["used_percentage"].as_f64() {
        usage["context_percent"] = json!(percent);
    }
    let limits: Vec<Value> = [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(name, minutes)| {
            let window = &payload["rate_limits"][name];
            let percent = window["used_percentage"].as_f64()?;
            Some(json!({"minutes": minutes, "percent": percent, "resets_at": window["resets_at"]}))
        })
        .collect();
    if !limits.is_empty() {
        usage["limits"] = json!(limits);
    }
    usage
}

/// Save this session's usage, then hand the same input to the user's own status line.
pub fn status_line(then: Option<&str>) -> Result<(), CliError> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(1024 * 1024)
        .read_to_end(&mut input)
        .map_err(|error| CliError::Command(format!("read status line input: {error}")))?;
    // Never in the way of the user's status line: a failure here only leaves the phone without it.
    if std::env::var_os("CMUX_SURFACE_ID").is_some() {
        if let Ok(payload) = serde_json::from_slice::<Value>(&input) {
            let file = payload["session_id"]
                .as_str()
                .and_then(cmux_platform::paths::agent_usage_file);
            if let Some(file) = file {
                let text = claude_usage(&payload).to_string();
                if std::fs::read_to_string(&file).ok().as_ref() != Some(&text) {
                    let _ = file
                        .parent()
                        .map_or(Ok(()), cmux_platform::filesystem::create_private_directory)
                        .and_then(|_| cmux_platform::filesystem::atomic_write(&file, text.as_bytes()));
                }
            }
        }
    }
    let Some(command) = then else {
        return Ok(());
    };
    let failure = |error: std::io::Error| CliError::Command(format!("run status line: {error}"));
    let mut child = std::process::Command::new("sh")
        .args(["-c", command])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(failure)?;
    if let Some(mut stdin) = child.stdin.take() {
        // A status line may ignore its input and exit first.
        let _ = std::io::Write::write_all(&mut stdin, &input);
    }
    let status = child.wait().map_err(failure)?;
    std::process::exit(status.code().unwrap_or(1));
}

/// Install one provider or every detected provider without contacting GTK.
pub fn setup(agent: Option<&str>) -> Result<(), CliError> {
    match agent {
        Some("claude") => setup_claude(true),
        Some("codex") => setup_codex(true),
        Some("opencode") => setup_opencode(true),
        Some("cursor") => setup_cursor(true),
        Some("pi") => setup_pi(true),
        Some("omp") => setup_pi_style_extension("omp", true),
        Some("campfire") => setup_pi_style_extension("campfire", true),
        Some("amp") => setup_amp(true),
        Some("rovodev" | "rovo") => setup_rovodev(true),
        Some("hermes-agent" | "hermes") => setup_hermes(true),
        Some("kimi") => setup_kimi(true),
        Some(name) if json_provider(name).is_some() => setup_json_provider(name, true),
        Some(other) => Err(CliError::Command(format!(
            "unsupported hook provider: {other}"
        ))),
        None => {
            setup_claude(false)?;
            setup_codex(false)?;
            for provider in [
                "grok",
                "gemini",
                "kiro",
                "antigravity",
                "copilot",
                "codebuddy",
                "factory",
                "qoder",
            ] {
                setup_json_provider(provider, false)?;
            }
            setup_opencode(false)?;
            setup_cursor(false)?;
            setup_pi(false)?;
            setup_pi_style_extension("omp", false)?;
            setup_pi_style_extension("campfire", false)?;
            setup_amp(false)?;
            setup_rovodev(false)?;
            setup_hermes(false)?;
            setup_kimi(false)?;
            Ok(())
        }
    }
}

/// Install detected Claude session hooks without contacting GTK or modifying unsupported provider settings.
/// Read at most one MiB, merge idempotently, and atomically replace/sync the caller-selected config.
/// Refuse symlinks so an existing configuration link is never silently replaced.
fn setup_claude(explicit: bool) -> Result<(), CliError> {
    if cmux_platform::paths::find_command_on_path("claude").is_none() {
        if explicit {
            return Err(CliError::Command(
                "install the Claude CLI before installing its hooks".into(),
            ));
        }
        println!("Skipped Claude: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .ok_or_else(|| CliError::Command("cannot resolve Claude configuration directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Claude config directory: {error}")))?;
    let path = directory.join("settings.json");
    if path.is_symlink() {
        return Err(CliError::Command(
            "Claude settings is a symlink; configure hooks in its target explicitly".into(),
        ));
    }
    let mut settings = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|_| CliError::Command("Claude settings contains invalid JSON".into()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(CliError::Command(format!("read Claude settings: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    merge_claude_hooks(&mut settings, &binary)?;
    let encoded = serde_json::to_vec_pretty(&settings)
        .map_err(|error| CliError::Command(error.to_string()))?;
    if encoded.len() > 1024 * 1024 {
        return Err(CliError::Command(
            "merged Claude settings exceeds one MiB".into(),
        ));
    }
    cmux_platform::filesystem::atomic_write(&path, &encoded)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save Claude hooks: {error}")))?;
    println!(
        "Installed Claude session and notification hooks in {}",
        path.display()
    );
    Ok(())
}

/// Merge Codex's documented nested lifecycle-hook schema into its user hook file.
fn setup_codex(explicit: bool) -> Result<(), CliError> {
    if cmux_platform::paths::find_command_on_path("codex").is_none() {
        if explicit {
            return Err(CliError::Command(
                "install the Codex CLI before installing its hooks".into(),
            ));
        }
        println!("Skipped Codex: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
        .ok_or_else(|| CliError::Command("cannot resolve Codex configuration directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Codex config directory: {error}")))?;
    let path = directory.join("hooks.json");
    if path.is_symlink() {
        return Err(CliError::Command(
            "Codex hooks file is a symlink; configure hooks in its target explicitly".into(),
        ));
    }
    let mut settings = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|_| CliError::Command("Codex hooks contains invalid JSON".into()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(CliError::Command(format!("read Codex hooks: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    merge_codex_hooks(&mut settings, &binary)?;
    let encoded = serde_json::to_vec_pretty(&settings)
        .map_err(|error| CliError::Command(error.to_string()))?;
    if encoded.len() > 1024 * 1024 {
        return Err(CliError::Command(
            "merged Codex hooks exceeds one MiB".into(),
        ));
    }
    cmux_platform::filesystem::atomic_write(&path, &encoded)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save Codex hooks: {error}")))?;
    println!(
        "Installed Codex session and notification hooks in {}",
        path.display()
    );
    Ok(())
}

fn merge_codex_hooks(settings: &mut Value, binary: &Path) -> Result<(), CliError> {
    let object = settings
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Codex hooks must be an object".into()))?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Codex hooks.hooks must be an object".into()))?;
    for (event, command) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "prompt-submit"),
        ("SessionEnd", "session-end"),
        ("Stop", "stop"),
    ] {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| CliError::Command(format!("{event} hooks must be an array")))?;
        entries.retain_mut(|entry| {
            if let Some(handlers) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                handlers.retain(|handler| {
                    !handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(" hooks codex "))
                });
                return !handlers.is_empty();
            }
            true
        });
        entries.push(json!({"hooks": [{"type": "command", "command": format!("{} hooks codex {command}", shell_argument(&binary.to_string_lossy())), "timeout": 5}]}));
    }
    Ok(())
}

fn setup_json_provider(name: &str, explicit: bool) -> Result<(), CliError> {
    let provider = json_provider(name)
        .ok_or_else(|| CliError::Command(format!("unsupported hook provider: {name}")))?;
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(format!(
                "install the {} CLI before installing its hooks",
                provider.display
            )));
        }
        println!("Skipped {}: executable not found on PATH", provider.display);
        return Ok(());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Command("cannot resolve home directory".into()))?;
    let mut directory = provider
        .directory_env
        .and_then(std::env::var_os)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(provider.directory));
    if provider.name == "grok" && std::env::var_os("GROK_HOME").is_some() {
        directory.push("hooks");
    }
    if provider.name == "kiro" && std::env::var_os("KIRO_HOME").is_some() {
        directory.push("agents");
    }
    cmux_platform::filesystem::create_private_directory(&directory).map_err(|error| {
        CliError::Command(format!(
            "create {} config directory: {error}",
            provider.display
        ))
    })?;
    let path = directory.join(provider.file);
    if path.is_symlink() {
        return Err(CliError::Command(format!(
            "{} hook configuration is a symlink; configure its target explicitly",
            provider.display
        )));
    }
    let mut settings = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(text) => serde_json::from_str(&text).map_err(|_| {
            CliError::Command(format!("{} hooks contains invalid JSON", provider.display))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(CliError::Command(format!(
                "read {} hooks: {error}",
                provider.display
            )))
        }
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    merge_json_provider_hooks(&mut settings, &binary, &provider)?;
    let encoded = serde_json::to_vec_pretty(&settings)
        .map_err(|error| CliError::Command(error.to_string()))?;
    if encoded.len() > 1024 * 1024 {
        return Err(CliError::Command(format!(
            "merged {} hooks exceeds one MiB",
            provider.display
        )));
    }
    cmux_platform::filesystem::atomic_write(&path, &encoded)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save {} hooks: {error}", provider.display)))?;
    println!(
        "Installed {} session and notification hooks in {}",
        provider.display,
        path.display()
    );
    Ok(())
}

fn merge_json_provider_hooks(
    settings: &mut Value,
    binary: &Path,
    provider: &JsonProvider,
) -> Result<(), CliError> {
    if provider.name == "kiro" {
        return merge_kiro_hooks(settings, binary, provider);
    }
    if provider.name == "antigravity" {
        return merge_antigravity_hooks(settings, binary, provider);
    }
    let object = settings.as_object_mut().ok_or_else(|| {
        CliError::Command(format!("{} settings must be an object", provider.display))
    })?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            CliError::Command(format!("{} hooks must be an object", provider.display))
        })?;
    let mut events = vec![
        (provider.start_event, "session-start"),
        (provider.stop_event, "stop"),
    ];
    if let Some(event) = provider.prompt_event {
        events.push((event, "prompt-submit"));
    }
    if let Some(event) = provider.notification_event {
        events.push((event, "notification"));
    }
    if let Some(event) = provider.end_event {
        events.push((event, "session-end"));
    }
    let marker = format!(" hooks {} ", provider.name);
    for (event, command) in events {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| CliError::Command(format!("{event} hooks must be an array")))?;
        entries.retain_mut(|entry| {
            if let Some(handlers) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                handlers.retain(|handler| {
                    !handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(&marker))
                });
                return !handlers.is_empty();
            }
            true
        });
        entries.push(json!({"hooks": [{"type": "command", "command": format!("{} hooks {} {command}", shell_argument(&binary.to_string_lossy()), provider.name), "timeout": 10}]}));
    }
    Ok(())
}

fn merge_kiro_hooks(
    settings: &mut Value,
    binary: &Path,
    provider: &JsonProvider,
) -> Result<(), CliError> {
    let object = settings
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Kiro agent configuration must be an object".into()))?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Kiro hooks must be an object".into()))?;
    let marker = " hooks kiro ";
    for (event, command) in [
        (provider.start_event, "session-start"),
        (
            provider.prompt_event.expect("Kiro prompt event"),
            "prompt-submit",
        ),
        (provider.stop_event, "stop"),
    ] {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| CliError::Command(format!("Kiro {event} hooks must be an array")))?;
        entries.retain(|entry| {
            !entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains(marker))
        });
        entries.push(json!({
            "command": format!("{} hooks kiro {command}", shell_argument(&binary.to_string_lossy())),
            "timeout_ms": 5000,
        }));
    }
    object.entry("name").or_insert_with(|| json!("cmux"));
    object
        .entry("description")
        .or_insert_with(|| json!("cmux notification and lifecycle hooks for Kiro CLI."));
    object.entry("tools").or_insert_with(|| json!(["*"]));
    Ok(())
}

fn merge_antigravity_hooks(
    settings: &mut Value,
    binary: &Path,
    provider: &JsonProvider,
) -> Result<(), CliError> {
    let object = settings.as_object_mut().ok_or_else(|| {
        CliError::Command("Antigravity hook configuration must be an object".into())
    })?;
    let mut group = serde_json::Map::new();
    for (event, command) in [
        (provider.start_event, "session-start"),
        (
            provider.prompt_event.expect("Antigravity prompt event"),
            "prompt-submit",
        ),
        (provider.stop_event, "stop"),
        (
            provider
                .notification_event
                .expect("Antigravity notification event"),
            "notification",
        ),
    ] {
        group.insert(
            event.into(),
            json!([{
                "type": "command",
                "command": format!("{} hooks antigravity {command}", shell_argument(&binary.to_string_lossy())),
                "timeout": 10,
            }]),
        );
    }
    object.insert("cmux".into(), Value::Object(group));
    Ok(())
}

const OPENCODE_PLUGIN: &str = r#"// cmux-opencode-session-plugin-marker v1
import { spawnSync } from "node:child_process";

const cmux = __CMUX_BIN__;
function first(...values) {
  return values.find((value) => typeof value === "string" && value.trim())?.trim();
}
function send(command, context, event) {
  if (process.env.CMUX_OPENCODE_HOOKS_DISABLED === "1" || !process.env.CMUX_SURFACE_ID) return;
  const properties = event?.properties || {};
  const info = properties.info || {};
  const sessionId = first(info.id, properties.sessionID, properties.sessionId,
    properties.session_id, properties.session?.id, event?.sessionID, event?.sessionId);
  if (!sessionId) return;
  const payload = JSON.stringify({
    hook_event_name: command === "session-start" ? "SessionStart"
      : command === "session-end" ? "SessionEnd" : "Stop",
    session_id: sessionId,
    cwd: first(info.directory, properties.cwd, properties.directory, context?.directory, process.cwd()),
  });
  spawnSync(cmux, ["hooks", "opencode", command], {
    input: payload, encoding: "utf8", stdio: ["pipe", "ignore", "ignore"],
    timeout: 5000, env: process.env,
  });
}

const CMUXSessionRestore = async (context) => ({
  event: async ({ event }) => {
    const properties = event?.properties || {};
    switch (event?.type) {
      case "session.created": send("session-start", context, event); break;
      case "session.updated":
        send(properties.info?.time?.archived ? "session-end" : "session-start", context, event);
        break;
      case "session.status":
        if (properties.status?.type === "idle") send("stop", context, event);
        break;
      case "session.idle": send("stop", context, event); break;
      case "session.deleted": send("session-end", context, event); break;
    }
  },
});
export { CMUXSessionRestore };
export default CMUXSessionRestore;
"#;

fn setup_opencode(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("opencode").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install OpenCode before installing its hooks".into(),
            ));
        }
        println!("Skipped OpenCode: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("OPENCODE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/opencode"))
        })
        .ok_or_else(|| CliError::Command("cannot resolve OpenCode config directory".into()))?;
    let config_path = directory.join("opencode.json");
    let plugin_path = directory.join(provider.file);
    if config_path.is_symlink() || plugin_path.is_symlink() {
        return Err(CliError::Command(
            "OpenCode hook configuration is a symlink; configure its target explicitly".into(),
        ));
    }
    let mut config = match cmux_platform::filesystem::read_text_bounded(&config_path, 1024 * 1024) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|_| CliError::Command("OpenCode config contains invalid JSON".into()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(CliError::Command(format!("read OpenCode config: {error}"))),
    };
    let object = config
        .as_object_mut()
        .ok_or_else(|| CliError::Command("OpenCode config must be an object".into()))?;
    let plugins = object
        .entry("plugin")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| CliError::Command("OpenCode plugin must be an array".into()))?;
    let registration = "./plugins/cmux-session.js";
    if !plugins
        .iter()
        .any(|value| value.as_str() == Some(registration))
    {
        plugins.push(json!(registration));
    }
    let config_bytes =
        serde_json::to_vec_pretty(&config).map_err(|error| CliError::Command(error.to_string()))?;
    if config_bytes.len() > 1024 * 1024 {
        return Err(CliError::Command(
            "merged OpenCode config exceeds one MiB".into(),
        ));
    }
    let cmux = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let encoded_binary = serde_json::to_string(&cmux.to_string_lossy())
        .map_err(|error| CliError::Command(error.to_string()))?;
    let plugin = OPENCODE_PLUGIN.replace("__CMUX_BIN__", &encoded_binary);
    cmux_platform::filesystem::create_private_directory(
        plugin_path.parent().expect("plugin path has parent"),
    )
    .map_err(|error| CliError::Command(format!("create OpenCode plugin directory: {error}")))?;
    cmux_platform::filesystem::atomic_write(&plugin_path, plugin.as_bytes())
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&plugin_path))
        .map_err(|error| CliError::Command(format!("save OpenCode plugin: {error}")))?;
    cmux_platform::filesystem::atomic_write(&config_path, &config_bytes)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&config_path))
        .map_err(|error| CliError::Command(format!("save OpenCode config: {error}")))?;
    println!("Installed OpenCode hooks in {}", plugin_path.display());
    Ok(())
}

fn setup_cursor(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("cursor").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install Cursor Agent before installing its hooks".into(),
            ));
        }
        println!("Skipped Cursor: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(provider.directory))
        .ok_or_else(|| CliError::Command("cannot resolve Cursor config directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Cursor config directory: {error}")))?;
    let path = directory.join(provider.file);
    if path.is_symlink() {
        return Err(CliError::Command(
            "Cursor hooks is a symlink; configure its target explicitly".into(),
        ));
    }
    let mut settings = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|_| CliError::Command("Cursor hooks contains invalid JSON".into()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(CliError::Command(format!("read Cursor hooks: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let object = settings
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Cursor hooks must be an object".into()))?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Cursor hooks.hooks must be an object".into()))?;
    for (event, command) in [
        (provider.start_event, "prompt-submit"),
        (provider.stop_event, "stop"),
    ] {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| CliError::Command(format!("Cursor {event} hooks must be an array")))?;
        entries.retain(|entry| {
            !entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(" hooks cursor "))
        });
        entries.push(json!({"command": format!("{} hooks cursor {command}", shell_argument(&binary.to_string_lossy()))}));
    }
    object.insert("version".into(), json!(1));
    let encoded = serde_json::to_vec_pretty(&settings)
        .map_err(|error| CliError::Command(error.to_string()))?;
    if encoded.len() > 1024 * 1024 {
        return Err(CliError::Command(
            "merged Cursor hooks exceeds one MiB".into(),
        ));
    }
    cmux_platform::filesystem::atomic_write(&path, &encoded)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save Cursor hooks: {error}")))?;
    println!("Installed Cursor hooks in {}", path.display());
    Ok(())
}

const PI_STYLE_EXTENSION_TEMPLATE: &str = r#"// __MARKER__ v1
// Generated by cmux. Bridges a native extension lifecycle into the owning surface.
import { spawn } from "node:child_process";

const cmux = __CMUX_BINARY__;

function text(value) {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

// Feed text, as macOS: the newest assistant message of an agent_end event.
function lastAssistantMessage(event) {
  const messages = Array.isArray(event?.messages) ? event.messages : [];
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index];
    if (!message || message.role !== "assistant") continue;
    const content = Array.isArray(message.content)
      ? message.content.filter((part) => part?.type === "text").map((part) => part.text).join("\n")
      : message.content;
    const value = text(content);
    if (value) return value.slice(0, 16000);
  }
  return undefined;
}

function send(subcommand, hookEventName, event, context) {
  if (process.env["__DISABLE_ENV__"] === "1" || !process.env.CMUX_SURFACE_ID) return;
  __ROLE_GUARD__
  const sessionId = text(context?.sessionManager?.getSessionId?.());
  const cwd = text(context?.cwd) || process.cwd();
  if (!sessionId) return;
  const message = text(event?.message) || text(event?.reason);
  const payload = { session_id: sessionId, cwd, hook_event_name: hookEventName };
  if (message) payload.message = message;
  const prompt = text(event?.prompt);
  if (prompt) payload.prompt = prompt.slice(0, 16000);
  const reply = lastAssistantMessage(event);
  if (reply) payload.last_assistant_message = reply;
  try {
    const child = spawn(cmux, ["hooks", "__PROVIDER__", subcommand], {
      env: process.env, detached: true, stdio: ["pipe", "ignore", "ignore"],
    });
    const timer = setTimeout(() => child.kill(), 5000);
    timer.unref?.();
    child.on("error", () => clearTimeout(timer));
    child.on("exit", () => clearTimeout(timer));
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify(payload));
    child.unref();
  } catch (_) {}
}

export default function __EXPORT_NAME__(pi) {
  __STATE_DECLARATION__
  pi.on("session_start", (event, context) => { __START_SETUP__ send("session-start", "SessionStart", event, context); });
  pi.on("before_agent_start", (event, context) => { __EVENT_GUARD__ send("prompt-submit", "UserPromptSubmit", event, context); });
  pi.on("agent_end", (event, context) => { __EVENT_GUARD__ send("stop", "Stop", event, context); });
  __SHUTDOWN_HANDLER__
  __OBSERVER_REGISTRATION__
}
"#;

fn setup_pi(explicit: bool) -> Result<(), CliError> {
    setup_pi_style_extension("pi", explicit)
}

fn setup_pi_style_extension(name: &str, explicit: bool) -> Result<(), CliError> {
    let provider = json_provider(name).expect("static extension provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(format!(
                "install {} before installing its extension",
                provider.display
            )));
        }
        println!("Skipped {}: executable not found on PATH", provider.display);
        return Ok(());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Command("cannot resolve home directory".into()))?;
    let agent_directory = match name {
        "pi" => std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".pi/agent")),
        "omp" => std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let configured = std::env::var_os("PI_CONFIG_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(".omp"));
                if configured.is_absolute() {
                    configured.join("agent")
                } else {
                    home.join(configured).join("agent")
                }
            }),
        "campfire" => std::env::var_os("CAMPFIRE_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".campfire/agent")),
        _ => unreachable!("validated extension provider"),
    };
    let directory = agent_directory.join("extensions");
    cmux_platform::filesystem::create_private_directory(&directory).map_err(|error| {
        CliError::Command(format!(
            "create {} extensions directory: {error}",
            provider.display
        ))
    })?;
    let filename = Path::new(provider.file)
        .file_name()
        .expect("static extension provider filename");
    let path = directory.join(filename);
    if path.is_symlink() {
        return Err(CliError::Command(format!(
            "{} extension is a symlink; configure its target explicitly",
            provider.display
        )));
    }
    match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(existing)
            if !existing.is_empty()
                && !existing.contains(&format!("cmux-{name}-session-extension-marker")) =>
        {
            return Err(CliError::Command(format!(
                "{} extension exists without the cmux ownership marker",
                provider.display
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CliError::Command(format!(
                "read {} extension: {error}",
                provider.display
            )))
        }
    }
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let encoded_binary = serde_json::to_string(&binary.to_string_lossy())
        .map_err(|error| CliError::Command(error.to_string()))?;
    let (
        export_name,
        disable_env,
        role_guard,
        shutdown_handler,
        state_declaration,
        start_setup,
        event_guard,
        observer_registration,
    ) = match name {
        "pi" => (
            "cmuxPiSessionExtension",
            "CMUX_PI_HOOKS_DISABLED",
            "",
            "pi.on(\"session_shutdown\", (event, context) => send(\"session-end\", \"SessionEnd\", event, context));",
            // A dialog (confirm/select/input, e.g. ask_user_question) waits mid-turn without a
            // Stop, so announce it like macOS `publishPiQuestion`; the prompt text stays in Pi.
            r#"let dialogContext;
  const hookDialogs = (context) => {
    dialogContext = context;
    const ui = context?.hasUI ? context.ui : undefined;
    const key = Symbol.for("cmux.pi.cmux-dialog-hooks");
    if (!ui || ui[key]) return;
    const waiting = () => send("notification", "Notification", { message: "Waiting for your answer" }, dialogContext);
    for (const method of ["confirm", "select", "input"]) {
      const original = ui[method]?.bind(ui);
      if (!original) continue;
      ui[method] = (...args) => { waiting(); return original(...args); };
    }
    ui[key] = true;
  };"#,
            "hookDialogs(context);",
            "",
            "",
        ),
        "omp" => (
            "cmuxOmpSessionExtension",
            "CMUX_OMP_HOOKS_DISABLED",
            "",
            "",
            "let ownerSession; const owns = context => text(context?.sessionManager?.getSessionId?.()) === ownerSession;",
            "const id = text(context?.sessionManager?.getSessionId?.()); if (!ownerSession) ownerSession = id; if (!id || id !== ownerSession) return;",
            "if (!owns(context)) return;",
            r#"const adopt = (event, context) => {
    const id = text(context?.sessionManager?.getSessionId?.());
    if (!id || id === ownerSession) return;
    ownerSession = id;
    send("session-start", "SessionStart", event, context);
  };
  pi.on("session_switch", adopt);
  pi.on("session_branch", adopt);"#,
        ),
        "campfire" => (
            "cmuxCampfireSessionExtension",
            "CMUX_CAMPFIRE_HOOKS_DISABLED",
            "if (process.env.CAMPFIRE_SESSION_ROLE !== \"host\") return;",
            "",
            "let activeContext;",
            "activeContext = context;",
            "",
            r#"const bridge = globalThis[Symbol.for("campfire.observer.v1")];
  if (bridge?.listeners instanceof Set) {
    let observerWindow = Date.now();
    let observerDeliveries = 0;
    const listener = (event) => {
      if (!activeContext || !["join.requested", "permission.asked", "relay.error"].includes(event?.type)) return;
      const now = Date.now();
      if (now - observerWindow >= 1000) { observerWindow = now; observerDeliveries = 0; }
      if (observerDeliveries >= 8) return;
      observerDeliveries += 1;
      const detail = [text(event?.displayName), text(event?.capability), text(event?.reason)].filter(Boolean).join(" · ");
      send("notification", "Notification", { message: `${event.type}${detail ? `: ${detail}` : ""}`.slice(0, 8192) }, activeContext);
    };
    bridge.listeners.add(listener);
    pi.on("session_end", () => { activeContext = undefined; bridge.listeners.delete(listener); });
  }"#,
        ),
        _ => unreachable!("validated extension provider"),
    };
    let source = PI_STYLE_EXTENSION_TEMPLATE
        .replace("__CMUX_BINARY__", &encoded_binary)
        .replace(
            "__MARKER__",
            &format!("cmux-{name}-session-extension-marker"),
        )
        .replace("__DISABLE_ENV__", disable_env)
        .replace("__ROLE_GUARD__", role_guard)
        .replace("__PROVIDER__", name)
        .replace("__EXPORT_NAME__", export_name)
        .replace("__SHUTDOWN_HANDLER__", shutdown_handler)
        .replace("__STATE_DECLARATION__", state_declaration)
        .replace("__START_SETUP__", start_setup)
        .replace("__EVENT_GUARD__", event_guard)
        .replace("__OBSERVER_REGISTRATION__", observer_registration);
    cmux_platform::filesystem::atomic_write(&path, source.as_bytes())
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| {
            CliError::Command(format!("save {} extension: {error}", provider.display))
        })?;
    println!(
        "Installed {} lifecycle extension in {}",
        provider.display,
        path.display()
    );
    Ok(())
}

const AMP_EXTENSION_TEMPLATE: &str = r#"// cmux-amp-session-extension-marker v1
// Generated by cmux. Bridges Amp's native plugin lifecycle into the owning surface.
// @i-know-the-amp-plugin-api-is-wip-and-very-experimental-right-now
import { spawn } from "node:child_process";

const cmux = __CMUX_BINARY__;

function text(value) {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

export default function cmuxAmpSessionPlugin(amp) {
  const rootThread = amp?.thread;
  function send(subcommand, hookEventName, event, context) {
    if (process.env.CMUX_AMP_HOOKS_DISABLED === "1" || !process.env.CMUX_SURFACE_ID) return;
    const sessionId = text(event?.thread?.id) || text(context?.thread?.id) || text(rootThread?.id);
    const cwd = text(process.env.CMUX_AGENT_LAUNCH_CWD) || process.cwd();
    if (!sessionId) return;
    const message = text(event?.message) || text(event?.status);
    const payload = { session_id: sessionId, cwd, hook_event_name: hookEventName };
    if (message) payload.message = message;
    try {
      const child = spawn(cmux, ["hooks", "amp", subcommand], {
        env: process.env, detached: true, stdio: ["pipe", "ignore", "ignore"],
      });
      const timer = setTimeout(() => child.kill(), 5000);
      timer.unref?.();
      child.on("error", () => clearTimeout(timer));
      child.on("exit", () => clearTimeout(timer));
      child.stdin.on("error", () => {});
      child.stdin.end(JSON.stringify(payload));
      child.unref();
    } catch (_) {}
  }
  amp.on("session.start", (event, context) => send("session-start", "SessionStart", event, context));
  amp.on("agent.start", (event, context) => send("prompt-submit", "UserPromptSubmit", event, context));
  amp.on("agent.end", (event, context) => send("stop", "Stop", event, context));
}
"#;

fn setup_amp(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("amp").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install Amp before installing its plugin".into(),
            ));
        }
        println!("Skipped Amp: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/amp/plugins"))
        .ok_or_else(|| CliError::Command("cannot resolve Amp plugin directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Amp plugin directory: {error}")))?;
    let path = directory.join("cmux-session.ts");
    if path.is_symlink() {
        return Err(CliError::Command(
            "Amp plugin is a symlink; configure its target explicitly".into(),
        ));
    }
    match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(existing)
            if !existing.is_empty() && !existing.contains("cmux-amp-session-extension-marker") =>
        {
            return Err(CliError::Command(
                "Amp plugin exists without the cmux ownership marker".into(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(CliError::Command(format!("read Amp plugin: {error}"))),
    }
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let encoded_binary = serde_json::to_string(&binary.to_string_lossy())
        .map_err(|error| CliError::Command(error.to_string()))?;
    let source = AMP_EXTENSION_TEMPLATE.replace("__CMUX_BINARY__", &encoded_binary);
    cmux_platform::filesystem::atomic_write(&path, source.as_bytes())
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save Amp plugin: {error}")))?;
    println!("Installed Amp lifecycle plugin in {}", path.display());
    Ok(())
}

const HERMES_BEGIN: &str = "# cmux hooks hermes-agent begin";
const HERMES_END: &str = "# cmux hooks hermes-agent end";
const KIMI_BEGIN: &str = "# cmux-kimi-hooks-7c3a9f12-4e8b-4d2a-9f15-6b8c0d1e2a3f begin";
const KIMI_END: &str = "# cmux-kimi-hooks-7c3a9f12-4e8b-4d2a-9f15-6b8c0d1e2a3f end";

fn setup_hermes(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("hermes-agent").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install Hermes Agent before installing its hooks".into(),
            ));
        }
        println!("Skipped Hermes Agent: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("HERMES_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".hermes")))
        .ok_or_else(|| CliError::Command("cannot resolve Hermes configuration directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Hermes directory: {error}")))?;
    let path = directory.join("config.yaml");
    if path.is_symlink() {
        return Err(CliError::Command(
            "Hermes configuration is a symlink".into(),
        ));
    }
    let existing = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(CliError::Command(format!("read Hermes config: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let events = hermes_events(&binary);
    let merged = merge_hermes_hooks(&existing, &events)?;
    save_bounded_hook_file(&path, merged.as_bytes(), "Hermes config")?;
    merge_hermes_allowlist(&directory.join("shell-hooks-allowlist.json"), &events)?;
    println!(
        "Installed Hermes Agent lifecycle hooks in {}",
        path.display()
    );
    Ok(())
}

fn hermes_events(binary: &Path) -> Vec<(&'static str, String)> {
    [
        ("on_session_start", "session-start"),
        ("pre_llm_call", "prompt-submit"),
        ("post_llm_call", "stop"),
        ("pre_approval_request", "notification"),
        ("on_session_finalize", "session-end"),
    ]
    .into_iter()
    .map(|(event, command)| {
        let dispatch = format!(
            "{} hooks hermes-agent {command}",
            shell_argument(&binary.to_string_lossy())
        );
        (event, format!("sh -c {}", shell_argument(&dispatch)))
    })
    .collect()
}

fn merge_hermes_hooks(
    existing: &str,
    events: &[(&'static str, String)],
) -> Result<String, CliError> {
    let normalized = existing.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.lines().map(ToOwned::to_owned).collect();
    remove_marker_blocks(&mut lines, HERMES_BEGIN, HERMES_END)?;
    let hooks = lines
        .iter()
        .position(|line| !line.starts_with([' ', '\t']) && line.trim_start().starts_with("hooks:"));
    if let Some(hooks) = hooks {
        let suffix = lines[hooks]
            .trim_start()
            .strip_prefix("hooks:")
            .unwrap_or("")
            .trim();
        if !suffix.is_empty() && !suffix.starts_with("[]") && !suffix.starts_with("{}") {
            return Err(CliError::Command(
                "Hermes hooks must be a YAML mapping".into(),
            ));
        }
        if !suffix.is_empty() {
            lines[hooks] = "hooks:".into();
        }
        let hooks_end = ((hooks + 1)..lines.len())
            .find(|index| {
                !lines[*index].trim().is_empty() && !lines[*index].starts_with([' ', '\t'])
            })
            .unwrap_or(lines.len());
        let mut missing = Vec::new();
        let mut existing_events = Vec::new();
        for (event, command) in events {
            let found = ((hooks + 1)..hooks_end).find(|index| {
                lines[*index].starts_with("  ")
                    && !lines[*index].starts_with("    ")
                    && lines[*index].trim_start().starts_with(&format!("{event}:"))
            });
            if let Some(index) = found {
                existing_events.push((index, *event, command));
            } else {
                missing.push((*event, command));
            }
        }
        for (index, _, command) in existing_events.into_iter().rev() {
            let suffix = lines[index]
                .split_once(':')
                .map(|(_, value)| value.trim())
                .unwrap_or("");
            if !suffix.is_empty() && !suffix.starts_with("[]") && !suffix.starts_with("{}") {
                return Err(CliError::Command(
                    "Hermes event hooks must be YAML lists".into(),
                ));
            }
            lines[index] = format!(
                "  {}:",
                lines[index]
                    .trim()
                    .trim_end_matches(':')
                    .split(':')
                    .next()
                    .unwrap_or("")
            );
            lines.splice(
                index + 1..index + 1,
                [
                    format!("    {HERMES_BEGIN}"),
                    format!("    - command: {}", yaml_double_quoted(command)),
                    "      timeout: 5".into(),
                    format!("    {HERMES_END}"),
                ],
            );
        }
        if !missing.is_empty() {
            let mut block = vec![format!("  {HERMES_BEGIN}")];
            for (event, command) in missing {
                block.push(format!("  {event}:"));
                block.push(format!("    - command: {}", yaml_double_quoted(command)));
                block.push("      timeout: 5".into());
            }
            block.push(format!("  {HERMES_END}"));
            lines.splice(hooks + 1..hooks + 1, block);
        }
    } else {
        if lines.last().is_some_and(|line| !line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(HERMES_BEGIN.into());
        lines.push("hooks:".into());
        for (event, command) in events {
            lines.push(format!("  {event}:"));
            lines.push(format!("    - command: {}", yaml_double_quoted(command)));
            lines.push("      timeout: 5".into());
        }
        lines.push(HERMES_END.into());
    }
    Ok(lines.join("\n") + "\n")
}

fn remove_marker_blocks(lines: &mut Vec<String>, begin: &str, end: &str) -> Result<(), CliError> {
    let mut cursor = 0;
    while cursor < lines.len() {
        if lines[cursor].trim() != begin {
            cursor += 1;
            continue;
        }
        let relative = lines[cursor + 1..]
            .iter()
            .position(|line| line.trim() == end)
            .ok_or_else(|| CliError::Command(format!("unterminated cmux hook block: {begin}")))?;
        lines.drain(cursor..=cursor + 1 + relative);
    }
    Ok(())
}

fn merge_hermes_allowlist(path: &Path, events: &[(&str, String)]) -> Result<(), CliError> {
    if path.is_symlink() {
        return Err(CliError::Command("Hermes allowlist is a symlink".into()));
    }
    let mut value = match cmux_platform::filesystem::read_text_bounded(path, 1024 * 1024) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|_| CliError::Command("Hermes allowlist contains invalid JSON".into()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(CliError::Command(format!("read Hermes allowlist: {error}"))),
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| CliError::Command("Hermes allowlist must be an object".into()))?;
    let approvals = object
        .entry("approvals")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| CliError::Command("Hermes approvals must be an array".into()))?;
    approvals.retain(|entry| {
        !entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| command.contains(" hooks hermes-agent "))
    });
    approvals.extend(events.iter().map(|(event, command)| {
        json!({"event": event, "command": command, "approved_at": "1970-01-01T00:00:00Z"})
    }));
    let encoded =
        serde_json::to_vec_pretty(&value).map_err(|error| CliError::Command(error.to_string()))?;
    save_bounded_hook_file(path, &encoded, "Hermes allowlist")
}

fn setup_kimi(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("kimi").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install Kimi before installing its hooks".into(),
            ));
        }
        println!("Skipped Kimi Code: executable not found on PATH");
        return Ok(());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Command("cannot resolve home directory".into()))?;
    let directory = std::env::var_os("KIMI_CODE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("KIMI_SHARE_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home.join(".kimi-code"));
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Kimi directory: {error}")))?;
    let path = directory.join("config.toml");
    if path.is_symlink() {
        return Err(CliError::Command("Kimi configuration is a symlink".into()));
    }
    let existing = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(CliError::Command(format!("read Kimi config: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let merged = merge_kimi_hooks(&existing, &binary)?;
    save_bounded_hook_file(&path, merged.as_bytes(), "Kimi config")?;
    println!("Installed Kimi Code lifecycle hooks in {}", path.display());
    Ok(())
}

fn merge_kimi_hooks(existing: &str, binary: &Path) -> Result<String, CliError> {
    let normalized = existing.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.lines().map(ToOwned::to_owned).collect();
    remove_marker_blocks(&mut lines, KIMI_BEGIN, KIMI_END)?;
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.push(KIMI_BEGIN.into());
    for (event, command) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "prompt-submit"),
        ("Notification", "notification"),
        ("Stop", "stop"),
        ("SessionEnd", "session-end"),
    ] {
        let dispatch = format!(
            "{} hooks kimi {command}",
            shell_argument(&binary.to_string_lossy())
        );
        lines.extend([
            "[[hooks]]".into(),
            format!("event = \"{}\"", toml_string(event)),
            format!("command = \"{}\"", toml_string(&dispatch)),
            "timeout = 10".into(),
            String::new(),
        ]);
    }
    lines.push(KIMI_END.into());
    Ok(lines.join("\n") + "\n")
}

fn toml_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn save_bounded_hook_file(path: &Path, bytes: &[u8], label: &str) -> Result<(), CliError> {
    if bytes.len() > 1024 * 1024 {
        return Err(CliError::Command(format!("{label} exceeds one MiB")));
    }
    cmux_platform::filesystem::atomic_write(path, bytes)
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(path))
        .map_err(|error| CliError::Command(format!("save {label}: {error}")))
}

const ROVO_BEGIN: &str = "# cmux hooks rovodev begin";
const ROVO_END: &str = "# cmux hooks rovodev end";

fn yaml_double_quoted(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    )
}

fn rovo_event_lines(indent: &str, binary: &Path) -> Vec<String> {
    let prefix = shell_argument(&binary.to_string_lossy());
    [
        ("on_complete", "stop"),
        ("on_error", "stop"),
        ("on_tool_permission", "prompt-submit"),
    ]
    .into_iter()
    .flat_map(|(event, command)| {
        let hook = yaml_double_quoted(&format!("{prefix} hooks rovodev {command}"));
        [
            format!("{indent}- name: {event}"),
            format!("{indent}  commands:"),
            format!("{indent}    - command: {hook}"),
        ]
    })
    .collect()
}

fn merge_rovodev_hooks(existing: &str, binary: &Path) -> String {
    let normalized = existing.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(ToOwned::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut cursor = 0;
    while cursor < lines.len() {
        if lines[cursor].trim() != ROVO_BEGIN {
            cursor += 1;
            continue;
        }
        if let Some(relative) = lines[cursor + 1..]
            .iter()
            .position(|line| line.trim() == ROVO_END)
        {
            lines.drain(cursor..=cursor + 1 + relative);
        } else {
            cursor += 1;
        }
    }
    let root = lines
        .iter()
        .position(|line| !line.starts_with([' ', '\t']) && line.trim() == "eventHooks:");
    if let Some(root) = root {
        let root_end = ((root + 1)..lines.len())
            .find(|index| {
                !lines[*index].trim().is_empty() && !lines[*index].starts_with([' ', '\t'])
            })
            .unwrap_or(lines.len());
        let events = ((root + 1)..root_end)
            .find(|index| lines[*index].starts_with("  ") && lines[*index].trim() == "events:");
        if let Some(events) = events {
            let mut block = vec![format!("    {ROVO_BEGIN}")];
            block.extend(rovo_event_lines("    ", binary));
            block.push(format!("    {ROVO_END}"));
            lines.splice(events + 1..events + 1, block);
        } else {
            let mut block = vec![format!("  {ROVO_BEGIN}"), "  events:".into()];
            block.extend(rovo_event_lines("    ", binary));
            block.push(format!("  {ROVO_END}"));
            lines.splice(root + 1..root + 1, block);
        }
    } else {
        if lines.last().is_some_and(|line| !line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(ROVO_BEGIN.into());
        lines.push("eventHooks:".into());
        lines.push("  events:".into());
        lines.extend(rovo_event_lines("    ", binary));
        lines.push(ROVO_END.into());
    }
    lines.join("\n") + "\n"
}

fn setup_rovodev(explicit: bool) -> Result<(), CliError> {
    let provider = json_provider("rovodev").expect("static provider");
    if cmux_platform::paths::find_command_on_path(provider.binary).is_none() {
        if explicit {
            return Err(CliError::Command(
                "install Rovo Dev before installing its hooks".into(),
            ));
        }
        println!("Skipped Rovo Dev: executable not found on PATH");
        return Ok(());
    }
    let directory = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".rovodev"))
        .ok_or_else(|| CliError::Command("cannot resolve Rovo Dev config directory".into()))?;
    cmux_platform::filesystem::create_private_directory(&directory)
        .map_err(|error| CliError::Command(format!("create Rovo Dev config directory: {error}")))?;
    let path = directory.join("config.yml");
    if path.is_symlink() {
        return Err(CliError::Command(
            "Rovo Dev config is a symlink; configure its target explicitly".into(),
        ));
    }
    let existing = match cmux_platform::filesystem::read_text_bounded(&path, 1024 * 1024) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(CliError::Command(format!("read Rovo Dev config: {error}"))),
    };
    let binary = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
    let merged = merge_rovodev_hooks(&existing, &binary);
    if merged.len() > 1024 * 1024 {
        return Err(CliError::Command(
            "merged Rovo Dev config exceeds one MiB".into(),
        ));
    }
    cmux_platform::filesystem::atomic_write(&path, merged.as_bytes())
        .and_then(|_| cmux_platform::filesystem::sync_file_and_parent(&path))
        .map_err(|error| CliError::Command(format!("save Rovo Dev config: {error}")))?;
    println!("Installed Rovo Dev lifecycle hooks in {}", path.display());
    Ok(())
}

/// Consume a bounded native payload and persist its exact session identity without granting automatic trust.
/// Session-end clears only the matching checkpoint; commands, prompts and payload bodies are not logged.
pub fn claude_event(client: &mut SocketClient, event: ClaudeHookEvent) -> Result<(), CliError> {
    if matches!(event, ClaudeHookEvent::PermissionRequest) {
        // Fails open: any error leaves Claude's own permission dialog in charge.
        let output = claude_permission_request(client).unwrap_or_else(|_| "{}".into());
        println!("{output}");
        return Ok(());
    }
    let expected = match event {
        ClaudeHookEvent::SessionStart => "SessionStart",
        ClaudeHookEvent::PromptSubmit => "UserPromptSubmit",
        ClaudeHookEvent::SessionEnd => "SessionEnd",
        ClaudeHookEvent::Stop => "Stop",
        ClaudeHookEvent::Notification => "Notification",
        ClaudeHookEvent::PermissionRequest => unreachable!("handled above"),
    };
    let (payload, id, surface) = read_hook_payload(expected)?;
    report_hook(client, "claude", &payload, Some(&id), &surface);
    match event {
        ClaudeHookEvent::SessionStart => {
            set_agent_resume(client, &payload, &surface, &id, CLAUDE_RESUME)?;
            record_turn_baseline(&payload, &surface, &id);
        }
        ClaudeHookEvent::PromptSubmit => {
            // Catch up a binding whose SessionStart was missed (cmux closed at that moment).
            let _ = set_agent_resume(client, &payload, &surface, &id, CLAUDE_RESUME);
            record_turn_baseline(&payload, &surface, &id)
        }
        ClaudeHookEvent::SessionEnd => {
            if let Some(file) = cmux_platform::paths::agent_usage_file(&id) {
                let _ = std::fs::remove_file(file);
            }
            clear_agent_resume(client, &surface, &id)?
        }
        ClaudeHookEvent::PermissionRequest => {}
        ClaudeHookEvent::Stop | ClaudeHookEvent::Notification => {
            let (title_key, title_default, body_key, body_default) =
                if matches!(event, ClaudeHookEvent::Stop) {
                    (
                        "title",
                        "Claude response ready",
                        "last_assistant_message",
                        "Claude has finished responding.",
                    )
                } else {
                    (
                        "title",
                        "Claude needs attention",
                        "message",
                        "Claude needs your attention.",
                    )
                };
            let title = notification_text(&payload, title_key, title_default, 512)?;
            let body = notification_text(&payload, body_key, body_default, 8192)?;
            let (subtitle, body) = if matches!(event, ClaudeHookEvent::Notification) {
                (
                    notification_text(&payload, "notification_type", "", 1024)?,
                    summary_line(&body, ATTENTION_SUMMARY_CHARS),
                )
            } else {
                (
                    completed_subtitle(&payload),
                    summary_line(&body, COMPLETION_SUMMARY_CHARS),
                )
            };
            create_agent_notification(client, &surface, title, subtitle, body)?;
        }
    }
    Ok(())
}

/// Consume Codex's documented lifecycle payload and bind its native session identity.
pub fn codex_event(client: &mut SocketClient, event: CodexHookEvent) -> Result<(), CliError> {
    let expected = match event {
        CodexHookEvent::SessionStart => "SessionStart",
        CodexHookEvent::PromptSubmit => "UserPromptSubmit",
        CodexHookEvent::SessionEnd => "SessionEnd",
        CodexHookEvent::Stop => "Stop",
    };
    let (payload, id, surface) = read_hook_payload(expected)?;
    report_hook(client, "codex", &payload, Some(&id), &surface);
    match event {
        CodexHookEvent::SessionStart => {
            set_agent_resume(client, &payload, &surface, &id, CODEX_RESUME)?;
            record_turn_baseline(&payload, &surface, &id);
        }
        CodexHookEvent::PromptSubmit => {
            // Catch up a binding whose SessionStart was missed (cmux closed at that moment).
            let _ = set_agent_resume(client, &payload, &surface, &id, CODEX_RESUME);
            record_turn_baseline(&payload, &surface, &id)
        }
        CodexHookEvent::SessionEnd => clear_agent_resume(client, &surface, &id)?,
        CodexHookEvent::Stop => {
            let title = notification_text(&payload, "title", "Codex response ready", 512)?;
            let body = ["last_assistant_message", "message", "summary"]
                .iter()
                .find_map(|key| payload.get(*key).and_then(Value::as_str))
                .unwrap_or("Codex has finished responding.");
            let body = summary_line(
                &bounded_notification_text(body, 8192)?,
                COMPLETION_SUMMARY_CHARS,
            );
            let subtitle = completed_subtitle(&payload);
            create_agent_notification(client, &surface, title, subtitle, body)?;
        }
    }
    Ok(())
}

/// Handle the common nested JSON lifecycle contract used by several terminal agents.
pub fn json_provider_event(
    client: &mut SocketClient,
    provider_name: &str,
    event: JsonHookEvent,
) -> Result<(), CliError> {
    let provider = json_provider(provider_name)
        .ok_or_else(|| CliError::Command(format!("unsupported hook provider: {provider_name}")))?;
    let expected = match event {
        JsonHookEvent::SessionStart => provider.start_event,
        JsonHookEvent::PromptSubmit => provider
            .prompt_event
            .ok_or_else(|| CliError::Command("provider has no prompt-submit hook".into()))?,
        JsonHookEvent::SessionEnd => provider.end_event.ok_or_else(|| {
            CliError::Command("provider has no destructive session-end hook".into())
        })?,
        JsonHookEvent::Stop => provider.stop_event,
        JsonHookEvent::Notification => provider.notification_event.ok_or_else(|| {
            CliError::Command("provider has no separate notification hook".into())
        })?,
    };
    let (payload, id, surface) = read_hook_payload(expected)?;
    report_hook(client, provider_name, &payload, Some(&id), &surface);
    match event {
        JsonHookEvent::SessionStart => {
            set_agent_resume(
                client,
                &payload,
                &surface,
                &id,
                ResumeCommand {
                    kind: provider.name,
                    executable: provider.binary,
                    prefix: provider.resume_prefix,
                    environment: provider.environment,
                },
            )?;
            if provider.name != "opencode" {
                record_turn_baseline(&payload, &surface, &id);
            }
        }
        JsonHookEvent::PromptSubmit => {
            let resume = ResumeCommand {
                kind: provider.name,
                executable: provider.binary,
                prefix: provider.resume_prefix,
                environment: provider.environment,
            };
            if provider.name == "cursor" {
                set_agent_resume(client, &payload, &surface, &id, resume)?;
            } else {
                // Catch up a binding whose session start was missed (cmux closed at that moment).
                let _ = set_agent_resume(client, &payload, &surface, &id, resume);
            }
            record_turn_baseline(&payload, &surface, &id);
        }
        JsonHookEvent::SessionEnd => clear_agent_resume(client, &surface, &id)?,
        JsonHookEvent::Stop | JsonHookEvent::Notification => {
            let attention = matches!(event, JsonHookEvent::Notification);
            let default_title = if attention {
                format!("{} needs attention", provider.display)
            } else {
                format!("{} response ready", provider.display)
            };
            let title = hook_string(&payload, &["title"])
                .map(|text| bounded_notification_text(text, 512))
                .transpose()?
                .unwrap_or(default_title);
            let body = hook_string(
                &payload,
                &[
                    "last_assistant_message",
                    "message",
                    "summary",
                    "body",
                    "text",
                ],
            )
            .unwrap_or(if attention {
                "The agent needs your attention."
            } else {
                "The agent has finished responding."
            });
            let (subtitle, limit) = if attention {
                let subtitle = hook_string(&payload, &["notification_type", "notificationType"])
                    .map(|text| bounded_notification_text(text, 1024))
                    .transpose()?
                    .unwrap_or_default();
                (subtitle, ATTENTION_SUMMARY_CHARS)
            } else {
                (completed_subtitle(&payload), COMPLETION_SUMMARY_CHARS)
            };
            create_agent_notification(
                client,
                &surface,
                title,
                subtitle,
                summary_line(&bounded_notification_text(body, 8192)?, limit),
            )?;
        }
    }
    Ok(())
}

fn rovo_yaml_scalar(raw: &str) -> Option<String> {
    let value = raw.trim();
    if let Some(value) = value.strip_prefix('\'') {
        let mut result = String::new();
        let mut chars = value.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    result.push('\'');
                } else {
                    return Some(result);
                }
            } else {
                result.push(character);
            }
        }
        return None;
    }
    if let Some(value) = value.strip_prefix('"') {
        return value.split('"').next().map(ToOwned::to_owned);
    }
    Some(value.split(" #").next().unwrap_or(value).trim().to_owned())
}

fn rovo_sessions_root() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CMUX_ROVODEV_SESSIONS_DIR") {
        return Some(PathBuf::from(path));
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let config_path = home.join(".rovodev/config.yml");
    if let Ok(config) = cmux_platform::filesystem::read_text_bounded(&config_path, 1024 * 1024) {
        let mut in_sessions = false;
        for line in config.replace("\r\n", "\n").replace('\r', "\n").lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
            if indent == 0 {
                in_sessions = trimmed == "sessions:";
                continue;
            }
            if in_sessions && indent == 2 {
                if let Some(raw) = trimmed.strip_prefix("persistenceDir:") {
                    if let Some(value) = rovo_yaml_scalar(raw).filter(|value| !value.is_empty()) {
                        if value == "~" {
                            return Some(home);
                        }
                        if let Some(relative) = value.strip_prefix("~/") {
                            return Some(home.join(relative));
                        }
                        return Some(PathBuf::from(value));
                    }
                }
            }
        }
    }
    Some(home.join(".rovodev/sessions"))
}

fn normalized_existing_path(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().or_else(|| {
        path.is_absolute()
            .then(|| path.components().collect::<PathBuf>())
    })
}

fn infer_rovodev_session(cwd: &Path) -> Result<Option<String>, CliError> {
    let Some(root) = rovo_sessions_root() else {
        return Ok(None);
    };
    let Some(cwd) = normalized_existing_path(cwd) else {
        return Ok(None);
    };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(CliError::Command(format!(
                "read Rovo Dev sessions: {error}"
            )))
        }
    };
    let mut candidates = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= 256 {
            return Err(CliError::Command(
                "Rovo Dev session directory exceeds 256 entries".into(),
            ));
        }
        let entry = entry.map_err(|error| CliError::Command(error.to_string()))?;
        if !entry
            .file_type()
            .map_err(|error| CliError::Command(error.to_string()))?
            .is_dir()
        {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.is_empty()
            || id.len() > 1024
            || id.starts_with('-')
            || id.chars().any(char::is_control)
        {
            continue;
        }
        let metadata_path = entry.path().join("metadata.json");
        let metadata_text =
            match cmux_platform::filesystem::read_text_bounded(&metadata_path, 65536) {
                Ok(text) => text,
                Err(_) => continue,
            };
        let metadata: Value = match serde_json::from_str(&metadata_text) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(workspace) = hook_string(
            &metadata,
            &[
                "workspace_path",
                "workspacePath",
                "working_directory",
                "cwd",
            ],
        )
        .map(PathBuf::from)
        .and_then(|path| normalized_existing_path(&path)) else {
            continue;
        };
        if workspace != cwd {
            continue;
        }
        let modified = [metadata_path, entry.path().join("session_context.json")]
            .into_iter()
            .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
            .max()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, id));
    }
    candidates.sort_by(|left, right| right.cmp(left));
    Ok(candidates.into_iter().next().map(|(_, id)| id))
}

/// Rovo's lifecycle payload omits its durable session ID. Resolve the newest bounded metadata
/// candidate for the exact workspace before recording or notifying; unrelated sessions are ignored.
pub fn rovodev_event(client: &mut SocketClient, event: RovoHookEvent) -> Result<(), CliError> {
    let expected: &[&str] = match event {
        RovoHookEvent::PromptSubmit => &["on_tool_permission"],
        RovoHookEvent::Stop => &["on_complete", "on_error"],
    };
    let (payload, supplied_id, surface) = read_hook_payload_optional(expected)?;
    report_hook(client, "rovodev", &payload, supplied_id.as_deref(), &surface);
    let cwd = hook_string(&payload, &["cwd", "working_directory", "workingDirectory"])
        .filter(|cwd| Path::new(cwd).is_absolute());
    let inferred_id = match (supplied_id, cwd) {
        (Some(id), _) => Some(id),
        (None, Some(cwd)) => infer_rovodev_session(Path::new(cwd))?,
        (None, None) => None,
    };
    let Some(id) = inferred_id else {
        return Ok(());
    };
    set_agent_resume(
        client,
        &payload,
        &surface,
        &id,
        ResumeCommand {
            kind: "rovodev",
            executable: "acli",
            prefix: &["rovodev", "run", "--restore"],
            environment: &["CMUX_ROVODEV_SESSIONS_DIR"],
        },
    )?;
    if matches!(event, RovoHookEvent::PromptSubmit) {
        record_turn_baseline(&payload, &surface, &id);
    }
    if matches!(event, RovoHookEvent::Stop) {
        let body = hook_string(&payload, &["message", "summary", "error"])
            .unwrap_or("Rovo Dev has finished responding.");
        create_agent_notification(
            client,
            &surface,
            "Rovo Dev response ready".into(),
            completed_subtitle(&payload),
            summary_line(
                &bounded_notification_text(body, 8192)?,
                COMPLETION_SUMMARY_CHARS,
            ),
        )?;
    }
    Ok(())
}

/// Best effort: publish `agent.hook.<HookEventName>` to the app's event stream. Only identifiers
/// travel; an older app without `events.agent_hook` must not break the hook itself.
fn report_hook(
    client: &mut SocketClient,
    source: &str,
    payload: &Value,
    session: Option<&str>,
    surface: &str,
) {
    report_agent_hook(client, source, payload, session, surface);
    let _ = client.call("feed.push", json!({"event": feed_event(source, payload, session, surface)}));
}

fn report_agent_hook(
    client: &mut SocketClient,
    source: &str,
    payload: &Value,
    session: Option<&str>,
    surface: &str,
) {
    let name = hook_string(
        payload,
        &["hook_event_name", "hookEventName", "event_name", "eventName", "event"],
    );
    let _ = client.call(
        "events.agent_hook",
        json!({"source": source, "hook_event_name": name, "session_id": session,
            "surface_id": surface, "tool_name": hook_string(payload, &["tool_name", "toolName"])}),
    );
}

/// Claude's PermissionRequest (permissions, AskUserQuestion, ExitPlanMode): publish a pending
/// Feed request and wait for a phone decision while Claude shows its own dialog beside it
/// (measured 2026-10-27: an answer in the terminal goes through at once, the hook is abandoned).
fn claude_permission_request(client: &mut SocketClient) -> Result<String, CliError> {
    let (payload, id, surface) = read_hook_payload("PermissionRequest")?;
    report_agent_hook(client, "claude", &payload, Some(&id), &surface);
    let mut event = feed_event("claude", &payload, Some(&id), &surface);
    event["_opencode_request_id"] = json!(uuid::Uuid::new_v4().to_string());
    if let Some(suggestions) = payload.get("permission_suggestions") {
        event["permission_suggestions"] = suggestions.clone();
    }
    let result = client.call(
        "feed.push",
        json!({"event": event, "wait_timeout_seconds": PERMISSION_DECISION_WAIT_SECS}),
    )?;
    if result.get("status").and_then(Value::as_str) != Some("resolved") {
        return Ok("{}".into());
    }
    let decision = result.get("decision").cloned().unwrap_or(Value::Null);
    Ok(claude_decision_output(&payload, &decision).to_string())
}

/// Claude's PermissionRequest output for one Feed decision (macOS `renderAgentDecision`, claude).
fn claude_decision_output(payload: &Value, decision: &Value) -> Value {
    fn output(behavior: &str, message: Option<&str>, input: Option<Value>, permissions: Option<Value>) -> Value {
        let mut inner = json!({"behavior": behavior});
        if behavior == "deny" {
            inner["message"] = json!(message.unwrap_or("User denied permission via cmux Feed."));
        }
        if let Some(input) = input.filter(|input| input.as_object().is_some_and(|map| !map.is_empty())) {
            inner["updatedInput"] = input;
        }
        if let Some(permissions) = permissions.filter(|list| list.as_array().is_some_and(|list| !list.is_empty())) {
            inner["updatedPermissions"] = permissions;
        }
        json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": inner}})
    }
    let mode = decision.get("mode").and_then(Value::as_str);
    let tool_input = payload.get("tool_input").cloned();
    match decision.get("kind").and_then(Value::as_str) {
        Some("permission") => match mode {
            Some("deny") | None => output("deny", None, None, None),
            Some(mode) => {
                let permissions = matches!(mode, "always" | "all")
                    .then(|| payload.get("permission_suggestions").cloned())
                    .flatten();
                output("allow", None, None, permissions)
            }
        },
        Some("exit_plan") => {
            let feedback = decision
                .get("feedback")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            if let Some(feedback) = feedback {
                let message = format!("User rejected the plan via cmux Feed and wants this change: {feedback}");
                return output("deny", Some(&message), None, None);
            }
            match mode {
                Some("deny") | None => output("deny", Some("User rejected the plan via cmux Feed."), None, None),
                Some("ultraplan") => output(
                    "deny",
                    Some("User chose Ultraplan via cmux Feed. Refine this plan with Ultraplan on Claude Code on the web."),
                    None,
                    None,
                ),
                Some(mode) => {
                    let permissions = (mode == "autoAccept")
                        .then(|| json!([{"type": "setMode", "mode": "auto", "destination": "session"}]));
                    output("allow", None, tool_input, permissions)
                }
            }
        }
        Some("question") => {
            let mut input = tool_input.filter(Value::is_object).unwrap_or_else(|| json!({}));
            let questions = input.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
            let mut answers = serde_json::Map::new();
            let selections = decision.get("selections").and_then(Value::as_array).cloned().unwrap_or_default();
            for (index, selection) in selections.iter().filter_map(Value::as_str).enumerate() {
                let key = questions
                    .get(index)
                    .and_then(|question| question.get("question"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map_or_else(|| format!("Answer {}", index + 1), str::to_owned);
                answers.insert(key, json!(selection));
            }
            input["answers"] = Value::Object(answers);
            output("allow", None, Some(input), None)
        }
        _ => json!({}),
    }
}

/// The Feed event of one hook (macOS `feed.push`): prompt and last assistant message travel
/// in `tool_input`, as upstream's `enrichUserPromptSubmitFeedEvent`/`enrichStopFeedEvent`.
fn feed_event(source: &str, payload: &Value, session: Option<&str>, surface: &str) -> Value {
    let name = hook_string(
        payload,
        &["hook_event_name", "hookEventName", "event_name", "eventName", "event"],
    );
    let mut event = json!({"hook_event_name": name, "session_id": session, "_source": source,
        "surface_id": surface, "cwd": hook_string(payload, &["cwd"]),
        "tool_name": hook_string(payload, &["tool_name", "toolName"]),
        "message": hook_string(payload, &["message"])});
    let mut input = match payload.get("tool_input") {
        Some(Value::Object(input)) => input.clone(),
        _ => serde_json::Map::new(),
    };
    match name {
        Some("UserPromptSubmit") => {
            if let Some(prompt) = hook_string(payload, &["prompt", "user_prompt"]) {
                input.insert("prompt".into(), prompt.into());
            }
        }
        Some("Stop") => {
            let keys = ["last_assistant_message", "lastAssistantMessage", "assistant_response"];
            if let Some(reply) = hook_string(payload, &keys) {
                input.insert("reason".into(), reply.into());
            }
        }
        _ => {}
    }
    if !input.is_empty() {
        event["tool_input"] = Value::Object(input);
    }
    event
}

fn read_hook_payload(expected: &str) -> Result<(Value, String, String), CliError> {
    let (payload, id, surface) = read_hook_payload_optional(&[expected])?;
    let id = id.ok_or_else(|| CliError::Command("hook has no valid native session_id".into()))?;
    Ok((payload, id, surface))
}

fn read_hook_payload_optional(
    expected: &[&str],
) -> Result<(Value, Option<String>, String), CliError> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(65537)
        .read_to_end(&mut input)
        .map_err(|error| CliError::Command(error.to_string()))?;
    if input.len() > 65536 {
        return Err(CliError::Command("hook payload exceeds 65536 bytes".into()));
    }
    let payload: Value = serde_json::from_slice(&input)
        .map_err(|_| CliError::Command("invalid hook JSON".into()))?;
    let event_name = hook_string(
        &payload,
        &[
            "hook_event_name",
            "hookEventName",
            "event_name",
            "eventName",
            "event",
        ],
    );
    if !event_name.is_some_and(|event| expected.contains(&event)) {
        return Err(CliError::Command(
            "hook event does not match its payload".into(),
        ));
    }
    let id = hook_string(
        &payload,
        &[
            "session_id",
            "sessionId",
            "conversation_id",
            "conversationId",
            "session_key",
            "sessionKey",
        ],
    )
    .or_else(|| payload.get("session")?.get("id")?.as_str())
    .filter(|id| {
        !id.is_empty()
            && id.len() <= 1024
            && !id.starts_with('-')
            && !id.chars().any(char::is_control)
    })
    .map(ToOwned::to_owned);
    let surface = std::env::var("CMUX_SURFACE_ID")
        .ok()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or_else(|| CliError::Command("hook requires its originating CMUX_SURFACE_ID".into()))?;
    Ok((payload, id, surface))
}

/// Read one known scalar from the top-level payload or a documented provider envelope.
fn hook_string<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let objects = std::iter::once(payload).chain(
        ["notification", "data", "session", "context", "extra"]
            .iter()
            .filter_map(|key| payload.get(*key)),
    );
    for object in objects {
        for key in keys {
            if let Some(value) = object.get(*key).and_then(Value::as_str) {
                return Some(value);
            }
        }
    }
    None
}

/// Best-effort Git snapshot for the next `cmux diff --last-turn`; hook delivery remains usable
/// outside repositories and when a repository exceeds the baseline resource budget.
fn record_turn_baseline(payload: &Value, surface: &str, session: &str) {
    let Some(cwd) = hook_string(payload, &["cwd", "working_directory", "workingDirectory"])
        .filter(|cwd| Path::new(cwd).is_absolute())
    else {
        return;
    };
    let _ = super::diff::record_baseline(Path::new(cwd), surface, session);
}

fn set_agent_resume(
    client: &mut SocketClient,
    payload: &Value,
    surface: &str,
    id: &str,
    resume: ResumeCommand<'_>,
) -> Result<(), CliError> {
    let cwd = hook_string(payload, &["cwd", "working_directory", "workingDirectory"])
        .filter(|cwd| Path::new(cwd).is_absolute())
        .ok_or_else(|| CliError::Command("hook requires an absolute working directory".into()))?;
    let binary =
        cmux_platform::paths::find_command_on_path(resume.executable).ok_or_else(|| {
            CliError::Command(format!(
                "{} executable not found on PATH",
                resume.executable
            ))
        })?;
    let binary =
        std::path::absolute(binary).map_err(|error| CliError::Command(error.to_string()))?;
    let mut environment = serde_json::Map::new();
    for key in resume.environment {
        if let Ok(value) = std::env::var(key) {
            environment.insert((*key).into(), json!(value));
        }
    }
    let mut command = vec![shell_argument(&binary.to_string_lossy())];
    command.extend(
        resume
            .prefix
            .iter()
            .map(|argument| shell_argument(argument)),
    );
    command.push(shell_argument(id));
    client.call(
        "surface.resume.set",
        json!({"surface_id": surface, "kind": resume.kind,
            "command": command.join(" "),
            "checkpoint_id": id, "cwd": cwd, "environment": environment}),
    )?;
    Ok(())
}

fn clear_agent_resume(client: &mut SocketClient, surface: &str, id: &str) -> Result<(), CliError> {
    client.call(
        "surface.resume.clear",
        json!({"surface_id": surface, "checkpoint_id": id, "agent_pid": hook_agent_pid()}),
    )?;
    Ok(())
}

/// The agent that ran this hook: the parent process, or the grandparent when the agent
/// went through `sh -c`. The app compares its start with its own to spot a previous instance.
fn hook_agent_pid() -> Option<u32> {
    let parent = cmux_platform::process::stat("self")?.parent;
    let stat = cmux_platform::process::stat(&parent.to_string())?;
    Some(match stat.command.as_str() {
        "sh" | "bash" | "dash" | "zsh" => stat.parent,
        _ => parent,
    })
}

fn create_agent_notification(
    client: &mut SocketClient,
    surface: &str,
    title: String,
    subtitle: String,
    body: String,
) -> Result<(), CliError> {
    client.call(
        "notification.create_for_surface",
        json!({"surface_id":surface,"title":title,"subtitle":subtitle,"body":body}),
    )?;
    Ok(())
}

fn bounded_notification_text(text: &str, limit: usize) -> Result<String, CliError> {
    if text.contains('\0') {
        return Err(CliError::Command(
            "notification text must not contain NUL".into(),
        ));
    }
    if text.len() <= limit {
        return Ok(text.into());
    }
    let mut boundary = limit - 3;
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    Ok(format!("{}...", &text[..boundary]))
}

/// Fit native hook text into inbox limits at a UTF-8 boundary, with explicit visible truncation.
fn notification_text(
    payload: &Value,
    key: &str,
    default: &str,
    limit: usize,
) -> Result<String, CliError> {
    let text = match payload.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::String(text)) => text,
        _ => return Err(CliError::Command(format!("{key} must be a string"))),
    };
    bounded_notification_text(text, limit)
}

/// Upstream bounds: a completed turn shows 200 characters of the reply, an attention request 180.
const COMPLETION_SUMMARY_CHARS: usize = 200;
const ATTENTION_SUMMARY_CHARS: usize = 180;

/// A reply as one line, like upstream's `normalizedSingleLine` then `truncate`: whitespace runs
/// collapse to one space, and a longer text is cut to `max_chars` ending in "…".
fn summary_line(text: &str, max_chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut cut: String = line.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Upstream's completion subtitle: "Completed in <folder>", or "Completed" without a folder.
fn completed_subtitle(payload: &Value) -> String {
    hook_string(payload, &["cwd", "working_directory", "workingDirectory"])
        .map(|cwd| cwd.trim_end_matches('/'))
        .and_then(|cwd| cwd.rsplit('/').next())
        .filter(|name| !name.is_empty())
        .map_or_else(|| "Completed".into(), |name| format!("Completed in {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long multi-line reply becomes one bounded line, and the subtitle names the folder.
    #[test]
    fn completion_is_summarized_like_upstream() {
        let reply = format!("Done.\n\n**Checked**\n- tests {}", "x".repeat(300));
        let line = summary_line(&reply, COMPLETION_SUMMARY_CHARS);
        assert!(!line.contains('\n'));
        assert!(line.starts_with("Done. **Checked** - tests x"));
        assert_eq!(line.chars().count(), COMPLETION_SUMMARY_CHARS);
        assert!(line.ends_with('…'));
        assert_eq!(summary_line("  short  reply ", 200), "short reply");
        assert_eq!(
            completed_subtitle(&json!({"cwd": "/home/developer/projects/demo/"})),
            "Completed in demo"
        );
        assert_eq!(completed_subtitle(&json!({})), "Completed");
    }

    /// The automatic-resume trust table matches the command shapes these hooks write.
    #[test]
    fn agent_resume_table_matches_providers() {
        let mut checked = 0;
        for agent in super::super::agent_resume::AGENTS {
            let Some(provider) = json_provider(agent.kind) else {
                continue;
            };
            assert_eq!(agent.binary, provider.binary, "{}", agent.kind);
            assert_eq!(agent.prefix, provider.resume_prefix, "{}", agent.kind);
            assert_eq!(agent.environment, provider.environment, "{}", agent.kind);
            checked += 1;
        }
        // claude and codex are written directly by their own event handlers.
        assert_eq!(checked, super::super::agent_resume::AGENTS.len() - 2);
    }

    /// Reinstallation preserves arbitrary user settings and companion handlers without duplicating ours.
    #[test]
    fn merge_preserves_user_hooks() {
        let mut settings = json!({"model": "user-choice", "hooks": {"SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": "user-hook"}]}]}});
        merge_claude_hooks(&mut settings, Path::new("/a path/cmux")).unwrap();
        let once = settings.clone();
        merge_claude_hooks(&mut settings, Path::new("/a path/cmux")).unwrap();
        assert_eq!(settings, once);
        assert_eq!(settings["model"], "user-choice");
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "user-hook"
        );
    }

    #[test]
    fn feed_event_carries_prompt_and_last_reply() {
        let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix it", "cwd": "/tmp"});
        let event = feed_event("claude", &prompt, Some("s1"), "surface");
        assert_eq!(event["tool_input"]["prompt"], "fix it");
        assert_eq!(event["_source"], "claude");
        assert_eq!(event["surface_id"], "surface");
        let stop = json!({"hook_event_name": "Stop", "last_assistant_message": "done"});
        let event = feed_event("pi", &stop, Some("s1"), "surface");
        assert_eq!(event["tool_input"]["reason"], "done");
        let start = json!({"hook_event_name": "SessionStart"});
        assert!(feed_event("claude", &start, Some("s1"), "surface").get("tool_input").is_none());
    }

    /// Installation adds the blocking PermissionRequest hook with its long timeout.
    #[test]
    fn merge_installs_blocking_permission_hook() {
        let mut settings = json!({});
        merge_claude_hooks(&mut settings, Path::new("/bin/cmux")).unwrap();
        let handler = &settings["hooks"]["PermissionRequest"][0]["hooks"][0];
        assert!(handler["command"].as_str().unwrap().contains("hooks claude permission-request"));
        assert_eq!(handler["timeout"], PERMISSION_HOOK_TIMEOUT_SECS);
        assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["timeout"], 10);
    }

    /// The user's status line survives installation, and installing twice does not nest it.
    #[test]
    fn merge_wraps_the_status_line_once() {
        let mut settings = json!({"statusLine": {"type": "command", "command": "bash 'my line.sh'", "padding": 0}});
        merge_claude_hooks(&mut settings, Path::new("/old/cmux")).unwrap();
        merge_claude_hooks(&mut settings, Path::new("/bin/cmux")).unwrap();
        assert_eq!(settings["statusLine"]["padding"], 0);
        assert_eq!(
            settings["statusLine"]["command"],
            format!("'/bin/cmux' hooks status-line --then 'bash '\\''my line.sh'\\''' {MARKER}")
        );
        let mut settings = json!({});
        merge_claude_hooks(&mut settings, Path::new("/bin/cmux")).unwrap();
        assert_eq!(settings["statusLine"]["command"], format!("'/bin/cmux' hooks status-line {MARKER}"));
    }

    #[test]
    fn claude_usage_leaves_out_what_is_missing() {
        assert_eq!(claude_usage(&json!({"context_window": {"used_percentage": null}})), json!({}));
        let payload = json!({"context_window": {"used_percentage": 45}, "rate_limits": {"five_hour": {"used_percentage": 82.5, "resets_at": 9}}});
        assert_eq!(claude_usage(&payload), json!({"context_percent": 45.0,
            "limits": [{"minutes": 300, "percent": 82.5, "resets_at": 9}]}));
    }

    /// Feed decisions become Claude's PermissionRequest output, as macOS renders them.
    #[test]
    fn feed_decisions_render_as_claude_hook_output() {
        let suggestions = json!([{"type": "addDirectories", "directories": ["/tmp"], "destination": "session"}]);
        let write = json!({"tool_name": "Write", "tool_input": {"file_path": "/tmp/x"},
            "permission_suggestions": suggestions});
        let once = claude_decision_output(&write, &json!({"kind": "permission", "mode": "once"}));
        assert_eq!(once["hookSpecificOutput"]["decision"], json!({"behavior": "allow"}));
        let always = claude_decision_output(&write, &json!({"kind": "permission", "mode": "always"}));
        assert_eq!(always["hookSpecificOutput"]["decision"]["updatedPermissions"], suggestions);
        let deny = claude_decision_output(&write, &json!({"kind": "permission", "mode": "deny"}));
        assert_eq!(deny["hookSpecificOutput"]["decision"]["behavior"], "deny");

        let ask = json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": [
            {"question": "Thé ou café ?", "options": [{"label": "Thé"}, {"label": "Café"}]}]}});
        let answer = claude_decision_output(&ask, &json!({"kind": "question", "selections": ["Café"]}));
        let decision = &answer["hookSpecificOutput"]["decision"];
        assert_eq!(decision["behavior"], "allow");
        assert_eq!(decision["updatedInput"]["answers"]["Thé ou café ?"], "Café");
        assert_eq!(decision["updatedInput"]["questions"][0]["options"][1]["label"], "Café");

        let plan = json!({"tool_name": "ExitPlanMode", "tool_input": {"plan": "# Plan"}});
        let feedback = claude_decision_output(
            &plan,
            &json!({"kind": "exit_plan", "mode": "manual", "feedback": "plus court"}),
        );
        let decision = &feedback["hookSpecificOutput"]["decision"];
        assert_eq!(decision["behavior"], "deny");
        assert!(decision["message"].as_str().unwrap().ends_with("plus court"));
        let auto = claude_decision_output(&plan, &json!({"kind": "exit_plan", "mode": "autoAccept"}));
        let decision = &auto["hookSpecificOutput"]["decision"];
        assert_eq!(decision["updatedInput"]["plan"], "# Plan");
        assert_eq!(decision["updatedPermissions"][0]["mode"], "auto");
    }
}
