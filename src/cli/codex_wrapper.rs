//! Port of upstream's `Resources/bin/cmux-codex-wrapper`, reduced to hook routing. Codex runs
//! hooks in a shared app-server daemon that keeps the environment of the shell that started it,
//! so an installed hook cannot tell which terminal a session belongs to. Any launch override makes
//! Codex run embedded in the terminal instead ("a command-line configuration override requires
//! embedded mode"): the wrapper adds `--enable hooks`, nothing else. Unlike upstream it injects no
//! hook, since that takes `--dangerously-bypass-hook-trust`, which also runs a repository's hooks
//! unreviewed. The hooks come from `cmux hooks setup codex` and keep Codex's own review.
use super::CliError;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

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

/// Arguments for the real Codex: the user's, after the one that keeps a session in this terminal.
fn launch_args(bind: bool, args: &[OsString]) -> Vec<OsString> {
    let embedded = ["--enable", "hooks"].into_iter().filter(|_| bind).map(OsString::from);
    embedded.chain(args.iter().cloned()).collect()
}

/// `cmux codex-wrapper <args>`: the target of the `codex` shim in cmux terminals. Outside cmux,
/// with `CMUX_CODEX_HOOKS_DISABLED=1`, or for a non-session command it runs Codex unchanged.
pub(super) fn run(args: &[OsString]) -> Result<(), CliError> {
    let shims = std::env::var_os("CMUX_AGENT_SHIMS").map(|dir| PathBuf::from(dir).join("codex"));
    let search_path = std::env::var_os("PATH").unwrap_or_default();
    let codex = real_codex(&search_path, shims.as_deref())
        .ok_or_else(|| CliError::Command("codex not found in PATH".into()))?;
    let mut command = std::process::Command::new(&codex);
    let bind = std::env::var_os("CMUX_SURFACE_ID").is_some()
        && std::env::var_os("CMUX_CODEX_HOOKS_DISABLED").as_deref() != Some(OsStr::new("1"))
        && starts_session(args);
    command.args(launch_args(bind, args));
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
    fn a_session_is_embedded_and_keeps_hook_review() {
        assert_eq!(launch_args(true, &words("resume --last")), words("--enable hooks resume --last"));
        assert_eq!(launch_args(false, &words("login")), words("login"));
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
