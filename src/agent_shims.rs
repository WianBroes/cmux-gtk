//! Upstream's per-terminal agent command shims (`TerminalSurfaceAgentCommandShimDefinition`,
//! `Resources/bin/cmux-codex-wrapper`), Codex only: a `codex` script ahead of the real one on each
//! local terminal's PATH runs `cmux codex-wrapper`, which binds Codex's hooks to that terminal.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Bash runs this before each prompt, so the shim directory returns to the front of PATH after
/// startup files prepend theirs (upstream's shell integration does the same); only it moves.
const FRONT: &str = r#"[ -n "$CMUX_AGENT_SHIMS" ] && { __cmux_p=":$PATH:"; __cmux_p=${__cmux_p//:"$CMUX_AGENT_SHIMS":/:}; __cmux_p=${__cmux_p#:}; __cmux_p=${__cmux_p%:}; PATH="$CMUX_AGENT_SHIMS${__cmux_p:+:$__cmux_p}"; unset __cmux_p; }"#;

fn script(cli: &str) -> String {
    format!(
        "#!/bin/sh\nexec {} codex-wrapper \"$@\"\n",
        crate::local_tmux::shell_quote(cli)
    )
}

/// The shim directory, (re)written once per run; None when it cannot be written.
fn directory() -> Option<&'static Path> {
    static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            use std::os::unix::fs::PermissionsExt;
            let cli = std::env::current_exe().ok()?.with_file_name("cmux");
            let directory = cmux_platform::paths::data_dir().join("shims");
            std::fs::create_dir_all(&directory).ok()?;
            let content = script(cli.to_str()?);
            let shim = directory.join("codex");
            if std::fs::read_to_string(&shim).ok().as_deref() != Some(content.as_str()) {
                let staged = directory.join(".codex.new");
                std::fs::write(&staged, &content).ok()?;
                std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).ok()?;
                std::fs::rename(&staged, &shim).ok()?;
            }
            Some(directory)
        })
        .as_deref()
}

/// Variables for a local terminal: the shim directory, PATH with it first, and the prompt hook
/// ahead of any inherited one. Empty when the shim could not be written.
pub fn environment(path: Option<&str>, prompt_command: Option<&str>) -> Vec<(String, String)> {
    let Some(directory) = directory().and_then(Path::to_str) else {
        return Vec::new();
    };
    shim_environment(directory, path, prompt_command)
}

fn shim_environment(
    directory: &str,
    path: Option<&str>,
    prompt_command: Option<&str>,
) -> Vec<(String, String)> {
    let rest = path
        .unwrap_or_default()
        .split(':')
        .filter(|entry| !entry.is_empty() && *entry != directory);
    let path = std::iter::once(directory).chain(rest).collect::<Vec<_>>().join(":");
    let prompt = match prompt_command.filter(|inherited| !inherited.trim().is_empty()) {
        Some(inherited) if inherited.contains("__cmux_p") => inherited.to_owned(),
        Some(inherited) => format!("{FRONT}; {inherited}"),
        None => FRONT.to_owned(),
    };
    vec![
        ("CMUX_AGENT_SHIMS".into(), directory.into()),
        ("PATH".into(), path),
        ("PROMPT_COMMAND".into(), prompt),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shim_directory_leads_path_once() {
        let env = shim_environment("/s", Some("/a:/s:/b"), None);
        assert_eq!(env[1], ("PATH".into(), "/s:/a:/b".into()));
        assert_eq!(env[2].1, FRONT);
        let nested = shim_environment("/s", Some("/a"), Some(&env[2].1));
        assert_eq!(nested[2].1, FRONT, "an inherited cmux hook is not repeated");
        assert_eq!(shim_environment("/s", None, Some("history -a"))[2].1, format!("{FRONT}; history -a"));
    }

    #[test]
    fn prompt_hook_moves_only_the_shim_directory_to_the_front() {
        let output = std::process::Command::new("bash")
            .args(["--norc", "--noprofile", "-c", &format!("{FRONT}; printf %s \"$PATH\"")])
            .env("CMUX_AGENT_SHIMS", "/s s")
            .env("PATH", "/usr/bin:/a:/s s:/b")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "/s s:/usr/bin:/a:/b");
    }

    #[test]
    fn shim_execs_the_wrapper() {
        assert_eq!(script("/opt/c x/cmux"), "#!/bin/sh\nexec '/opt/c x/cmux' codex-wrapper \"$@\"\n");
    }
}
