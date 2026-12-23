//! The agent in the foreground of each terminal, read from its process. Hooks stay the first source;
//! this covers agents that report late (Codex: on its first prompt) or have no hooks. Upstream does
//! the same with `CmuxTopProcessSnapshot.promptAgentDefinition`.

use crate::ghostty::{ffi, tty};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;

/// Programs that run an agent given as a script: the agent's name is then their first argument.
const INTERPRETERS: &[&str] = &["node", "bun", "deno", "python", "python3", "sh", "bash"];

/// One look at every process: the agent in each terminal's foreground group, by terminal device.
pub struct ForegroundAgents(HashMap<i32, (u64, &'static str)>);

impl ForegroundAgents {
    pub fn read() -> Self {
        let mut agents = HashMap::<i32, (u64, &'static str)>::new();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().filter(|pid| pid.bytes().all(|b| b.is_ascii_digit())) else {
                continue;
            };
            let Some(stat) = cmux_platform::process::stat(pid) else {
                continue;
            };
            if stat.tty == 0 || stat.group != stat.foreground_group {
                continue;
            }
            // The oldest match is the agent itself; younger ones are programs it started.
            if agents.get(&stat.tty).is_some_and(|(start, _)| *start <= stat.start_ticks) {
                continue;
            }
            let arguments = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            if let Some(kind) = kind(&stat.command, &arguments) {
                agents.insert(stat.tty, (stat.start_ticks, kind));
            }
        }
        Self(agents)
    }

    /// # Safety
    /// As [`tty::name`]: a live surface, on its owning GTK thread.
    pub unsafe fn in_surface(&self, surface: ffi::ghostty_surface_t) -> Option<&'static str> {
        // SAFETY: forwarded to the caller.
        let path = unsafe { tty::name(surface) }?;
        let device = std::fs::metadata(path).ok()?.rdev();
        self.0.get(&i32::try_from(device).ok()?).map(|(_, kind)| *kind)
    }
}

/// The agent a process is, from its kernel name, its program or the script it interprets.
fn kind(command: &str, cmdline: &[u8]) -> Option<&'static str> {
    let mut arguments = cmdline
        .split(|byte| *byte == 0)
        .map(|argument| String::from_utf8_lossy(argument).into_owned());
    let base = |path: String| path.rsplit('/').next().unwrap_or_default().to_owned();
    let program = base(arguments.next().unwrap_or_default());
    let script = INTERPRETERS
        .contains(&program.as_str())
        .then(|| base(arguments.next().unwrap_or_default()));
    [Some(command.to_owned()), Some(program), script]
        .into_iter()
        .flatten()
        .find_map(|name| {
            let name = name.strip_suffix(".exe").unwrap_or(&name);
            crate::agent_resume::AGENTS
                .iter()
                // `acli` is Atlassian's general command line, not only its agent.
                .find(|agent| agent.binary == name && name != "acli")
                .map(|agent| agent.kind)
        })
}

#[cfg(test)]
mod tests {
    use super::kind;

    #[test]
    fn agents_are_programs_or_scripts_never_file_arguments() {
        assert_eq!(kind("codex", b"/opt/codex\0resume\0"), Some("codex"));
        assert_eq!(kind("claude", b"claude\0"), Some("claude"));
        assert_eq!(kind("MainThread", b"/usr/bin/node\0/usr/lib/bin/opencode\0"), Some("opencode"));
        assert_eq!(kind("python3", b"python3\0/home/u/.local/bin/hermes\0"), Some("hermes-agent"));
        assert_eq!(kind("tail", b"tail\0codex\0"), None);
        assert_eq!(kind("bash", b"bash\0"), None);
        assert_eq!(kind("node", b"node\0/srv/opencode-mcp/index.js\0"), None);
        assert_eq!(kind("acli", b"acli\0jira\0"), None);
    }
}
