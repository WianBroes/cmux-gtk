//! Port of upstream's `Resources/bin/cmux-codex-wrapper`, reduced to hook routing. Codex runs
//! hooks in a shared app-server daemon that keeps the environment of the shell that started it,
//! so an installed hook cannot tell which terminal a session belongs to. Any launch override makes
//! Codex run embedded in the terminal instead ("a command-line configuration override requires
//! embedded mode"): the wrapper adds `--enable hooks` and, for each event whose cmux hook is not
//! installed, a `-c hooks.<Event>` that carries this terminal's route.
use super::CliError;
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Codex events and the `cmux hooks codex` subcommand that handles each (as `hooks setup`).
const EVENTS: [(&str, &str); 4] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("SessionEnd", "session-end"),
    ("Stop", "stop"),
];

/// Upstream's `codex_known_subcommand` list; of these only exec, e, resume and fork start a session.
const SUBCOMMANDS: &[&str] = &[
    "exec", "e", "review", "login", "logout", "mcp", "plugin", "mcp-server", "app-server",
    "remote-control", "app", "completion", "update", "doctor", "sandbox", "debug", "apply", "a",
    "resume", "archive", "delete", "unarchive", "fork", "cloud", "exec-server", "features", "help",
];

/// Whether `codex <args>` starts a session (interactive, exec, resume or fork); informational
/// flags and management subcommands pass through untouched.
fn starts_session(args: &[OsString]) -> bool {
    for arg in args {
        match arg.to_str() {
            Some("-h" | "--help" | "-V" | "--version") => return false,
            Some("--") | None => return true,
            Some(arg) if arg.starts_with('-') => continue,
            Some(arg) => {
                return !SUBCOMMANDS.contains(&arg) || matches!(arg, "exec" | "e" | "resume" | "fork")
            }
        }
    }
    true
}

/// The first executable `codex` on `search_path` that is not the shim itself.
fn real_codex(search_path: &OsStr, shim: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let shim = shim.and_then(|shim| std::fs::canonicalize(shim).ok());
    std::env::split_paths(search_path)
        .map(|directory| directory.join("codex"))
        .filter(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .find(|candidate| shim.is_none() || std::fs::canonicalize(candidate).ok() != shim)
}

/// Whether the user's Codex hooks file already runs `cmux hooks codex <subcommand>` for `event`.
fn installed(hooks: &Value, event: &str, subcommand: &str) -> bool {
    let needle = format!(" hooks codex {subcommand}");
    hooks["hooks"][event].as_array().is_some_and(|groups| {
        groups.iter().any(|group| {
            group["hooks"].as_array().is_some_and(|handlers| {
                handlers.iter().any(|handler| {
                    handler["command"]
                        .as_str()
                        .is_some_and(|command| command.trim_end().ends_with(&needle))
                })
            })
        })
    })
}

/// Arguments placed before the user's: embedded mode, then this terminal's route for each event
/// the installed hooks do not cover (installed ones run in the terminal's environment once embedded).
fn launch_args(route: &[(&str, String)], cmux: &str, hooks: &Value) -> Vec<String> {
    let prefix = route
        .iter()
        .map(|(key, value)| format!("{key}={}", super::hooks::shell_argument(value)))
        .collect::<Vec<_>>()
        .join(" ");
    let injected: Vec<String> = EVENTS
        .iter()
        .filter(|(event, subcommand)| !installed(hooks, event, subcommand))
        .flat_map(|(event, subcommand)| {
            let command = format!(
                "env {prefix} {} hooks codex {subcommand}",
                super::hooks::shell_argument(cmux)
            );
            // A JSON string is a valid TOML basic string.
            let command = Value::String(command).to_string();
            [
                "-c".to_owned(),
                format!("hooks.{event}=[{{hooks=[{{type=\"command\",command={command},timeout=5}}]}}]"),
            ]
        })
        .collect();
    let mut args = vec!["--enable".to_owned(), "hooks".to_owned()];
    if !injected.is_empty() {
        // As upstream: the generated session hooks would otherwise wait for review in `/hooks`.
        args.push("--dangerously-bypass-hook-trust".to_owned());
    }
    args.extend(injected);
    args
}

/// `cmux codex-wrapper <args>`: the target of the `codex` shim in cmux terminals. Outside cmux,
/// with `CMUX_CODEX_HOOKS_DISABLED=1`, or for a non-session command it runs Codex unchanged.
pub(super) fn run(args: &[OsString]) -> Result<(), CliError> {
    let shims = std::env::var_os("CMUX_AGENT_SHIMS").map(|dir| PathBuf::from(dir).join("codex"));
    let search_path = std::env::var_os("PATH").unwrap_or_default();
    let codex = real_codex(&search_path, shims.as_deref())
        .ok_or_else(|| CliError::Command("codex not found in PATH".into()))?;
    let mut command = std::process::Command::new(&codex);
    let surface = std::env::var("CMUX_SURFACE_ID").ok().filter(|_| {
        std::env::var_os("CMUX_CODEX_HOOKS_DISABLED").as_deref() != Some(OsStr::new("1"))
            && starts_session(args)
    });
    if let Some(surface) = surface {
        let mut route = vec![("CMUX_SURFACE_ID", surface)];
        for key in ["CMUX_WORKSPACE_ID", "CMUX_SOCKET", "CMUX_SOCKET_PATH"] {
            if let Ok(value) = std::env::var(key) {
                route.push((key, value));
            }
        }
        let hooks_file = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
            .map(|home| home.join("hooks.json"));
        let hooks = hooks_file
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        let cmux = std::env::current_exe().map_err(|error| CliError::Command(error.to_string()))?;
        command.args(launch_args(&route, &cmux.to_string_lossy(), &hooks));
    }
    command.args(args);
    let error = cmux_platform::process::replace_current(&mut command);
    Err(CliError::Command(format!("run {}: {error}", codex.display())))
}

/// Upstream: an installed Codex hook posts nothing under the shared app-server daemon, whose
/// environment names the terminal that started the daemon rather than this session's.
pub(super) fn under_codex_daemon() -> bool {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..32 {
        if pid <= 1 {
            return false;
        }
        let arguments = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let mut words = arguments.split(|byte| *byte == 0);
        if words.clone().any(|word| word == b"app-server")
            && words.any(|word| word == b"--managed-daemon")
        {
            return true;
        }
        match cmux_platform::process::stat(&pid.to_string()) {
            Some(stat) => pid = stat.parent,
            None => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn words(text: &str) -> Vec<OsString> {
        text.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn only_session_launches_are_wrapped() {
        for session in ["", "fix the bug", "exec run tests", "resume --last", "fork abc", "-m gpt x"] {
            assert!(starts_session(&words(session)), "{session}");
        }
        for other in ["login", "--help", "-V", "mcp list", "app-server --listen x", "--full-auto doctor"] {
            assert!(!starts_session(&words(other)), "{other}");
        }
    }

    #[test]
    fn injects_only_events_not_installed_with_the_route() {
        let route = [("CMUX_SURFACE_ID", "s-1".to_owned()), ("CMUX_SOCKET", "/r/c.sock".to_owned())];
        let installed = json!({"hooks": {
            "Stop": [{"hooks": [{"type": "command", "command": "'/bin/cmux' hooks codex stop"}]}],
            "SessionStart": [{"hooks": [{"type": "command", "command": "other-tool"}]}]
        }});
        let args = launch_args(&route, "/opt/cmux", &installed);
        assert_eq!(args[..3], ["--enable", "hooks", "--dangerously-bypass-hook-trust"]);
        let injected: Vec<_> = args.iter().filter(|arg| arg.starts_with("hooks.")).collect();
        assert_eq!(injected.len(), 3, "{args:?}");
        assert!(!injected.iter().any(|arg| arg.starts_with("hooks.Stop=")));
        let start = injected.iter().find(|arg| arg.starts_with("hooks.SessionStart=")).unwrap();
        assert!(start.contains(r#"command="env CMUX_SURFACE_ID='s-1' CMUX_SOCKET='/r/c.sock' '/opt/cmux' hooks codex session-start""#), "{start}");
    }

    #[test]
    fn all_installed_still_forces_embedded_mode() {
        let all = json!({"hooks": EVENTS.iter().map(|(event, sub)| {
            (event.to_string(), json!([{"hooks": [{"command": format!("cmux hooks codex {sub}")}]}]))
        }).collect::<serde_json::Map<_, _>>()});
        assert_eq!(launch_args(&[("CMUX_SURFACE_ID", "s".into())], "/c", &all), ["--enable", "hooks"]);
    }

    #[test]
    fn real_codex_skips_the_shim() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("cmux-codex-wrapper-{}", std::process::id()));
        let (shims, real) = (root.join("shims"), root.join("bin"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        for dir in [&shims, &real] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("codex"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(dir.join("codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let search = std::env::join_paths([&shims, &real]).unwrap();
        assert_eq!(real_codex(&search, Some(&shims.join("codex"))), Some(real.join("codex")));
        assert_eq!(real_codex(&search, None), Some(shims.join("codex")));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
