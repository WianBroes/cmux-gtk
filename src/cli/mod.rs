//! cmux CLI — clap-based argument parser and command dispatch.
//!
//! This module is entirely independent of GTK4 and the GUI app.
//! It connects to the cmux-app via Unix socket JSON-RPC.

#[path = "../bounded_json.rs"]
mod bounded_json;
#[path = "../browser_address.rs"]
mod browser_address;
mod comments;
mod events;
use cmux_platform::discovery;
#[cfg(test)]
#[path = "../agent_resume.rs"]
mod agent_resume;
pub mod format;
mod codex_wrapper;
mod hooks;
mod local_tmux;
#[path = "../mobile.rs"]
#[allow(dead_code)]
pub mod mobile;
#[path = "../local_tmux.rs"]
#[allow(dead_code)]
mod local_tmux_shared;
mod project;
#[path = "../project_config.rs"]
mod project_config;
#[path = "../resume.rs"]
#[allow(dead_code)]
mod resume;
#[path = "../settings_json.rs"]
mod settings_json;
pub mod socket_client;
mod teams;
mod tree;
#[path = "../updater.rs"]
#[allow(dead_code)]
mod updater;

pub use socket_client::CliError;

mod args;
pub mod browser_argv;
mod diff;
mod handles;
mod markdown;
pub use args::{BrowserCommand, Cli, Commands};
impl From<args::ScopeArg> for settings_json::Scope {
    fn from(argument: args::ScopeArg) -> Self {
        match argument {
            args::ScopeArg::Global => settings_json::Scope::Global,
            args::ScopeArg::Project => settings_json::Scope::Project,
        }
    }
}

use std::io::Write;
use std::time::Duration;

/// Replace this CLI in its owning local terminal with an explicitly requested saved command.
/// Validate identity/checkpoint/location before exec; never inject text into a foreground application.
fn restore_terminal(
    mut client: socket_client::SocketClient,
    surface: Option<&str>,
    checkpoint: Option<&str>,
    automatic: bool,
) -> Result<(), CliError> {
    use std::io::IsTerminal;
    let current = std::env::var("CMUX_SURFACE_ID").ok();
    let surface = surface
        .ok_or_else(|| CliError::Command("restore requires a cmux terminal surface".into()))?;
    if current.as_deref() != Some(surface) || !std::io::stdin().is_terminal() {
        return Err(CliError::Command(
            "run restore inside the target cmux terminal".into(),
        ));
    }
    let response = client.call(
        "surface.resume.show",
        serde_json::json!({"surface_id": surface}),
    )?;
    if response
        .get("execution_location")
        .and_then(|value| value.as_str())
        != Some("local")
    {
        return Err(CliError::Command(
            "remote resume must run through its remote workspace transport".into(),
        ));
    }
    if automatic
        && response
            .get("auto_resume")
            .and_then(|value| value.as_bool())
            != Some(true)
    {
        return Err(CliError::Command(
            "automatic resume requires a current approval in Preferences".into(),
        ));
    }
    let mut binding: resume::ResumeBinding =
        serde_json::from_value(response.get("resume_binding").cloned().unwrap_or_default())
            .map_err(|_| CliError::Command("terminal has no usable resume binding".into()))?;
    binding
        .validate()
        .map_err(|error| CliError::Command(error.into()))?;
    binding.sanitize_environment();
    if checkpoint.is_some() && checkpoint != binding.checkpoint_id.as_deref() {
        return Err(CliError::Command("checkpoint mismatch".into()));
    }
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(&binding.command)
        .envs(&binding.environment);
    if let Some(cwd) = binding.cwd.as_ref().filter(|cwd| !cwd.is_empty()) {
        command.current_dir(cwd);
    }
    drop(client);
    Err(CliError::Command(format!(
        "resume launch failed: {}",
        cmux_platform::process::replace_current(&mut command)
    )))
}

/// Pick the first socket candidate that is not empty after trimming.
fn first_non_blank<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Resolve the explicit socket override before discovery.
///
/// `--socket` wins, then `CMUX_SOCKET` (also read by the parser for `--help`), then
/// `CMUX_SOCKET_PATH` for clients that only know the modern name. Blank exports fall
/// through to discovery instead of failing to connect to an empty path.
fn socket_override(cli: &Cli) -> Option<String> {
    let modern = std::env::var("CMUX_SOCKET").ok();
    let legacy = std::env::var("CMUX_SOCKET_PATH").ok();
    first_non_blank([cli.socket.as_deref(), modern.as_deref(), legacy.as_deref()])
}

/// Run the CLI with the parsed arguments.
pub fn run(mut cli: Cli) -> Result<(), CliError> {
    // `workspace <sub>` is sugar for the legacy verb it mirrors: expand it first so
    // canonicalization, dispatch and formatting keep one code path per command.
    let namespace = std::mem::replace(&mut cli.command, Commands::Ping);
    cli.command = expand_workspace_namespace(namespace);
    let explicit_socket = socket_override(&cli);
    if let Commands::ClaudeTeams { args } = &cli.command {
        return teams::launch(args);
    }
    if let Commands::TmuxCompat { args } = &cli.command {
        return teams::tmux_compat(args, explicit_socket.as_deref());
    }
    if let Commands::Comments { command } = &cli.command {
        return comments::run(command, cli.json);
    }
    if matches!(cli.command, Commands::MobileTicket) {
        let ticket = mobile::ticket().map_err(CliError::Command)?;
        println!("{}", serde_json::to_string(&ticket).map_err(|error| CliError::Command(error.to_string()))?);
        let link = mobile::pairing_link(&ticket).map_err(CliError::Command)?;
        println!("{}", link);
        println!("{}", mobile::pairing_qr(&link).map_err(CliError::Command)?);
        return Ok(());
    }
    // `cmux config` only reads cmux.json and the bundled schema, so it runs before the socket
    // path is ever considered and works with cmux closed.
    if let Commands::Config(command) = &cli.command {
        return run_config(command, cli.json);
    }
    if let Commands::Settings {
        action: Some(args::SettingsAction::Path),
    } = &cli.command
    {
        return run_config(&args::ConfigCommands::Path, cli.json);
    }
    if let Commands::CodexWrapper { args } = &cli.command {
        return codex_wrapper::run(args);
    }
    if let Commands::LocalTmux { command } = &cli.command {
        return local_tmux::run(command, explicit_socket.as_deref());
    }
    if let Commands::Tmux {
        command: args::TmuxAliasCommands::Attach { name, headless },
    } = &cli.command
    {
        let command = args::LocalTmuxCommands::Attach {
            name: name.clone(),
            headless: *headless,
        };
        return local_tmux::run(&command, explicit_socket.as_deref());
    }
    if let Commands::ProjectActions {
        directory,
        workspace: None,
    } = &cli.command
    {
        let global = project_config::global_path();
        let directory = directory
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("."));
        let resolved =
            project_config::resolve(directory, global.as_deref()).map_err(CliError::Command)?;
        let output = serde_json::to_string_pretty(&resolved)
            .map_err(|error| CliError::Command(error.to_string()))?;
        println!("{output}");
        return Ok(());
    }

    if let Commands::Hooks {
        command: args::HookCommands::Setup { agent, agent_flag },
    } = &cli.command
    {
        return hooks::setup(agent.as_deref().or(agent_flag.as_deref()));
    }
    if let Commands::Hooks {
        command: args::HookCommands::StatusLine { then },
    } = &cli.command
    {
        return hooks::status_line(then.as_deref());
    }
    let agent_hook = matches!(
        &cli.command,
        Commands::Hooks {
            command: args::HookCommands::Claude { .. }
                | args::HookCommands::Codex { .. }
                | args::HookCommands::Grok { .. }
                | args::HookCommands::Gemini { .. }
                | args::HookCommands::Kiro { .. }
                | args::HookCommands::Antigravity { .. }
                | args::HookCommands::HermesAgent { .. }
                | args::HookCommands::Kimi { .. }
                | args::HookCommands::Copilot { .. }
                | args::HookCommands::Codebuddy { .. }
                | args::HookCommands::Factory { .. }
                | args::HookCommands::Qoder { .. }
                | args::HookCommands::Opencode { .. }
                | args::HookCommands::Cursor { .. }
                | args::HookCommands::Pi { .. }
                | args::HookCommands::Omp { .. }
                | args::HookCommands::Campfire { .. }
                | args::HookCommands::Amp { .. }
                | args::HookCommands::Rovodev { .. }
        }
    );
    // Global agent settings also run outside cmux; only implicit, context-free hooks are skipped.
    // An explicit socket is still contacted; a dead one fails open at connect time below.
    if agent_hook && std::env::var_os("CMUX_SURFACE_ID").is_none() && explicit_socket.is_none() {
        return Ok(());
    }
    if matches!(
        &cli.command,
        Commands::Hooks {
            command: args::HookCommands::Codex { .. }
        }
    ) && codex_wrapper::under_codex_daemon()
    {
        return Ok(());
    }
    if matches!(cli.command, Commands::Update) {
        updater::manual_update().map_err(|e| CliError::Command(format!("{e:#}")))?;
        return Ok(());
    }

    // Upstream's wording when `rename-tab` has neither `--title` nor title words.
    if let Commands::RenameTab { title, words, .. } = &cli.command {
        if title.as_deref().map_or(true, |t| t.trim().is_empty()) && words.is_empty() {
            return Err(CliError::Command("rename-tab requires a title".into()));
        }
    }

    // `send` joins its words, so an empty payload is a usage error, not an RPC.
    if let Commands::Send { text, .. } = &cli.command {
        if send_text(text).is_empty() {
            return Err(CliError::Command("send requires text".into()));
        }
    }

    // Browser argument combinations the socket cannot express are usage errors too.
    if let Commands::Browser(command) = &cli.command {
        validate_browser_command(command)?;
    }

    let prepared_diff = match &cli.command {
        Commands::Diff {
            input,
            source,
            unstaged,
            staged,
            branch,
            last_turn,
            cwd,
            base,
            surface,
            session,
            title,
            layout,
            font_size,
            ..
        } => Some(diff::prepare(diff::PrepareRequest {
            input: input.as_deref(),
            source: *source,
            unstaged: *unstaged,
            staged: *staged,
            branch: *branch,
            last_turn: *last_turn,
            cwd: cwd.as_deref(),
            base: base.as_deref(),
            surface: surface.as_deref(),
            session: session.as_deref(),
            title: title.as_deref(),
            layout: *layout,
            font_size: *font_size,
        })?),
        _ => None,
    };
    let prepared_markdown = match &cli.command {
        Commands::Markdown { file, .. } => Some(markdown::prepare(file)?),
        _ => None,
    };
    let prepared_project = match &cli.command {
        Commands::Project { path, .. } => Some(project::prepare(path)?),
        _ => None,
    };

    // Resolve socket path: explicit override > discovery > error
    let socket_path = if let Some(path) = explicit_socket {
        path
    } else {
        discovery::discover_socket().ok_or_else(|| {
            CliError::Connection("no cmux socket found (is cmux-app running?)".into())
        })?
    };

    // Keep the CLI alive through the daemon operation and both response boundaries.
    let timeout = match &cli.command {
        Commands::Browser(BrowserCommand::Wait { timeout_ms, .. }) => {
            let (_, client) = crate::browser_timeout::wait_budgets(*timeout_ms);
            client
        }
        Commands::Browser(BrowserCommand::DownloadWait { timeout, .. }) => {
            let (_, client) =
                crate::browser_timeout::wait_budgets(timeout.unwrap_or(30_000));
            client
        }
        Commands::Browser(BrowserCommand::Open { .. }) => Duration::from_secs(30),
        Commands::Project { .. } => Duration::from_secs(30),
        Commands::ProjectActions { .. } => Duration::from_secs(7),
        Commands::ProjectRun { .. } => Duration::from_secs(30),
        Commands::Hooks {
            command:
                args::HookCommands::Claude {
                    event: args::ClaudeHookEvent::PermissionRequest,
                },
        } => hooks::PERMISSION_CLIENT_DEADLINE,
        _ => Duration::from_secs(5),
    };

    if let Commands::Events {
        after,
        cursor_file,
        name,
        category,
        reconnect,
        limit,
        no_ack,
        no_heartbeat,
    } = &cli.command
    {
        return events::run(
            &socket_path,
            events::Options {
                after: *after,
                cursor_file: cursor_file.clone(),
                names: name.clone(),
                categories: category.clone(),
                reconnect: *reconnect,
                limit: *limit,
                ack: !*no_ack,
                heartbeats: !*no_heartbeat,
            },
        );
    }

    let mut client = match socket_client::SocketClient::connect(&socket_path, timeout) {
        // Like macOS, an installed hook fails open when the app is gone: a closed cmux never
        // blocks the agent (Claude treats exit code 2 from UserPromptSubmit as a refusal).
        Err(CliError::Connection(_)) if agent_hook => return Ok(()),
        result => result?,
    };
    if let (
        Some(prepared),
        Commands::Diff {
            workspace,
            surface,
            focus,
            no_focus,
            ..
        },
    ) = (prepared_diff, &cli.command)
    {
        return diff::open(
            &mut client,
            prepared,
            workspace.as_deref(),
            surface.as_deref(),
            *focus && !*no_focus,
            cli.json,
        );
    }
    if let (
        Some(prepared),
        Commands::Markdown {
            workspace,
            surface,
            focus,
            no_focus,
            ..
        },
    ) = (prepared_markdown, &cli.command)
    {
        return diff::open_document(
            &mut client,
            prepared,
            workspace.as_deref(),
            surface.as_deref(),
            *focus && !*no_focus,
            cli.json,
            "markdown",
        );
    }
    if let (
        Some(prepared),
        Commands::Project {
            workspace,
            surface,
            focus,
            no_focus,
            ..
        },
    ) = (prepared_project, &cli.command)
    {
        return diff::open_document(
            &mut client,
            prepared.document,
            workspace.as_deref(),
            surface.as_deref(),
            *focus && !*no_focus,
            cli.json,
            "project",
        );
    }
    if let Commands::Hooks {
        command: args::HookCommands::Claude { event },
    } = &cli.command
    {
        return hooks::claude_event(&mut client, *event);
    }
    if let Commands::Hooks {
        command: args::HookCommands::Codex { event },
    } = &cli.command
    {
        return hooks::codex_event(&mut client, *event);
    }
    if let Commands::Hooks { command } = &cli.command {
        if let args::HookCommands::Rovodev { event } = command {
            return hooks::rovodev_event(&mut client, *event);
        }
        let provider_event = match command {
            args::HookCommands::Grok { event } => Some(("grok", *event)),
            args::HookCommands::Gemini { event } => Some(("gemini", *event)),
            args::HookCommands::Kiro { event } => Some(("kiro", *event)),
            args::HookCommands::Antigravity { event } => Some(("antigravity", *event)),
            args::HookCommands::HermesAgent { event } => Some(("hermes-agent", *event)),
            args::HookCommands::Kimi { event } => Some(("kimi", *event)),
            args::HookCommands::Copilot { event } => Some(("copilot", *event)),
            args::HookCommands::Codebuddy { event } => Some(("codebuddy", *event)),
            args::HookCommands::Factory { event } => Some(("factory", *event)),
            args::HookCommands::Qoder { event } => Some(("qoder", *event)),
            args::HookCommands::Opencode { event } => Some(("opencode", *event)),
            args::HookCommands::Cursor { event } => Some(("cursor", *event)),
            args::HookCommands::Pi { event } => Some(("pi", *event)),
            args::HookCommands::Omp { event } => Some(("omp", *event)),
            args::HookCommands::Campfire { event } => Some(("campfire", *event)),
            args::HookCommands::Amp { event } => Some(("amp", *event)),
            _ => None,
        };
        if let Some((provider, event)) = provider_event {
            return hooks::json_provider_event(&mut client, provider, event);
        }
    }

    if let Commands::Restore {
        surface,
        checkpoint,
        automatic,
    } = &cli.command
    {
        return restore_terminal(
            client,
            surface.as_deref(),
            checkpoint.as_deref(),
            *automatic,
        );
    }

    if cli.verbose {
        eprintln!("Connected to {}", socket_path);
    }

    // Canonicalize flag and positional targets, resolve indexes, and keep an
    // invalid handle's rejection ready to replace the server error it provokes.
    let invalid_handle = handles::normalize_command(&mut cli, &mut client)?;

    let use_color = format::use_color(cli.color.as_deref().unwrap_or("auto"));

    let started = std::time::Instant::now();
    // Handle Raw command separately (dynamic method name)
    let (method_name, result) = if let Commands::Raw {
        ref method,
        ref params,
    } = cli.command
    {
        let params_val: serde_json::Value = serde_json::from_str(params)
            .map_err(|e| CliError::Protocol(format!("invalid JSON params: {}", e)))?;
        let result = client.call(method, params_val);
        (method.clone(), result)
    } else if let Commands::Tree {
        all,
        ref workspace,
        ref window,
    } = cli.command
    {
        let result = tree::build(&mut client, all, workspace.as_deref(), window.as_deref());
        ("tree".to_string(), result)
    } else if let Commands::ListLog {
        limit,
        ref workspace,
    } = cli.command
    {
        let result = client
            .call("sidebar.metadata", serde_json::json!({"workspace_id":workspace}))
            .map(|metadata| log_listing(&metadata, limit));
        ("sidebar.list_log".to_string(), result)
    } else if let Commands::ListPaneSurfaces { ref pane } = cli.command {
        let result = tree::pane_surfaces(&mut client, pane.as_deref());
        ("pane.surfaces".to_string(), result)
    } else if let Commands::Browser(BrowserCommand::Identify { surface }) = &cli.command {
        let result = identify_browser(&mut client, surface.as_deref());
        ("system.identify".to_string(), result)
    } else {
        let (method, params) = command_to_rpc(&cli.command);
        let result = client.call(method, params);
        (method.to_string(), result)
    };

    if cli.verbose {
        if let Some(trace_id) = client.last_trace_id() {
            eprintln!(
                "trace_id={trace_id} round_trip_us={}",
                started.elapsed().as_micros()
            );
        }
    }

    let mut result = result.map_err(|error| invalid_handle.unwrap_or(error))?;

    // `read-screen --lines N` trims the rows it just read, on the CLI side.
    if let Commands::ReadScreen {
        lines: Some(lines), ..
    } = &cli.command
    {
        keep_last_lines(&mut result, *lines);
    }

    // Browser commands default to JSON; everything else defaults to human-readable
    let json_mode = match &cli.command {
        Commands::Browser(_) => !cli.no_json,
        _ => cli.json,
    };

    // `--id-format` shapes JSON output only, and only when it was requested.
    if json_mode {
        if let Some(mode) = cli.id_format {
            format::format_ids(&mut result, mode);
        }
    }

    // Output formatted result
    let output = format::format_response(&method_name, &result, json_mode, use_color);
    if !output.is_empty() {
        // A downstream consumer may finish early (for example, head). Flush
        // explicitly so other output failures reach the normal CLI error path.
        let mut stdout = std::io::stdout().lock();
        if let Err(error) = writeln!(stdout, "{output}").and_then(|()| stdout.flush()) {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(CliError::Output(format!("cannot write stdout: {error}")));
            }
        }
    }

    Ok(())
}

/// Resolve the settings file a `cmux config` verb reads, defaulting to the global one.
///
/// `--file` names the file outright. `--scope` without `--file` picks the file that scope owns:
/// the global path, or the project file discovered from the working directory. Neither given,
/// the global file is the default, matching every read-only verb.
fn config_file(
    file: Option<&std::path::Path>,
    scope: Option<settings_json::Scope>,
) -> Result<std::path::PathBuf, CliError> {
    if let Some(path) = file {
        return Ok(path.to_path_buf());
    }
    match scope {
        Some(settings_json::Scope::Global) | None => settings_json::global_path().ok_or_else(|| {
            CliError::Command(
                "cannot determine the cmux.json path; set XDG_CONFIG_HOME or HOME".into(),
            )
        }),
        Some(settings_json::Scope::Project) => project_config_path().ok_or_else(|| {
            CliError::Command(
                "no project cmux.json in the current directory or any parent".into(),
            )
        }),
    }
}

/// The scope a `cmux config` verb works in: forced by `--scope`, else read off the file's path.
fn config_scope(
    file: Option<&std::path::Path>,
    scope: Option<settings_json::Scope>,
) -> Result<settings_json::Scope, CliError> {
    match scope {
        Some(scope) => Ok(scope),
        None => Ok(settings_json::infer_scope(&config_file(file, None)?)),
    }
}

/// The nearest project settings file: `.cmux/cmux.json` or `cmux.json`, in this order.
fn project_config_path() -> Option<std::path::PathBuf> {
    let directory = std::env::current_dir().ok()?;
    let base = std::path::absolute(&directory).unwrap_or(directory);
    for parent in base.ancestors().take(64) {
        for candidate in [parent.join(".cmux/cmux.json"), parent.join("cmux.json")] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Run `cmux config <sub>` against the settings file, without opening the app socket.
///
/// Exit code 1 signals at least one validation error; warnings alone exit 0, so scripts can
/// gate on a broken file without failing on a macOS-only key. `set` and `unset` also exit 1
/// without writing when the change would add an error, printing `{"status":"invalid_config",…}`
/// on stderr.
fn run_config(command: &args::ConfigCommands, json_output: bool) -> Result<(), CliError> {
    use settings_json::{Issue, Severity};
    match command {
        args::ConfigCommands::Path => {
            let path = config_file(None, None)?;
            if json_output {
                println!("{}", serde_json::json!({"path": path}));
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        args::ConfigCommands::Docs => {
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&settings_json::docs_json())
                        .map_err(|error| CliError::Output(error.to_string()))?
                );
            } else {
                println!("{}", settings_json::docs_text().trim_end());
            }
            Ok(())
        }
        args::ConfigCommands::ListSupported => {
            let paths = settings_json::known_paths();
            if json_output {
                let payload = serde_json::json!({"count": paths.len(), "paths": paths});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|error| CliError::Output(error.to_string()))?
                );
            } else {
                for path in &paths {
                    println!("{path}");
                }
            }
            Ok(())
        }
        args::ConfigCommands::Validate { file, scope } => {
            let scope = config_scope(file.as_deref(), scope.map(Into::into))?;
            let path = config_file(file.as_deref(), Some(scope))?;
            let value = settings_json::read(&path).map_err(CliError::Command)?;
            let mut issues = settings_json::validate(&value);
            issues.extend(settings_json::scope_issues(&value, scope));
            let errors = Issue::errors(&issues);
            if json_output {
                let payload = serde_json::json!({
                    "path": path,
                    "scope": scope,
                    "ok": errors == 0,
                    "error_count": errors,
                    "warning_count": issues.len() - errors,
                    "issues": issues,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|error| CliError::Output(error.to_string()))?
                );
            } else if issues.is_empty() {
                println!("{}: no problems found", path.display());
            } else {
                for issue in &issues {
                    let label = if issue.severity == Severity::Error {
                        "error"
                    } else {
                        "warning"
                    };
                    eprintln!("{label}: {}", issue.line());
                }
            }
            if errors > 0 {
                return Err(CliError::Command(format!(
                    "cmux config validate found {errors} error(s) in {}",
                    path.display()
                )));
            }
            Ok(())
        }
        args::ConfigCommands::Get { path: key, file } => {
            let path = config_file(file.as_deref(), None)?;
            let value = settings_json::read(&path).map_err(CliError::Command)?;
            let found = settings_json::get(&value, key).ok_or_else(|| {
                CliError::Command(format!(
                    "{}: no value at '{key}'",
                    path.display()
                ))
            })?;
            if json_output {
                let payload = serde_json::json!({"path": path, "key": key, "value": found});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|error| CliError::Output(error.to_string()))?
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(found)
                        .map_err(|error| CliError::Output(error.to_string()))?
                );
            }
            Ok(())
        }
        args::ConfigCommands::Set {
            path: key,
            value,
            file,
            scope,
        } => write_config(key, Some(value), file.as_deref(), scope.map(Into::into)),
        args::ConfigCommands::Unset {
            path: key,
            file,
            scope,
        } => write_config(key, None, file.as_deref(), scope.map(Into::into)),
    }
}

/// Apply a `set` or `unset` and print the outcome the settings skill documents.
///
/// The value is JSON, so `true`, `12` and `"dark"` are three different types. A word that is
/// not JSON at all is stored as a string, which is what the skill's own helper does; a wrong
/// type then surfaces as a validation error instead of a silent guess.
fn write_config(
    key: &str,
    raw: Option<&str>,
    file: Option<&std::path::Path>,
    scope: Option<settings_json::Scope>,
) -> Result<(), CliError> {
    let scope = config_scope(file, scope)?;
    let path = config_file(file, Some(scope))?;
    let value = raw.map(|raw| parse_setting_value(raw));
    match settings_json::apply(&path, key, value.as_ref(), scope) {
        Ok(outcome) => {
            println!(
                "{}",
                serde_json::json!({
                    "status": outcome.status,
                    "key": outcome.key,
                    "path": path,
                    "runtime": "unobserved",
                })
            );
            Ok(())
        }
        Err(settings_json::ApplyError::Invalid(issues)) => {
            // A refusal is machine-readable on its own line: the payload, not a prose summary.
            let payload = serde_json::json!({
                "status": "invalid_config",
                "key": key,
                "path": path,
                "issues": issues
                    .iter()
                    .map(|issue| serde_json::json!({
                        "path": issue.path,
                        "message": issue.message,
                    }))
                    .collect::<Vec<_>>(),
            });
            eprintln!("{payload}");
            Err(CliError::Command(format!(
                "cmux config {} of '{key}' would add {} error(s); nothing was written",
                if raw.is_some() { "set" } else { "unset" },
                issues.len()
            )))
        }
        Err(settings_json::ApplyError::Edit(error)) => Err(CliError::Command(format!(
            "{}: {error}",
            path.display()
        ))),
        Err(settings_json::ApplyError::Io(message)) => Err(CliError::Command(message)),
    }
}

/// Read one `--value` argument as JSON, falling back to the word as a plain string.
fn parse_setting_value(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_owned()))
}

/// The surface this CLI runs in, if any: creation commands default to its workspace.
fn caller_surface() -> Option<String> {
    std::env::var("CMUX_SURFACE_ID")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Scroll steps `browser scroll` passes through to the socket as `direction`.
const SCROLL_DIRECTIONS: [&str; 4] = ["up", "down", "left", "right"];

/// Whether the bare `scroll` positional names one of the stepped directions.
fn is_scroll_direction(direction: &Option<String>) -> bool {
    direction
        .as_deref()
        .is_some_and(|value| SCROLL_DIRECTIONS.contains(&value))
}

/// The vertical offset a bare `scroll` positional carries when it is written as an integer.
fn scroll_offset(direction: &Option<String>) -> Option<i32> {
    direction.as_deref()?.parse().ok()
}

/// Resolve a path argument against the current directory before it reaches the socket.
fn absolute_path(path: &str) -> String {
    std::path::absolute(path).map_or_else(
        |_| path.to_string(),
        |resolved| resolved.to_string_lossy().into_owned(),
    )
}

/// Refuse browser argument combinations the socket cannot express, before any connection.
fn validate_browser_command(command: &BrowserCommand) -> Result<(), CliError> {
    match command {
        BrowserCommand::Get {
            command: args::BrowserGetCommand::Attr { name, attr, .. },
        } if name.is_none() && attr.is_none() => Err(CliError::Command(
            "browser get attr requires --attr <name>".into(),
        )),
        BrowserCommand::Scroll {
            direction,
            selector,
            dx,
            dy,
            ..
        } if !is_scroll_direction(direction)
            && scroll_offset(direction).is_none()
            && selector.is_none()
            && dx.is_none()
            && dy.is_none() =>
        {
            Err(CliError::Command(
                "browser scroll requires a direction (up/down/left/right) or --dx/--dy".into(),
            ))
        }
        BrowserCommand::Viewport { width, height, .. } if width == "reset" => {
            Err(CliError::Command(
                "agent-browser has no viewport reset; specify <width> <height>".into(),
            ))
        }
        BrowserCommand::Viewport { width, height, .. }
            if width.parse::<i32>().map_or(true, |size| size <= 0)
                || height.is_none_or(|size| size <= 0) =>
        {
            Err(CliError::Command(
                "browser viewport requires <width> <height> (positive pixels)".into(),
            ))
        }
        BrowserCommand::Cookies {
            action,
            name,
            value,
            ..
        } if action == "set" && (name.is_none() || value.is_none()) => Err(CliError::Command(
            "browser cookies set requires <name> <value>".into(),
        )),
        BrowserCommand::Cookies {
            action,
            name,
            value,
            ..
        } if action != "set" && (name.is_some() || value.is_some()) => Err(CliError::Command(
            format!("browser cookies {action} takes no <name> <value>"),
        )),
        BrowserCommand::AddInitScript { script, .. } if script.trim().is_empty() => {
            Err(CliError::Command(
                "browser addinitscript requires a non-empty <script>".into(),
            ))
        }
        BrowserCommand::AddStyle { css, .. } if css.trim().is_empty() => Err(CliError::Command(
            "browser addstyle requires a non-empty <css>".into(),
        )),
        BrowserCommand::AddScript { script, .. } if script.trim().is_empty() => {
            Err(CliError::Command(
                "browser addscript requires a non-empty <script>".into(),
            ))
        }
        BrowserCommand::Geolocation {
            latitude,
            longitude,
            ..
        } if !(-90.0..=90.0).contains(latitude) || !(-180.0..=180.0).contains(longitude) => {
            Err(CliError::Command(
                "browser geolocation requires <lat> in [-90, 90] and <lng> in [-180, 180]".into(),
            ))
        }
        BrowserCommand::Trace { action, path, .. } if action == "start" && path.is_some() => {
            Err(CliError::Command(
                "browser trace start takes no [path]".into(),
            ))
        }
        BrowserCommand::Har { action, path, .. } if action == "start" && path.is_some() => {
            Err(CliError::Command("browser har start takes no [path]".into()))
        }
        BrowserCommand::Network {
            action, url, abort, body, resource_type, ..
        } if action == "route" && url.is_none() => Err(CliError::Command(
            "browser network route requires <url>".into(),
        )),
        BrowserCommand::Network { abort, body, .. } if *abort && body.is_some() => {
            Err(CliError::Command(
                "browser network route refuses --abort with --body together".into(),
            ))
        }
        BrowserCommand::Network {
            action,
            url,
            abort,
            body,
            resource_type,
            ..
        } if action != "route"
            && (url.is_some() && action == "requests"
                || *abort
                || body.is_some()
                || resource_type.is_some()) =>
        {
            if action == "requests" && url.is_some() {
                Err(CliError::Command(
                    "browser network requests takes no <url>".into(),
                ))
            } else {
                Err(CliError::Command(
                    format!("browser network {action} takes no --abort/--body/--resource-type"),
                ))
            }
        }
        _ => Ok(()),
    }
}

/// Read one page field (`url` or `title`) from a browser RPC response.
fn browser_page_field(response: &serde_json::Value, field: &str) -> String {
    response
        .pointer(&format!("/data/{field}"))
        .or_else(|| response.get(field))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Identify the cmux topology, then the page a named browser surface shows.
fn identify_browser(
    client: &mut socket_client::SocketClient,
    surface: Option<&str>,
) -> Result<serde_json::Value, CliError> {
    let mut result = client.call("system.identify", serde_json::json!({}))?;
    let Some(surface) = surface else {
        return Ok(result);
    };
    let url = client.call(
        "browser.get.url",
        serde_json::json!({"surface_ref": surface}),
    )?;
    let title = client.call(
        "browser.get.title",
        serde_json::json!({"surface_ref": surface}),
    )?;
    let browser = serde_json::json!({
        "surface": surface,
        "url": browser_page_field(&url, "url"),
        "title": browser_page_field(&title, "title"),
    });
    if let serde_json::Value::Object(fields) = &mut result {
        fields.insert("browser".to_string(), browser);
    }
    Ok(result)
}

/// Map a BrowserCommand variant to its JSON-RPC method and params.
fn browser_command_to_rpc(cmd: &BrowserCommand) -> (&'static str, serde_json::Value) {
    use serde_json::json;
    match cmd {
        BrowserCommand::Open {
            url,
            workspace,
            profile,
        } => {
            let url = browser_address::normalize(url);
            (
                "browser.open",
                json!({"url": url, "workspace": workspace, "profile": profile}),
            )
        }
        BrowserCommand::List => ("browser.list", json!({})),
        BrowserCommand::Close { surface } => ("browser.close", json!({"surface_ref": surface})),
        BrowserCommand::Snapshot {
            surface,
            interactive,
            compact,
            max_depth,
        } => (
            "browser.snapshot",
            json!({
                "surface_ref": surface,
                "interactive": interactive,
                "compact": compact,
                "max_depth": max_depth
            }),
        ),
        BrowserCommand::Click {
            surface,
            target,
            snapshot_after,
        } => (
            "browser.click",
            json!({
                "surface_ref": surface,
                "target": target,
                "snapshot_after": snapshot_after
            }),
        ),
        BrowserCommand::Fill {
            surface,
            target,
            text,
            snapshot_after,
        } => (
            "browser.fill",
            json!({
                "surface_ref": surface,
                "target": target,
                "text": text,
                "snapshot_after": snapshot_after
            }),
        ),
        BrowserCommand::BrowserType {
            surface,
            selector,
            text,
        } => (
            "browser.type",
            json!({
                "surface_ref": surface,
                "selector": selector,
                "text": text
            }),
        ),
        BrowserCommand::Press { surface, key } => {
            ("browser.press", json!({"surface_ref": surface, "key": key}))
        }
        BrowserCommand::Hover { surface, selector } => (
            "browser.hover",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Scroll {
            surface,
            direction,
            amount,
            selector,
            dx,
            dy,
        } => {
            if is_scroll_direction(direction) {
                (
                    "browser.scroll",
                    json!({
                        "surface_ref": surface,
                        "direction": direction,
                        "amount": amount
                    }),
                )
            } else {
                // A bare integer positional scrolls vertically; an explicit `--dy` wins over it.
                let offset = (*dy).or_else(|| scroll_offset(direction));
                if selector.is_none() && dx.is_none() && offset.is_none() {
                    unreachable!("browser scroll is validated before dispatch");
                }
                (
                    "browser.scroll",
                    json!({
                        "surface_ref": surface,
                        "selector": selector,
                        "dx": dx,
                        "dy": offset
                    }),
                )
            }
        }
        BrowserCommand::Select {
            surface,
            selector,
            value,
        } => (
            "browser.select",
            json!({
                "surface_ref": surface,
                "selector": selector,
                "value": value
            }),
        ),
        BrowserCommand::Eval {
            surface,
            expression,
        } => (
            "browser.eval",
            json!({"surface_ref": surface, "script": expression}),
        ),
        BrowserCommand::Wait {
            surface,
            selector,
            text,
            url_contains,
            load_state,
            function,
            timeout_ms,
        } => (
            "browser.wait",
            json!({
                "surface_ref": surface,
                "selector": selector,
                "text": text,
                "url_contains": url_contains,
                "load_state": load_state,
                "function": function,
                "timeout_ms": timeout_ms
            }),
        ),
        BrowserCommand::Goto { surface, url } => (
            "browser.goto",
            json!({"surface_ref": surface, "url": browser_address::normalize(url)}),
        ),
        BrowserCommand::Back { surface } => ("browser.back", json!({"surface_ref": surface})),
        BrowserCommand::Forward { surface } => ("browser.forward", json!({"surface_ref": surface})),
        BrowserCommand::Reload { surface } => ("browser.reload", json!({"surface_ref": surface})),
        BrowserCommand::GetUrl { surface } => ("browser.url", json!({"surface_ref": surface})),
        BrowserCommand::GetTitle { surface } => ("browser.title", json!({"surface_ref": surface})),
        BrowserCommand::GetText { surface, selector } => (
            "browser.gettext",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::GetHtml { surface, selector } => (
            "browser.gethtml",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Screenshot { surface, out } => (
            "browser.screenshot",
            json!({"surface_ref": surface, "path": out.as_deref().map(absolute_path)}),
        ),
        BrowserCommand::StreamEnable => ("browser.stream.enable", json!({})),
        BrowserCommand::StreamDisable => ("browser.stream.disable", json!({})),
        BrowserCommand::Identify { .. } => {
            unreachable!("browser identify is assembled in run()")
        }
        BrowserCommand::Dblclick { surface, selector } => (
            "browser.dblclick",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Focus { surface, selector } => (
            "browser.focus",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Check { surface, selector } => (
            "browser.check",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Uncheck { surface, selector } => (
            "browser.uncheck",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Keydown { surface, key } => (
            "browser.keydown",
            json!({"surface_ref": surface, "key": key}),
        ),
        BrowserCommand::Keyup { surface, key } => {
            ("browser.keyup", json!({"surface_ref": surface, "key": key}))
        }
        BrowserCommand::Highlight { surface, selector } => (
            "browser.highlight",
            json!({"surface_ref": surface, "selector": selector}),
        ),
        BrowserCommand::Frame { surface, target } => {
            if target == "main" {
                ("browser.frame.main", json!({"surface_ref": surface}))
            } else {
                (
                    "browser.frame.select",
                    json!({"surface_ref": surface, "selector": target}),
                )
            }
        }
        BrowserCommand::Console { surface, action } => match action.as_str() {
            "clear" => ("browser.console.clear", json!({"surface_ref": surface})),
            _ => ("browser.console.list", json!({"surface_ref": surface})),
        },
        BrowserCommand::Errors { surface, action } => match action.as_str() {
            "clear" => ("browser.errors.clear", json!({"surface_ref": surface})),
            _ => ("browser.errors.list", json!({"surface_ref": surface})),
        },
        BrowserCommand::Get { command } => match command {
            args::BrowserGetCommand::Url { surface } => {
                ("browser.get.url", json!({"surface_ref": surface}))
            }
            args::BrowserGetCommand::Title { surface } => {
                ("browser.get.title", json!({"surface_ref": surface}))
            }
            args::BrowserGetCommand::Text { surface, selector } => (
                "browser.get.text",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserGetCommand::Html { surface, selector } => (
                "browser.get.html",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserGetCommand::Value { surface, selector } => (
                "browser.get.value",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserGetCommand::Attr {
                surface,
                selector,
                name,
                attr,
            } => {
                // `--attr` wins over the positional name; run() refuses an empty one.
                let attr = attr.as_deref().or(name.as_deref()).unwrap_or_default();
                (
                    "browser.get.attr",
                    json!({"surface_ref": surface, "selector": selector, "attr": attr}),
                )
            }
            args::BrowserGetCommand::Count { surface, selector } => (
                "browser.get.count",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserGetCommand::Box { surface, selector } => (
                "browser.get.box",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserGetCommand::Styles {
                surface,
                selector,
                property,
            } => (
                "browser.get.styles",
                json!({"surface_ref": surface, "selector": selector, "property": property}),
            ),
        },
        BrowserCommand::Is { command } => match command {
            args::BrowserIsCommand::Visible { surface, selector } => (
                "browser.is.visible",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserIsCommand::Enabled { surface, selector } => (
                "browser.is.enabled",
                json!({"surface_ref": surface, "selector": selector}),
            ),
            args::BrowserIsCommand::Checked { surface, selector } => (
                "browser.is.checked",
                json!({"surface_ref": surface, "selector": selector}),
            ),
        },
        BrowserCommand::Dialog { command } => match command {
            args::BrowserDialogCommand::Accept { surface, text } => {
                let text = (!text.is_empty()).then(|| text.join(" "));
                (
                    "browser.dialog.accept",
                    json!({"surface_ref": surface, "text": text}),
                )
            }
            args::BrowserDialogCommand::Dismiss { surface } => {
                ("browser.dialog.dismiss", json!({"surface_ref": surface}))
            }
        },
        BrowserCommand::State { command } => match command {
            args::BrowserStateCommand::Save { surface, path } => (
                "browser.state.save",
                json!({"surface_ref": surface, "path": absolute_path(path)}),
            ),
            args::BrowserStateCommand::Load { surface, path } => (
                "browser.state.load",
                json!({"surface_ref": surface, "path": absolute_path(path)}),
            ),
        },
        BrowserCommand::Viewport {
            surface,
            width,
            height,
        } => {
            // Validated before dispatch: the width parses and the height is present.
            let width: i32 = width
                .parse()
                .expect("browser viewport is validated before dispatch");
            let height = (*height).expect("browser viewport is validated before dispatch");
            (
                "browser.viewport",
                json!({"surface_ref": surface, "width": width, "height": height}),
            )
        }
        BrowserCommand::Cookies {
            surface,
            action,
            name,
            value,
            url,
            domain,
            path,
            http_only,
            secure,
            same_site,
            expires,
        } => {
            let method = match action.as_str() {
                "set" => "browser.cookies.set",
                "clear" => "browser.cookies.clear",
                _ => "browser.cookies.get",
            };
            (
                method,
                json!({
                    "surface_ref": surface,
                    "name": name,
                    "value": value,
                    "url": url,
                    "domain": domain,
                    "path": path,
                    "httpOnly": http_only,
                    "secure": secure,
                    "sameSite": same_site,
                    "expires": expires
                }),
            )
        }
        BrowserCommand::Storage { surface, store } => {
            if store == "session" {
                (
                    "browser.storage.session",
                    json!({"surface_ref": surface}),
                )
            } else {
                ("browser.storage.local", json!({"surface_ref": surface}))
            }
        }
        BrowserCommand::AddInitScript { surface, script } => (
            "browser.addinitscript",
            json!({"surface_ref": surface, "script": script}),
        ),
        BrowserCommand::AddStyle { surface, css } => (
            "browser.addstyle",
            json!({"surface_ref": surface, "content": css}),
        ),
        BrowserCommand::AddScript { surface, script } => (
            "browser.addscript",
            json!({"surface_ref": surface, "content": script}),
        ),
        BrowserCommand::Download {
            surface,
            selector,
            path,
        } => (
            "browser.download",
            json!({
                "surface_ref": surface,
                "selector": selector,
                "path": absolute_path(path)
            }),
        ),
        BrowserCommand::DownloadWait {
            surface,
            timeout,
            path,
        } => (
            "browser.download.wait",
            json!({
                "surface_ref": surface,
                "timeout": timeout,
                "path": path.as_deref().map(absolute_path)
            }),
        ),
        BrowserCommand::Offline { surface, state } => (
            "browser.offline",
            json!({"surface_ref": surface, "offline": state == "on"}),
        ),
        BrowserCommand::Geolocation {
            surface,
            latitude,
            longitude,
        } => (
            "browser.geolocation",
            json!({
                "surface_ref": surface,
                "latitude": latitude,
                "longitude": longitude
            }),
        ),
        BrowserCommand::Trace {
            surface,
            action,
            path,
        } => {
            if action == "start" {
                ("browser.trace.start", json!({"surface_ref": surface}))
            } else {
                (
                    "browser.trace.stop",
                    json!({
                        "surface_ref": surface,
                        "path": path.as_deref().map(absolute_path)
                    }),
                )
            }
        }
        BrowserCommand::Har {
            surface,
            action,
            path,
        } => {
            if action == "start" {
                ("browser.har.start", json!({"surface_ref": surface}))
            } else {
                (
                    "browser.har.stop",
                    json!({
                        "surface_ref": surface,
                        "path": path.as_deref().map(absolute_path)
                    }),
                )
            }
        }
        BrowserCommand::Network {
            surface,
            action,
            url,
            abort,
            body,
            resource_type,
        } => match action.as_str() {
            "route" => (
                "browser.network.route",
                json!({
                    "surface_ref": surface,
                    "url": url,
                    "abort": abort,
                    "body": body,
                    "resourceType": resource_type
                }),
            ),
            "unroute" => (
                "browser.network.unroute",
                json!({"surface_ref": surface, "url": url}),
            ),
            _ => ("browser.network.requests", json!({"surface_ref": surface})),
        },
    }
}

/// Map `cmux workspace create|close|select|rename` onto the legacy verb carrying the same
/// options; any other command passes through unchanged.
fn expand_workspace_namespace(command: Commands) -> Commands {
    use args::WorkspaceCommands;
    match command {
        Commands::Workspace(WorkspaceCommands::Create {
            name,
            cwd,
            command,
            focus,
        }) => Commands::NewWorkspace {
            name,
            cwd,
            command,
            focus,
        },
        Commands::Workspace(WorkspaceCommands::Close { id, workspace }) => {
            Commands::CloseWorkspace { id, workspace }
        }
        Commands::Workspace(WorkspaceCommands::Select { id, workspace }) => {
            Commands::SelectWorkspace { id, workspace }
        }
        Commands::Workspace(WorkspaceCommands::Rename { id, name, workspace }) => {
            Commands::RenameWorkspace { id, name, workspace }
        }
        Commands::Workspace(WorkspaceCommands::List) => Commands::ListWorkspaces,
        Commands::Workspace(WorkspaceCommands::Current) => Commands::CurrentWorkspace,
        other => other,
    }
}

/// Convert a CLI command to a JSON-RPC method and params.
/// Raw is handled separately in run() — panics if called with Raw.
fn command_to_rpc(cmd: &Commands) -> (&'static str, serde_json::Value) {
    use args::{ResumeCommands, SurfaceCommands};
    use serde_json::{json, Value};

    /// Assemble `tab.action` parameters: upstream's names, action always present, and an
    /// omitted `--focus` left out so the server keeps the current focus.
    fn tab_action_params(
        action: &str,
        surface: &Option<String>,
        workspace: &Option<String>,
        window: &Option<String>,
        title: &Option<String>,
        url: &Option<String>,
        focus: Option<bool>,
    ) -> Value {
        let mut params = serde_json::Map::new();
        params.insert("action".into(), json!(action));
        for (key, value) in [
            ("surface_id", surface),
            ("workspace_id", workspace),
            ("window_id", window),
            ("title", title),
            ("url", url),
        ] {
            if let Some(value) = value {
                params.insert(key.into(), json!(value));
            }
        }
        if let Some(focus) = focus {
            params.insert("focus".into(), json!(focus));
        }
        Value::Object(params)
    }

    match cmd {
        Commands::ProjectRun {
            action,
            fingerprint,
            workspace,
            confirm,
        } => (
            "project.actions.run",
            serde_json::json!({"action_id":action,"fingerprint":fingerprint,"workspace_id":workspace,"confirmed":confirm}),
        ),
        Commands::ProjectActions { workspace, .. } => (
            "project.actions.list",
            serde_json::json!({"workspace_id":workspace}),
        ),
        Commands::Update => unreachable!("update is handled before socket discovery"),
        Commands::Workspace(_) => unreachable!("the workspace namespace expands before dispatch"),
        Commands::Diff { .. } => unreachable!("diff is prepared before socket dispatch"),
        Commands::Markdown { .. } => unreachable!("markdown is prepared before socket dispatch"),
        Commands::Project { .. } => unreachable!("project is prepared before socket dispatch"),
        Commands::Comments { .. } => unreachable!("comments run without socket dispatch"),
        Commands::Config(_) => unreachable!("config runs without socket dispatch"),
        Commands::ClaudeTeams { .. } | Commands::TmuxCompat { .. } => {
            unreachable!("team launch commands are handled before socket discovery")
        }
        Commands::Ping => ("system.ping", json!({})),
        Commands::MobileTicket => unreachable!("mobile-ticket runs without socket dispatch"),
        Commands::Identify {
            workspace,
            surface,
            window,
            no_caller,
        } => {
            let mut params = serde_json::Map::new();
            if let Some(window) = window {
                params.insert("window_id".into(), json!(window));
            }
            if !no_caller {
                let mut caller = serde_json::Map::new();
                if let Some(workspace) = workspace {
                    caller.insert("workspace_id".into(), json!(workspace));
                }
                if let Some(surface) = surface {
                    caller.insert("surface_id".into(), json!(surface));
                }
                if !caller.is_empty() {
                    params.insert("caller".into(), Value::Object(caller));
                }
            }
            ("system.identify", Value::Object(params))
        }
        Commands::Capabilities => ("system.capabilities", json!({})),
        Commands::Diagnostics => ("system.diagnostics", json!({})),
        Commands::Events { .. } => unreachable!("events stream on their own connection"),
        Commands::ListWorkspaces => ("workspace.list", json!({})),
        Commands::CurrentWorkspace => ("workspace.current", json!({})),

        Commands::Raw { .. } => unreachable!("Raw handled separately"),

        Commands::NewWorkspace {
            name,
            cwd,
            command,
            focus,
        } => {
            let mut params = serde_json::Map::new();
            // Upstream `applyFocusOption(defaultValue: false)`: always sent.
            params.insert("focus".into(), json!(focus.unwrap_or(false)));
            if let Some(name) = name {
                params.insert("name".into(), json!(name));
            }
            if let Some(cwd) = cwd {
                params.insert("working_directory".into(), json!(cwd));
            }
            if let Some(command) = command {
                params.insert("initial_input".into(), json!(command));
            }
            ("workspace.create", Value::Object(params))
        }
        Commands::Ssh {
            destination,
            transport,
            name,
            directory,
        } => (
            "workspace.create",
            json!({"remote_target":destination,"terminal_transport":transport,
                "name":name,"remote_directory":directory,"focus":true}),
        ),
        Commands::Mosh {
            destination,
            name,
            directory,
        } => (
            "workspace.create",
            json!({"remote_target":destination,"terminal_transport":"mosh",
                "name":name,"remote_directory":directory,"focus":true}),
        ),
        Commands::MoshTmux {
            destination,
            session,
            name,
            directory,
        } => (
            "workspace.create",
            json!({"remote_target":destination,"terminal_transport":"mosh",
                "terminal_profile":"tmux","terminal_tmux_session":session,
                "name":name,"remote_directory":directory,"focus":true}),
        ),
        Commands::SelectWorkspace { id, .. } => ("workspace.select", json!({"id": id})),
        Commands::CloseWorkspace { id, .. } => ("workspace.close", json!({"id": id})),
        Commands::RenameWorkspace { id, name, .. } => {
            ("workspace.rename", json!({"id": id, "name": name}))
        }
        Commands::SetDescription {
            id, description, ..
        } => (
            "workspace.set_description",
            json!({"id": id, "description": description}),
        ),
        Commands::ClearDescription { id, .. } => ("workspace.clear_description", json!({"id": id})),
        Commands::NextWorkspace => ("workspace.next", json!({})),
        Commands::PrevWorkspace => ("workspace.previous", json!({})),
        Commands::LastWorkspace => ("workspace.last", json!({})),
        Commands::ReorderWorkspace {
            id,
            position,
            before,
            after,
            window,
            dry_run,
            ..
        } => {
            let mut params = serde_json::Map::new();
            params.insert("id".into(), json!(id));
            if let Some(position) = position {
                params.insert("position".into(), json!(position));
            }
            for (key, value) in [("before", before), ("after", after), ("window", window)] {
                if let Some(value) = value {
                    params.insert(key.into(), json!(value));
                }
            }
            if *dry_run {
                params.insert("dry_run".into(), json!(true));
            }
            ("workspace.reorder", Value::Object(params))
        }
        Commands::ReorderWorkspaces { order, dry_run } => (
            "workspace.reorder_many",
            json!({"workspace_ids":order,"dry_run":dry_run}),
        ),
        Commands::WorkspaceAction {
            action,
            workspace,
            window,
            title,
            color,
            description,
            ..
        } => {
            let mut params = serde_json::Map::new();
            // Canonicalization always fills the action; an empty one is refused upstream.
            params.insert("action".into(), json!(action.clone().unwrap_or_default()));
            for (key, value) in [
                ("workspace_id", workspace),
                ("window_id", window),
                ("title", title),
                ("color", color),
                ("description", description),
            ] {
                if let Some(value) = value {
                    params.insert(key.into(), json!(value));
                }
            }
            ("workspace.action", Value::Object(params))
        }
        Commands::TabAction {
            action,
            surface,
            workspace,
            window,
            title,
            url,
            focus,
            ..
        } => (
            "tab.action",
            tab_action_params(
                action.as_deref().unwrap_or_default(),
                surface,
                workspace,
                window,
                title,
                url,
                *focus,
            ),
        ),
        Commands::RenameTab {
            tab,
            workspace,
            window,
            title,
            words,
        } => {
            // Upstream resolution: --tab/--surface, then CMUX_TAB_ID, then CMUX_SURFACE_ID.
            let tab = tab
                .clone()
                .or_else(|| std::env::var("CMUX_TAB_ID").ok().filter(|v| !v.is_empty()))
                .or_else(|| std::env::var("CMUX_SURFACE_ID").ok().filter(|v| !v.is_empty()));
            let title = title.clone().or_else(|| (!words.is_empty()).then(|| words.join(" ")));
            (
                "tab.action",
                tab_action_params("rename", &tab, workspace, window, &title, &None, None),
            )
        }
        Commands::MoveTabToNewWorkspace {
            surface,
            workspace,
            window,
            title,
            focus,
        } => (
            "tab.action",
            // Upstream's wrapper: `move-tab-to-new-workspace` is this action with its flags.
            tab_action_params(
                "move_to_new_workspace",
                surface,
                workspace,
                window,
                title,
                &None,
                *focus,
            ),
        ),
        Commands::ListWorkspaceGroups => ("workspace.group.list", json!({})),
        Commands::CreateWorkspaceGroup { name, color } => {
            ("workspace.group.create", json!({"name":name,"color":color}))
        }
        Commands::UpdateWorkspaceGroup {
            id,
            name,
            color,
            clear_color,
            collapsed,
            position,
        } => {
            let mut params = json!({"id":id});
            if let Some(name) = name {
                params["name"] = json!(name);
            }
            if let Some(collapsed) = collapsed {
                params["collapsed"] = json!(collapsed);
            }
            if let Some(position) = position {
                params["position"] = json!(position);
            }
            if *clear_color {
                params["color"] = serde_json::Value::Null;
            } else if let Some(color) = color {
                params["color"] = json!(color);
            }
            ("workspace.group.update", params)
        }
        Commands::AssignWorkspaceGroup { group, workspaces } => (
            "workspace.group.assign",
            json!({"id":group,"workspace_ids":workspaces}),
        ),
        Commands::DeleteWorkspaceGroup { id } => ("workspace.group.delete", json!({"id":id})),

        Commands::Surface {
            command: SurfaceCommands::Resume { command },
        } => match command {
            ResumeCommands::Set {
                surface,
                shell,
                kind,
                checkpoint,
                cwd,
                name,
            } => (
                "surface.resume.set",
                json!({"surface_id": surface, "command": shell,
                    "kind": kind, "checkpoint_id": checkpoint, "cwd": cwd, "name": name}),
            ),
            ResumeCommands::Show { surface } => {
                ("surface.resume.show", json!({"surface_id": surface}))
            }
            ResumeCommands::Clear {
                surface,
                checkpoint,
            } => (
                "surface.resume.clear",
                json!({"surface_id": surface, "checkpoint_id": checkpoint}),
            ),
        },
        Commands::Hooks { .. } => unreachable!("hooks are handled before ordinary RPC dispatch"),
        Commands::Restore { .. } => unreachable!("restore executes in the caller terminal"),
        Commands::CodexWrapper { .. } => unreachable!("codex-wrapper runs before socket dispatch"),
        Commands::LocalTmux { .. } | Commands::Tmux { .. } => {
            unreachable!("local-tmux runs before socket dispatch")
        }
        Commands::ListSurfaces { workspace } => match workspace {
            Some(workspace) => ("surface.list", json!({"workspace_id": workspace})),
            None => ("surface.list", json!({"all_workspaces": true})),
        },
        Commands::ListPaneSurfaces { .. } | Commands::Tree { .. } => {
            unreachable!("pane surfaces and tree are assembled client-side")
        }
        Commands::NewSplit {
            direction,
            surface,
            workspace,
            command,
            focus,
        } => (
            "surface.split",
            // Upstream splits the caller's own surface unless a target is named.
            json!({"direction": direction, "workspace_id": workspace,
                "surface_id": surface.clone().or_else(|| workspace.is_none().then(caller_surface).flatten()),
                "initial_input": command, "focus": focus.unwrap_or(false)}),
        ),
        Commands::NewPane {
            r#type,
            direction,
            workspace,
            command,
            focus,
        } => (
            "pane.create",
            json!({"type": r#type, "direction": direction, "workspace_id": workspace,
                "caller_surface_id": caller_surface(),
                "initial_input": command, "focus": focus.unwrap_or(false)}),
        ),
        Commands::NewSurface {
            r#type,
            pane,
            workspace,
            working_directory,
            command,
            focus,
        } => (
            "surface.create",
            json!({"type": r#type, "pane_id": pane, "workspace_id": workspace,
                "caller_surface_id": caller_surface(),
                "working_directory": working_directory.as_deref().map(|path| {
                    std::env::current_dir().map_or_else(|_| path.into(), |cwd| cwd.join(path))
                }),
                "initial_input": command, "focus": focus.unwrap_or(false)}),
        ),
        Commands::Split { direction, id } => {
            let mut p = serde_json::Map::new();
            p.insert("direction".into(), json!(direction));
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("surface.split", Value::Object(p))
        }
        Commands::FocusSurface { id, .. } => ("surface.focus", json!({"id": id})),
        Commands::CloseSurface { id, .. } => ("surface.close", json!({"id": id})),
        Commands::MoveSurface {
            id,
            pane,
            workspace,
            window,
            before,
            after,
            position,
            no_focus,
            focus,
            ..
        } => {
            let mut params = serde_json::Map::new();
            params.insert("id".into(), json!(id));
            // `--focus` is upstream's spelling; without either flag the moved surface keeps
            // the historical focus-the-move behavior.
            params.insert(
                "focus".into(),
                json!(focus.as_ref().copied().unwrap_or(!*no_focus)),
            );
            for (key, value) in [
                ("workspace", workspace),
                ("pane", pane),
                ("window", window),
                ("before", before),
                ("after", after),
            ] {
                if let Some(value) = value {
                    params.insert(key.into(), json!(value));
                }
            }
            if let Some(position) = position {
                params.insert("position".into(), json!(position));
            }
            ("surface.move", Value::Object(params))
        }
        Commands::ReorderSurface {
            id,
            position,
            before,
            after,
            window,
            focus,
            ..
        } => {
            let mut params = serde_json::Map::new();
            params.insert("id".into(), json!(id));
            if let Some(position) = position {
                params.insert("position".into(), json!(position));
            }
            for (key, value) in [("before", before), ("after", after), ("window", window)] {
                if let Some(value) = value {
                    params.insert(key.into(), json!(value));
                }
            }
            // Omitted `--focus` keeps the current selection, unlike `surface.move`.
            if let Some(focus) = focus {
                params.insert("focus".into(), json!(focus));
            }
            ("surface.reorder", Value::Object(params))
        }
        Commands::DragSurfaceToSplit {
            id,
            pane,
            direction,
            ..
        } => (
            "surface.drag_to_split",
            json!({"id": id, "pane": pane, "direction": direction}),
        ),
        Commands::SplitOff {
            surface,
            direction,
            focus,
        } => (
            "surface.split_off",
            // Upstream keeps focus on the calling terminal unless `--focus true` says otherwise.
            json!({"surface_id": surface, "direction": direction,
                "focus": focus.unwrap_or(false)}),
        ),
        Commands::TriggerFlash {
            surface,
            workspace,
            window,
        } => {
            let mut params = serde_json::Map::new();
            for (key, value) in [
                ("surface_id", surface),
                ("workspace_id", workspace),
                ("window_id", window),
            ] {
                if let Some(value) = value {
                    params.insert(key.into(), json!(value));
                }
            }
            ("surface.trigger_flash", Value::Object(params))
        }
        Commands::SendText { text, id } => {
            let mut p = serde_json::Map::new();
            p.insert("text".into(), json!(text));
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("surface.send_text", Value::Object(p))
        }
        Commands::Send {
            text,
            id,
            workspace,
        } => {
            let mut p = serde_json::Map::new();
            p.insert("text".into(), json!(send_text(text)));
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            if let Some(workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            ("surface.send_text", Value::Object(p))
        }
        Commands::SendKey { key, id, workspace } => {
            let mut p = serde_json::Map::new();
            p.insert("key".into(), json!(key));
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            if let Some(workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            ("surface.send_key", Value::Object(p))
        }
        Commands::ReadText { id } => {
            let mut p = serde_json::Map::new();
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("surface.read_text", Value::Object(p))
        }
        Commands::ReadScreen {
            id,
            workspace,
            scrollback,
            lines,
        } => {
            let mut p = serde_json::Map::new();
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            if let Some(workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            // `--lines` reads the scrollback too; the trailing rows are trimmed after the read.
            let method = if *scrollback || lines.is_some() {
                "surface.read_scrollback"
            } else {
                "surface.read_text"
            };
            (method, Value::Object(p))
        }
        Commands::ReadScrollback { id } => ("surface.read_scrollback", json!({"id": id})),
        Commands::Health { id } => {
            let mut p = serde_json::Map::new();
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("surface.health", Value::Object(p))
        }
        Commands::SurfaceHealth { workspace, window } => {
            let mut p = serde_json::Map::new();
            if let Some(workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            if let Some(window) = window {
                p.insert("window_id".into(), json!(window));
            }
            ("surface.health", Value::Object(p))
        }
        Commands::Refresh { id } => {
            let mut p = serde_json::Map::new();
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("surface.refresh", Value::Object(p))
        }

        Commands::ListPanes { workspace } => ("pane.list", json!({"workspace_id": workspace})),
        Commands::FocusPane { id, .. } => {
            let mut p = serde_json::Map::new();
            if let Some(ref id) = id {
                p.insert("id".into(), json!(id));
            }
            ("pane.focus", Value::Object(p))
        }
        Commands::SwapPane {
            workspace,
            pane,
            target_pane,
            focus,
            ..
        } => {
            let mut p = serde_json::Map::new();
            if let Some(ref workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            p.insert("pane_id".into(), json!(pane));
            p.insert("target_pane_id".into(), json!(target_pane));
            p.insert("focus".into(), json!(focus.unwrap_or(false)));
            ("pane.swap", Value::Object(p))
        }
        Commands::BreakPane {
            workspace,
            pane,
            surface,
            focus,
            ..
        } => {
            let mut p = serde_json::Map::new();
            if let Some(ref workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            if let Some(ref pane) = pane {
                p.insert("pane_id".into(), json!(pane));
            }
            if let Some(ref surface) = surface {
                p.insert("surface_id".into(), json!(surface));
            }
            p.insert("focus".into(), json!(focus.unwrap_or(false)));
            ("pane.break", Value::Object(p))
        }
        Commands::JoinPane {
            target_pane,
            workspace,
            pane,
            surface,
            focus,
            ..
        } => {
            let mut p = serde_json::Map::new();
            p.insert("target_pane_id".into(), json!(target_pane));
            if let Some(ref workspace) = workspace {
                p.insert("workspace_id".into(), json!(workspace));
            }
            if let Some(ref pane) = pane {
                p.insert("pane_id".into(), json!(pane));
            }
            if let Some(ref surface) = surface {
                p.insert("surface_id".into(), json!(surface));
            }
            p.insert("focus".into(), json!(focus.unwrap_or(false)));
            ("pane.join", Value::Object(p))
        }
        Commands::LastPane => ("pane.last", json!({})),

        Commands::Settings { .. } | Commands::Shortcuts => ("settings.open", json!({})),
        Commands::ReloadConfig => ("config.reload", json!({})),
        Commands::ListWindows => ("window.list", json!({})),
        Commands::CurrentWindow => ("window.current", json!({})),

        Commands::Layout => ("debug.layout", json!({})),
        Commands::Type { text } => ("debug.type", json!({"text": text})),

        Commands::SetStatus {
            key,
            value,
            icon,
            color,
            priority,
            format,
            url,
            workspace,
        } => (
            "sidebar.set_status",
            json!({"key":key,"value":value,"icon":icon,"color":color,"priority":priority,"format":format,"url":url,"workspace_id":workspace}),
        ),
        Commands::ClearStatus { key, workspace } => (
            "sidebar.clear_status",
            json!({"key":key,"workspace_id":workspace}),
        ),
        Commands::ReportMetaBlock {
            key,
            markdown,
            priority,
            workspace,
        } => (
            "sidebar.report_meta_block",
            json!({"key":key,"markdown":markdown,"priority":priority,"workspace_id":workspace}),
        ),
        Commands::ClearMetaBlock { key, workspace } => (
            "sidebar.clear_meta_block",
            json!({"key":key,"workspace_id":workspace}),
        ),
        Commands::ListMetaBlocks { workspace } => {
            ("sidebar.metadata", json!({"workspace_id":workspace}))
        }
        Commands::Ports { workspace, surface } => (
            "ports.list",
            json!({"workspace_id":workspace,"surface_id":surface}),
        ),
        Commands::ListStatus { workspace } => {
            ("sidebar.metadata", json!({"workspace_id":workspace}))
        }
        Commands::SetProgress {
            value,
            label,
            workspace,
        } => (
            "sidebar.set_progress",
            json!({"value":value,"label":label,"workspace_id":workspace}),
        ),
        Commands::ClearProgress { workspace } => {
            ("sidebar.clear_progress", json!({"workspace_id":workspace}))
        }
        Commands::Log {
            level,
            source,
            workspace,
            message,
        } => (
            "sidebar.log",
            json!({"message":message.join(" "),"level":level,"source":source,"workspace_id":workspace}),
        ),
        Commands::ListLog { workspace, .. } => {
            ("sidebar.metadata", json!({"workspace_id":workspace}))
        }
        Commands::ClearLog { workspace } => {
            ("sidebar.clear_log", json!({"workspace_id":workspace}))
        }
        Commands::SidebarState { workspace } => {
            ("sidebar.state", json!({"workspace_id":workspace}))
        }
        Commands::ListNotifications => ("notification.list", json!({})),
        Commands::Notify {
            workspace,
            surface,
            clear: true,
            ..
        } => {
            if workspace.is_some() || surface.is_some() {
                (
                    "notification.clear",
                    json!({"workspace_id":workspace,"surface_id":surface}),
                )
            } else {
                let mut params = notification_caller_params();
                params["caller"] = json!(true);
                ("notification.clear", params)
            }
        }
        Commands::Notify {
            title,
            subtitle,
            body,
            workspace,
            surface,
            message,
            ..
        } => {
            let body = message.as_ref().unwrap_or(body);
            if workspace.is_some() || surface.is_some() {
                (
                    "notification.create",
                    json!({"title":title,"subtitle":subtitle,"body":body,
                    "workspace_id":workspace,"surface_id":surface}),
                )
            } else {
                let mut params = notification_caller_params();
                params["title"] = json!(title);
                params["subtitle"] = json!(subtitle);
                params["body"] = json!(body);
                ("notification.create_for_caller", params)
            }
        }
        Commands::Notifications { command } => match command {
            args::NotificationCommands::List => ("notification.list", json!({})),
            args::NotificationCommands::Clear {
                caller,
                workspace,
                surface,
            } => {
                let params = if *caller {
                    let mut params = notification_caller_params();
                    params["caller"] = json!(true);
                    params
                } else {
                    json!({"workspace_id":workspace,"surface_id":surface})
                };
                ("notification.clear", params)
            }
            args::NotificationCommands::MarkRead {
                id,
                workspace,
                surface,
                all,
            } => (
                "notification.mark_read",
                json!({"id":id,"workspace_id":workspace,"surface_id":surface,"all":all}),
            ),
            args::NotificationCommands::Dismiss { id, all_read } => {
                ("notification.dismiss", json!({"id":id,"all_read":all_read}))
            }
            args::NotificationCommands::Open { id } => ("notification.open", json!({"id":id})),
            args::NotificationCommands::JumpToUnread => ("notification.jump_to_unread", json!({})),
        },
        Commands::DismissNotification { id, all_read } => {
            ("notification.dismiss", json!({"id":id,"all_read":all_read}))
        }
        Commands::ClearNotifications { workspace, surface } => (
            "notification.clear",
            json!({"workspace_id":workspace,"surface_id":surface}),
        ),
        Commands::ClearNotification { id } => ("notification.clear", json!({"id": id})),

        Commands::RightSidebar { command } => match command {
            args::RightSidebarCommands::Toggle => {
                ("right_sidebar.apply", json!({"action":"toggle"}))
            }
            args::RightSidebarCommands::Show => ("right_sidebar.apply", json!({"action":"show"})),
            args::RightSidebarCommands::Hide => ("right_sidebar.apply", json!({"action":"hide"})),
            args::RightSidebarCommands::Set { mode } => (
                "right_sidebar.apply",
                json!({"action":"set","mode":mode}),
            ),
        },
        Commands::Browser(cmd) => browser_command_to_rpc(cmd),
    }
}

/// Keep the last `limit` log entries of a `sidebar.metadata` reply (upstream `list_log --limit`).
fn log_listing(metadata: &serde_json::Value, limit: Option<usize>) -> serde_json::Value {
    let logs = metadata
        .get("logs")
        .and_then(|logs| logs.as_array())
        .cloned()
        .unwrap_or_default();
    let skip = limit.map_or(0, |limit| logs.len().saturating_sub(limit));
    serde_json::json!({"workspace_id":metadata.get("workspace_id"),"logs":logs[skip..]})
}

/// Expand the `send` escape sequences: `\n` and `\r` become a carriage return,
/// `\t` a tabulation, and any other backslash sequence stays literal.
fn unescape_send_text(text: &str) -> String {
    let mut expanded = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            expanded.push(character);
            continue;
        }
        match characters.next() {
            Some('n') | Some('r') => expanded.push('\r'),
            Some('t') => expanded.push('\t'),
            Some(other) => {
                expanded.push('\\');
                expanded.push(other);
            }
            None => expanded.push('\\'),
        }
    }
    expanded
}

/// Join `send`'s positional words and expand their escapes into terminal text.
fn send_text(text: &[String]) -> String {
    unescape_send_text(&text.join(" "))
}

/// Keep only the trailing `lines` rows of a `read-screen --lines` text field.
fn keep_last_lines(result: &mut serde_json::Value, lines: usize) {
    let Some(text) = result.get("text").and_then(serde_json::Value::as_str) else {
        return;
    };
    let rows: Vec<&str> = text.split('\n').collect();
    let trimmed = rows[rows.len().saturating_sub(lines)..].join("\n");
    if let Some(field) = result.get_mut("text") {
        *field = serde_json::Value::String(trimmed);
    }
}

/// Preserve ambient caller identity separately from explicit command flags; pipes provide no TTY claim.
fn notification_caller_params() -> serde_json::Value {
    serde_json::json!({
        "preferred_workspace_id": std::env::var("CMUX_WORKSPACE_ID").ok().filter(|value| !value.is_empty()),
        "preferred_surface_id": std::env::var("CMUX_SURFACE_ID").ok().filter(|value| !value.is_empty()),
        "preferred_workspace_is_explicit": false,
        "caller_tty": cmux_platform::terminal::caller_tty(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// `--scope` carries the two scopes the settings file has and nothing else.
    #[test]
    fn scope_values_map_onto_the_settings_scopes() {
        let global: settings_json::Scope = args::ScopeArg::Global.into();
        let project: settings_json::Scope = args::ScopeArg::Project.into();
        assert_eq!(global, settings_json::Scope::Global);
        assert_eq!(project, settings_json::Scope::Project);
    }

    /// Preserve explicit workspace naming and directory arguments in the outgoing RPC parameters.
    #[test]
    fn new_workspace_cli_sends_name_and_directory() {
        let cli = Cli::try_parse_from([
            "cmux",
            "new-workspace",
            "--name",
            "Project Alpha",
            "--cwd",
            "/tmp/project-alpha",
        ])
        .expect("workspace arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.create");
        assert_eq!(params["name"], "Project Alpha");
        assert_eq!(params["working_directory"], "/tmp/project-alpha");
    }

    /// Optional move selectors must be absent rather than JSON null so backend defaults apply.
    #[test]
    fn move_surface_omits_unspecified_destination_fields() {
        let cli = Cli::try_parse_from([
            "cmux",
            "move-surface",
            "20000000-0000-4000-8000-000000000002",
            "--workspace",
            "30000000-0000-4000-8000-000000000003",
            "--no-focus",
        ])
        .expect("surface move arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.move");
        assert!(params.get("pane").is_none());
        assert!(params.get("position").is_none());
        assert_eq!(params["focus"], false);
    }

    /// Relative placement, the window and `--focus` reach `surface.move` as their parameters.
    #[test]
    fn move_surface_placement_flags_map_to_parameters() {
        let cli = Cli::try_parse_from([
            "cmux",
            "move-surface",
            "surface:3",
            "--before",
            "surface:1",
            "--window",
            "window:1",
            "--focus",
            "false",
        ])
        .expect("surface move arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.move");
        assert_eq!(params["id"], "surface:3");
        assert_eq!(params["before"], "surface:1");
        assert_eq!(params["window"], "window:1");
        assert_eq!(params["focus"], false);
        assert!(params.get("after").is_none());
        assert!(params.get("position").is_none());
    }

    /// `swap-pane` forwards both pane targets, the optional workspace and focus.
    #[test]
    fn swap_pane_flags_map_to_parameters() {
        let cli = Cli::try_parse_from([
            "cmux",
            "swap-pane",
            "--workspace",
            "workspace:2",
            "--pane",
            "pane:1",
            "--target-pane",
            "pane:2",
            "--focus",
            "true",
        ])
        .expect("swap pane arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "pane.swap");
        assert_eq!(params["workspace_id"], "workspace:2");
        assert_eq!(params["pane_id"], "pane:1");
        assert_eq!(params["target_pane_id"], "pane:2");
        assert_eq!(params["focus"], true);
    }

    /// `rename-tab` is `tab.action rename` with the tab and the joined title words.
    #[test]
    fn rename_tab_maps_to_tab_action() {
        let cli = Cli::try_parse_from(["cmux", "rename-tab", "--tab", "surface:3", "build", "logs"])
            .expect("rename-tab should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "tab.action");
        assert_eq!(params["action"], "rename");
        assert_eq!(params["title"], "build logs");
    }

    /// `join-pane` forwards the target, the given source and focus false by default.
    #[test]
    fn join_pane_flags_map_to_parameters() {
        let cli = Cli::try_parse_from(["cmux", "join-pane", "--target-pane", "pane:2", "--pane", "pane:1"])
            .expect("join pane arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "pane.join");
        assert_eq!(params["target_pane_id"], "pane:2");
        assert_eq!(params["pane_id"], "pane:1");
        assert!(params.get("surface_id").is_none());
        assert_eq!(params["focus"], false);
    }

    /// `break-pane` forwards only the targets it was given, and focus false by default.
    #[test]
    fn break_pane_flags_map_to_parameters() {
        let cli = Cli::try_parse_from(["cmux", "break-pane", "--surface", "surface:3"])
            .expect("break pane arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "pane.break");
        assert_eq!(params["surface_id"], "surface:3");
        assert!(params.get("pane_id").is_none() && params.get("workspace_id").is_none());
        assert_eq!(params["focus"], false);
    }

    /// Reorders carry their named anchor and drop the position they do not use.
    #[test]
    fn reorder_placement_maps_to_parameters() {
        let mut cli = Cli::try_parse_from(["cmux", "reorder-surface", "surface:3", "--before", "surface:1"])
            .expect("surface reorder arguments should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.reorder");
        assert_eq!(params["id"], "surface:3");
        assert_eq!(params["before"], "surface:1");
        assert!(params.get("position").is_none());
        assert!(params.get("after").is_none());
        // Without `--focus` the server keeps the current selection.
        assert!(params.get("focus").is_none());

        let cli = Cli::try_parse_from([
            "cmux",
            "reorder-surface",
            "surface:3",
            "1",
            "--focus",
            "true",
        ])
        .expect("focus reorder should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.reorder");
        assert_eq!(params["focus"], true);

        let mut cli = Cli::try_parse_from([
            "cmux",
            "reorder-workspace",
            "--workspace",
            "workspace:2",
            "--after",
            "workspace:1",
            "--window",
            "window:1",
        ])
        .expect("workspace reorder arguments should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.reorder");
        assert_eq!(params["id"], "workspace:2");
        assert_eq!(params["after"], "workspace:1");
        assert_eq!(params["window"], "window:1");
        assert!(params.get("position").is_none());
        assert!(params.get("dry_run").is_none());

        let mut cli = Cli::try_parse_from([
            "cmux",
            "reorder-workspace",
            "workspace:3",
            "0",
            "--dry-run",
        ])
        .expect("dry-run reorder should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.reorder");
        assert_eq!(params["id"], "workspace:3");
        assert_eq!(params["position"], 0);
        assert_eq!(params["dry_run"], true);
    }

    /// `workspace-action` sends upstream's parameter names with the normalized action.
    #[test]
    fn workspace_action_maps_to_its_method() {
        let mut cli = Cli::try_parse_from([
            "cmux",
            "workspace-action",
            "--action",
            "set-color",
            "--workspace",
            "workspace:2",
            "--color",
            "#336699",
        ])
        .expect("workspace-action should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.action");
        assert_eq!(params["action"], "set_color");
        assert_eq!(params["workspace_id"], "workspace:2");
        assert_eq!(params["color"], "#336699");
        assert!(params.get("window_id").is_none());
        assert!(params.get("title").is_none());

        // Actions without a value carry nothing but their name and target.
        let mut cli =
            Cli::try_parse_from(["cmux", "workspace-action", "--action", "move-top"])
                .expect("workspace-action should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.action");
        assert_eq!(params["action"], "move_top");
        assert_eq!(params.as_object().map(serde_json::Map::len), Some(1));
    }

    /// `tab-action` sends upstream's parameter names with the normalized action.
    #[test]
    fn tab_action_maps_to_its_method() {
        let mut cli = Cli::try_parse_from([
            "cmux",
            "tab-action",
            "--action",
            "new-terminal-right",
            "--surface",
            "surface:3",
            "--focus",
            "true",
        ])
        .expect("tab-action should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "tab.action");
        assert_eq!(params["action"], "new_terminal_right");
        assert_eq!(params["surface_id"], "surface:3");
        assert_eq!(params["focus"], true);
        assert!(params.get("workspace_id").is_none());

        // Without `--focus` the server keeps the current focus.
        let mut cli =
            Cli::try_parse_from(["cmux", "tab-action", "--action", "close-right"])
                .expect("tab-action should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "tab.action");
        assert_eq!(params["action"], "close_right");
        assert!(params.get("focus").is_none());
    }

    /// `surface-health` lists a workspace through `surface.health`; `health --id` stays single.
    #[test]
    fn surface_health_maps_to_its_method() {
        let cli = Cli::try_parse_from(["cmux", "surface-health", "--workspace", "workspace:2"])
            .expect("surface-health should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.health");
        assert_eq!(params["workspace_id"], "workspace:2");
        assert!(params.get("id").is_none());

        let cli = Cli::try_parse_from(["cmux", "surface-health"]).expect("bare should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.health");
        assert_eq!(params.as_object().map(serde_json::Map::len), Some(0));

        let cli = Cli::try_parse_from(["cmux", "health", "--id", "surface:3"])
            .expect("health should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.health");
        assert_eq!(params["id"], "surface:3");
    }

    /// `trigger-flash` sends `surface.trigger_flash` with only the handles it was given.
    #[test]
    fn trigger_flash_maps_to_its_method() {
        let cli = Cli::try_parse_from(["cmux", "trigger-flash", "--surface", "surface:3"])
            .expect("trigger-flash should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.trigger_flash");
        assert_eq!(params["surface_id"], "surface:3");
        assert!(params.get("workspace_id").is_none());
        assert!(params.get("window_id").is_none());

        let cli = Cli::try_parse_from(["cmux", "trigger-flash"]).expect("bare flash should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.trigger_flash");
        assert_eq!(params.as_object().map(serde_json::Map::len), Some(0));
    }

    /// `move-tab-to-new-workspace` is upstream's move action on `tab.action` with its flags.
    #[test]
    fn move_tab_to_new_workspace_maps_to_tab_action() {
        let mut cli = Cli::try_parse_from([
            "cmux",
            "move-tab-to-new-workspace",
            "--surface",
            "surface:4",
            "--title",
            "Detached",
            "--focus",
            "true",
        ])
        .expect("move-tab-to-new-workspace should parse");
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "tab.action");
        assert_eq!(params["action"], "move_to_new_workspace");
        assert_eq!(params["surface_id"], "surface:4");
        assert_eq!(params["title"], "Detached");
        assert_eq!(params["focus"], true);

        let cli = Cli::try_parse_from(["cmux", "detach-tab"]).expect("alias should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "tab.action");
        assert_eq!(params["action"], "move_to_new_workspace");
        assert!(params.get("focus").is_none());
    }

    /// `workspace list|current` dispatch onto the two workspace readers they mirror.
    #[test]
    fn workspace_namespace_list_and_current_map_to_their_verbs() {
        use args::WorkspaceCommands;
        let expanded = expand_workspace_namespace(Commands::Workspace(WorkspaceCommands::List));
        assert!(matches!(expanded, Commands::ListWorkspaces));
        assert_eq!(command_to_rpc(&expanded).0, "workspace.list");

        let expanded =
            expand_workspace_namespace(Commands::Workspace(WorkspaceCommands::Current));
        assert!(matches!(expanded, Commands::CurrentWorkspace));
        assert_eq!(command_to_rpc(&expanded).0, "workspace.current");
    }

    /// `split-off` keeps upstream's focus default and names its surface.
    #[test]
    fn split_off_maps_to_its_method() {
        let cli = Cli::try_parse_from(["cmux", "split-off", "--surface", "surface:4", "left"])
            .expect("split-off arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.split_off");
        assert_eq!(params["surface_id"], "surface:4");
        assert_eq!(params["direction"], "left");
        assert_eq!(params["focus"], false);

        let cli = Cli::try_parse_from([
            "cmux",
            "split-off",
            "--surface",
            "surface:4",
            "down",
            "--focus",
            "true",
        ])
        .expect("split-off arguments should parse");
        let (_, params) = command_to_rpc(&cli.command);
        assert_eq!(params["focus"], true);
    }

    /// `workspace <sub>` expands onto the legacy verb and reaches the same socket method.
    #[test]
    fn workspace_namespace_expands_to_the_legacy_verbs() {
        let mut cli = Cli::try_parse_from(["cmux", "workspace", "select", "--workspace", "workspace:2"])
            .expect("workspace select should parse");
        cli.command = expand_workspace_namespace(cli.command);
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.select");
        assert_eq!(params["id"], "workspace:2");

        let mut cli = Cli::try_parse_from([
            "cmux",
            "workspace",
            "create",
            "--name",
            "Plan",
            "--cwd",
            "/srv",
            "--command",
            "ls",
        ])
        .expect("workspace create should parse");
        cli.command = expand_workspace_namespace(cli.command);
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.create");
        assert_eq!(params["name"], "Plan");
        assert_eq!(params["working_directory"], "/srv");
        assert_eq!(params["initial_input"], "ls");

        let mut cli = Cli::try_parse_from(["cmux", "workspace", "close", "workspace:3"])
            .expect("workspace close should parse");
        cli.command = expand_workspace_namespace(cli.command);
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.close");
        assert_eq!(params["id"], "workspace:3");

        let mut cli = Cli::try_parse_from([
            "cmux",
            "workspace",
            "rename",
            "--workspace",
            "workspace:2",
            "--",
            "New name",
        ])
        .expect("workspace rename should parse");
        cli.command = expand_workspace_namespace(cli.command);
        handles::canonicalize(&mut cli).expect("canonicalize");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.rename");
        assert_eq!(params["id"], "workspace:2");
        assert_eq!(params["name"], "New name");
    }

    /// The description commands reach the workspace by uuid, set and clear apart.
    #[test]
    fn description_commands_map_to_their_socket_methods() {
        let cli = Cli::try_parse_from([
            "cmux",
            "set-description",
            "20000000-0000-4000-8000-000000000002",
            "Refreshing investor metrics",
        ])
        .expect("set-description arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.set_description");
        assert_eq!(params["id"], "20000000-0000-4000-8000-000000000002");
        assert_eq!(params["description"], "Refreshing investor metrics");

        let cli = Cli::try_parse_from([
            "cmux",
            "clear-description",
            "20000000-0000-4000-8000-000000000002",
        ])
        .expect("clear-description arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "workspace.clear_description");
        assert!(params.get("description").is_none());
    }

    /// Every right sidebar subcommand maps onto the one `right_sidebar.apply` socket method.
    #[test]
    fn right_sidebar_subcommands_map_to_parameters() {
        for (argv, action, mode) in [
            (
                vec!["right-sidebar", "toggle"],
                "toggle",
                None,
            ),
            (vec!["right-sidebar", "show"], "show", None),
            (vec!["right-sidebar", "hide"], "hide", None),
            (vec!["right-sidebar", "set", "files"], "set", Some("files")),
        ] {
            let mut full = vec!["cmux"];
            full.extend(argv);
            let cli = Cli::try_parse_from(&full).expect("right-sidebar arguments should parse");
            let (method, params) = command_to_rpc(&cli.command);
            assert_eq!(method, "right_sidebar.apply");
            assert_eq!(params["action"], action);
            assert_eq!(params.get("mode").and_then(|value| value.as_str()), mode);
        }
    }

    /// An explicit socket wins, then `CMUX_SOCKET`, then `CMUX_SOCKET_PATH`, ignoring blanks.
    #[test]
    fn socket_override_follows_flag_then_modern_then_legacy() {
        assert_eq!(
            first_non_blank([Some("/flag"), Some("/modern"), Some("/legacy")]).as_deref(),
            Some("/flag")
        );
        assert_eq!(
            first_non_blank([None, Some("/modern"), Some("/legacy")]).as_deref(),
            Some("/modern")
        );
        assert_eq!(
            first_non_blank([None, None, Some("/legacy")]).as_deref(),
            Some("/legacy")
        );
        assert_eq!(first_non_blank([None, Some("  "), Some("")]), None);
        assert_eq!(first_non_blank([None, None, None]), None);
    }

    /// Identify carries the caller anchors and the window the command named.
    #[test]
    fn identify_sends_window_and_caller() {
        let cli = Cli::try_parse_from([
            "cmux",
            "identify",
            "--workspace",
            "workspace:2",
            "--surface",
            "surface:8",
            "--window",
            "window:1",
        ])
        .expect("identify arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "system.identify");
        assert_eq!(params["window_id"], "window:1");
        assert_eq!(params["caller"]["workspace_id"], "workspace:2");
        assert_eq!(params["caller"]["surface_id"], "surface:8");
    }

    /// `--no-caller` keeps the window and drops the caller anchor entirely.
    #[test]
    fn identify_without_caller_keeps_only_the_window() {
        let cli = Cli::try_parse_from(["cmux", "identify", "--window", "window:1", "--no-caller"])
            .expect("identify arguments should parse");
        let (_, params) = command_to_rpc(&cli.command);
        assert_eq!(params["window_id"], "window:1");
        assert!(params.get("caller").is_none());
    }

    /// An identification without any anchor asks only for the focused topology.
    #[test]
    fn identify_without_anchors_sends_no_caller() {
        let cli = Cli::try_parse_from(["cmux", "identify"]).expect("identify should parse");
        let (_, params) = command_to_rpc(&cli.command);
        assert_eq!(params, serde_json::json!({}));
    }

    /// `send` joins its words and expands only `\n`, `\r` and `\t`.
    #[test]
    fn send_joins_words_and_expands_escapes() {
        assert_eq!(unescape_send_text("a\\nb"), "a\rb");
        assert_eq!(unescape_send_text("a\\rb"), "a\rb");
        assert_eq!(unescape_send_text("x\\ty"), "x\ty");
        assert_eq!(unescape_send_text("no escapes"), "no escapes");
        assert_eq!(
            send_text(&["echo".to_string(), "hi\\n".to_string()]),
            "echo hi\r"
        );
    }

    /// `send` and `read-screen` reach the socket methods their options select.
    #[test]
    fn send_and_read_screen_map_to_their_socket_methods() {
        let cli = Cli::try_parse_from(["cmux", "send", "--surface", "surface:2", "echo", "hi\\n"])
            .expect("send arguments should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.send_text");
        assert_eq!(params["text"], "echo hi\r");
        assert_eq!(params["id"], "surface:2");

        let cli = Cli::try_parse_from(["cmux", "read-screen"]).expect("read-screen should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "surface.read_text");
        assert_eq!(params, serde_json::json!({}));

        for arguments in [
            &["cmux", "read-screen", "--scrollback"][..],
            &["cmux", "read-screen", "--lines", "20"][..],
            &[
                "cmux",
                "read-screen",
                "--surface",
                "surface:3",
                "--lines",
                "5",
            ][..],
        ] {
            let cli = Cli::try_parse_from(arguments).expect("read-screen should parse");
            let (method, params) = command_to_rpc(&cli.command);
            assert_eq!(method, "surface.read_scrollback", "{arguments:?}");
            let _ = params;
        }
    }

    /// `--lines N` keeps the trailing rows of the text field it was given.
    #[test]
    fn read_screen_lines_keep_the_tail() {
        let mut result = serde_json::json!({"text": "a\nb\nc"});
        keep_last_lines(&mut result, 2);
        assert_eq!(result["text"], "b\nc");
        // A response without a text field is left untouched.
        let mut empty = serde_json::json!({"id": "surface:3"});
        keep_last_lines(&mut empty, 1);
        assert_eq!(empty, serde_json::json!({"id": "surface:3"}));
    }

    /// `browser get` reads values through its nested verbs, surface first in the subcommand.
    #[test]
    fn browser_get_group_maps_to_read_methods() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "get",
            "attr",
            "surface:3",
            "#link",
            "href",
        ])
        .expect("positional attribute name should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.get.attr");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["selector"], "#link");
        assert_eq!(params["attr"], "href");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "get",
            "attr",
            "surface:3",
            "#link",
            "href",
            "--attr",
            "id",
        ])
        .expect("--attr should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.get.attr");
        // `--attr` wins over the positional name.
        assert_eq!(params["attr"], "id");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "get",
            "styles",
            "surface:3",
            "#box",
            "--property",
            "color",
        ])
        .expect("get styles should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.get.styles");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["selector"], "#box");
        assert_eq!(params["property"], "color");
    }

    /// `browser is` probes element state with the surface first.
    #[test]
    fn browser_is_group_maps_to_state_probes() {
        let cli = Cli::try_parse_from(["cmux", "browser", "is", "checked", "surface:3", "#agree"])
            .expect("is checked should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.is.checked");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["selector"], "#agree");
    }

    /// `frame` selects the main frame or an element by selector.
    #[test]
    fn browser_frame_selects_main_or_an_element() {
        let cli = Cli::try_parse_from(["cmux", "browser", "frame", "surface:3", "main"])
            .expect("frame main should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.frame.main");
        assert_eq!(params["surface_ref"], "surface:3");
        assert!(params.get("selector").is_none());

        let cli = Cli::try_parse_from(["cmux", "browser", "frame", "surface:3", "#f"])
            .expect("frame selector should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.frame.select");
        assert_eq!(params["selector"], "#f");
    }

    /// `dialog accept` joins its words into one response text.
    #[test]
    fn browser_dialog_accept_joins_its_words() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "dialog",
            "accept",
            "surface:3",
            "bonjour",
            "toi",
        ])
        .expect("dialog accept should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.dialog.accept");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["text"], "bonjour toi");
    }

    /// `console` and `errors` default to listing and honour an explicit `clear`.
    #[test]
    fn browser_console_and_errors_pick_their_action() {
        let cli = Cli::try_parse_from(["cmux", "browser", "console", "surface:3"])
            .expect("console should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.console.list");
        assert_eq!(params["surface_ref"], "surface:3");

        let cli = Cli::try_parse_from(["cmux", "browser", "errors", "surface:3", "clear"])
            .expect("errors clear should parse");
        let (method, _) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.errors.clear");
    }

    /// `scroll` keeps its direction form and adds the upstream offset forms.
    #[test]
    fn browser_scroll_keeps_direction_and_adds_offsets() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "scroll",
            "surface:3",
            "--selector",
            "#t",
            "--dy",
            "200",
        ])
        .expect("selector scroll should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.scroll");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["selector"], "#t");
        assert_eq!(params["dy"], 200);
        assert!(params.get("direction").is_none());

        let cli = Cli::try_parse_from(["cmux", "browser", "scroll", "surface:3", "-120"])
            .expect("integer scroll should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.scroll");
        assert_eq!(params["dy"], -120);

        let cli = Cli::try_parse_from(["cmux", "browser", "scroll", "surface:3", "down"])
            .expect("directional scroll should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.scroll");
        assert_eq!(params["direction"], "down");
        assert_eq!(params["amount"], 300);
    }

    /// `viewport` maps sizes to its method; reset and missing numbers fail before connecting.
    #[test]
    fn browser_viewport_maps_sizes_and_rejects_reset() {
        let cli = Cli::try_parse_from(["cmux", "browser", "viewport", "surface:3", "800", "600"])
            .expect("viewport sizes should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.viewport");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["width"], 800);
        assert_eq!(params["height"], 600);

        // agent-browser documents no reset verb, so it parses but is refused clearly.
        let cli = Cli::try_parse_from(["cmux", "browser", "viewport", "surface:3", "reset"])
            .expect("viewport reset should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("viewport reset must fail"),
        };
        assert_eq!(
            message,
            "agent-browser has no viewport reset; specify <width> <height>"
        );

        // A missing height parses but is refused before any connection.
        let cli = Cli::try_parse_from(["cmux", "browser", "viewport", "surface:3", "800"])
            .expect("viewport width should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("viewport without a height must fail"),
        };
        assert_eq!(
            message,
            "browser viewport requires <width> <height> (positive pixels)"
        );
    }

    /// `cookies` picks get, set or clear; set needs a name and value, the rest takes none.
    #[test]
    fn browser_cookies_pick_their_action() {
        let cli = Cli::try_parse_from(["cmux", "browser", "cookies", "surface:3"])
            .expect("cookies should default to get");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.cookies.get");
        assert_eq!(params["surface_ref"], "surface:3");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "cookies",
            "surface:3",
            "set",
            "id",
            "7",
            "--httpOnly",
            "--sameSite",
            "Lax",
        ])
        .expect("cookies set should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.cookies.set");
        assert_eq!(params["name"], "id");
        assert_eq!(params["value"], "7");
        assert_eq!(params["httpOnly"], true);
        assert_eq!(params["sameSite"], "Lax");

        let cli = Cli::try_parse_from(["cmux", "browser", "cookies", "surface:3", "clear"])
            .expect("cookies clear should parse");
        let (method, _) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.cookies.clear");

        // Set without a value is refused, and an unknown action never parses.
        let cli = Cli::try_parse_from(["cmux", "browser", "cookies", "surface:3", "set", "id"])
            .expect("cookies set should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("cookies set without a value must fail"),
        };
        assert_eq!(message, "browser cookies set requires <name> <value>");
        assert!(
            Cli::try_parse_from(["cmux", "browser", "cookies", "surface:3", "freeze"]).is_err()
        );
    }

    /// `storage` reads the local or session store; anything else never parses.
    #[test]
    fn browser_storage_reads_either_store() {
        for (store, method) in [
            ("local", "browser.storage.local"),
            ("session", "browser.storage.session"),
        ] {
            let cli = Cli::try_parse_from(["cmux", "browser", "storage", "surface:3", store])
                .expect("storage store should parse");
            let (actual, params) = command_to_rpc(&cli.command);
            assert_eq!(actual, method, "{store}");
            assert_eq!(params["surface_ref"], "surface:3");
        }
        assert!(
            Cli::try_parse_from(["cmux", "browser", "storage", "surface:3", "disk"]).is_err()
        );
    }

    /// `addinitscript` sends `script`, `addstyle` and `addscript` send `content`.
    #[test]
    fn browser_script_verbs_map_to_their_methods() {
        for (verb, method, field, payload) in [
            ("addinitscript", "browser.addinitscript", "script", "window.x = 1;"),
            ("addstyle", "browser.addstyle", "content", "body { color: red; }"),
            ("addscript", "browser.addscript", "content", "alert(1);"),
        ] {
            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", payload])
                .expect("script verb should parse");
            let (actual, params) = command_to_rpc(&cli.command);
            assert_eq!(actual, method, "{verb}");
            assert_eq!(params["surface_ref"], "surface:3");
            assert_eq!(params[field], payload, "{verb}");
        }

        // Empty scripts parse but are refused before any connection.
        for (verb, message) in [
            (
                "addinitscript",
                "browser addinitscript requires a non-empty <script>",
            ),
            ("addstyle", "browser addstyle requires a non-empty <css>"),
            ("addscript", "browser addscript requires a non-empty <script>"),
        ] {
            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "  "])
                .expect("empty script should parse");
            let error = match run(cli) {
                Err(CliError::Command(error)) => error,
                _ => panic!("empty {verb} must fail"),
            };
            assert_eq!(error, message, "{verb}");
        }
    }

    /// `download` clicks a selector into a file; `download-wait` polls for it.
    #[test]
    fn browser_download_maps_click_and_wait() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "download",
            "surface:3",
            "#dl",
            "/tmp/file.zip",
        ])
        .expect("download should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.download");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["selector"], "#dl");
        assert_eq!(params["path"], "/tmp/file.zip");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "download-wait",
            "surface:3",
            "--timeout",
            "4000",
            "--path",
            "/tmp/file.zip",
        ])
        .expect("download-wait should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.download.wait");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["timeout"], 4000);
        assert_eq!(params["path"], "/tmp/file.zip");

        // Bare `download-wait` parses with nulls, like `screenshot` without `--out`.
        let cli = Cli::try_parse_from(["cmux", "browser", "download-wait", "surface:3"])
            .expect("download-wait should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.download.wait");
        assert!(params["timeout"].is_null());
        assert!(params["path"].is_null());

        // A missing download path never parses.
        assert!(
            Cli::try_parse_from(["cmux", "browser", "download", "surface:3", "#dl"]).is_err()
        );
    }

    /// `offline` toggles the flag, defaulting to on.
    #[test]
    fn browser_offline_maps_state() {
        let cli = Cli::try_parse_from(["cmux", "browser", "offline", "surface:3"])
            .expect("offline should default to on");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.offline");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["offline"], true);

        let cli = Cli::try_parse_from(["cmux", "browser", "offline", "surface:3", "off"])
            .expect("offline off should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.offline");
        assert_eq!(params["offline"], false);

        assert!(Cli::try_parse_from(["cmux", "browser", "offline", "surface:3", "maybe"]).is_err());
    }

    /// `geolocation` sends coordinates; out-of-range pairs fail before connecting.
    #[test]
    fn browser_geolocation_maps_coords_and_rejects_out_of_bounds() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "geolocation",
            "surface:3",
            "1.0",
            "2.0",
        ])
        .expect("geolocation should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.geolocation");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["latitude"], 1.0);
        assert_eq!(params["longitude"], 2.0);

        for (lat, lng) in [("91.0", "2.0"), ("-91.0", "2.0"), ("1.0", "181.0"), ("1.0", "-181.0")] {
            let cli = Cli::try_parse_from(["cmux", "browser", "geolocation", "surface:3", lat, lng])
                .expect("out-of-range coords should parse");
            let message = match run(cli) {
                Err(CliError::Command(message)) => message,
                _ => panic!("geolocation {lat},{lng} must fail"),
            };
            assert_eq!(
                message,
                "browser geolocation requires <lat> in [-90, 90] and <lng> in [-180, 180]"
            );
        }
    }

    /// `trace` and `har` start empty and stop into a file; start with a path fails.
    #[test]
    fn browser_trace_and_har_map_start_stop() {
        for (verb, start, stop) in [
            ("trace", "browser.trace.start", "browser.trace.stop"),
            ("har", "browser.har.start", "browser.har.stop"),
        ] {
            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "start"])
                .expect("recorder start should parse");
            let (method, params) = command_to_rpc(&cli.command);
            assert_eq!(method, start, "{verb}");
            assert_eq!(params["surface_ref"], "surface:3");

            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "stop", "/tmp/x"])
                .expect("recorder stop should parse");
            let (method, params) = command_to_rpc(&cli.command);
            assert_eq!(method, stop, "{verb}");
            assert_eq!(params["path"], "/tmp/x");

            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "start", "/tmp/x"])
                .expect("recorder start with path should parse");
            let message = match run(cli) {
                Err(CliError::Command(message)) => message,
                _ => panic!("{verb} start with a path must fail"),
            };
            assert_eq!(message, format!("browser {verb} start takes no [path]"), "{verb}");
            assert!(
                Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "freeze"]).is_err()
            );
        }
    }

    /// `network` routes, unroutes or lists; `--abort` with `--body` fails.
    #[test]
    fn browser_network_maps_route_unroute_requests() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "network",
            "surface:3",
            "route",
            "**/api/*",
            "--abort",
        ])
        .expect("network route should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.network.route");
        assert_eq!(params["surface_ref"], "surface:3");
        assert_eq!(params["url"], "**/api/*");
        assert_eq!(params["abort"], true);

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "network",
            "surface:3",
            "route",
            "**/api/*",
            "--body",
            "{\"ok\":true}",
            "--resource-type",
            "xhr,fetch",
        ])
        .expect("network route with body should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.network.route");
        assert_eq!(params["body"], "{\"ok\":true}");
        assert_eq!(params["resourceType"], "xhr,fetch");

        let cli = Cli::try_parse_from(["cmux", "browser", "network", "surface:3", "unroute"])
            .expect("network unroute should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.network.unroute");
        assert!(params["url"].is_null());

        let cli = Cli::try_parse_from(["cmux", "browser", "network", "surface:3", "requests"])
            .expect("network requests should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.network.requests");
        assert_eq!(params["surface_ref"], "surface:3");

        // `--abort` with `--body` is refused before any connection.
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "network",
            "surface:3",
            "route",
            "**/api/*",
            "--abort",
            "--body",
            "{}",
        ])
        .expect("conflicting route should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("network route with --abort and --body must fail"),
        };
        assert_eq!(
            message,
            "browser network route refuses --abort with --body together"
        );

        // Route without a URL is refused, and an unknown action never parses.
        let cli = Cli::try_parse_from(["cmux", "browser", "network", "surface:3", "route"])
            .expect("route without url should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("network route without a url must fail"),
        };
        assert_eq!(message, "browser network route requires <url>");
        assert!(
            Cli::try_parse_from(["cmux", "browser", "network", "surface:3", "freeze"]).is_err()
        );
    }

    /// `fill` without text clears the field instead of failing to parse.
    #[test]
    fn fill_without_text_defaults_to_empty() {
        let cli = Cli::try_parse_from(["cmux", "browser", "fill", "surface:3", "#i"])
            .expect("fill without text should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.fill");
        assert_eq!(params["text"], "");
    }

    /// The upstream aliases `key`, `navigate` and `url` reach the same methods.
    #[test]
    fn browser_aliases_reach_their_methods() {
        let cli = Cli::try_parse_from(["cmux", "browser", "key", "surface:3", "Enter"])
            .expect("key alias should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.press");
        assert_eq!(params["key"], "Enter");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "navigate",
            "surface:3",
            "https://example.com",
        ])
        .expect("navigate alias should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.goto");
        assert_eq!(params["url"], "https://example.com");

        let cli = Cli::try_parse_from(["cmux", "browser", "url", "surface:3"])
            .expect("url alias should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.url");
        assert_eq!(params["surface_ref"], "surface:3");
    }

    /// `snapshot S -i` is the short form of `--interactive`.
    #[test]
    fn snapshot_accepts_the_short_interactive_flag() {
        let cli = Cli::try_parse_from(["cmux", "browser", "snapshot", "surface:3", "-i"])
            .expect("snapshot -i should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.snapshot");
        assert_eq!(params["interactive"], true);
        assert_eq!(params["surface_ref"], "surface:3");
    }

    /// The simple action verbs each reach their own socket method.
    #[test]
    fn browser_action_verbs_map_to_their_methods() {
        for (verb, method) in [
            ("dblclick", "browser.dblclick"),
            ("focus", "browser.focus"),
            ("check", "browser.check"),
            ("uncheck", "browser.uncheck"),
            ("highlight", "browser.highlight"),
        ] {
            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "#b"])
                .expect("verb should parse");
            let (actual, params) = command_to_rpc(&cli.command);
            assert_eq!(actual, method, "{verb}");
            assert_eq!(params["surface_ref"], "surface:3");
            assert_eq!(params["selector"], "#b");
        }
        for (verb, method) in [("keydown", "browser.keydown"), ("keyup", "browser.keyup")] {
            let cli = Cli::try_parse_from(["cmux", "browser", verb, "surface:3", "Enter"])
                .expect("verb should parse");
            let (actual, params) = command_to_rpc(&cli.command);
            assert_eq!(actual, method, "{verb}");
            assert_eq!(params["key"], "Enter");
        }
    }

    /// `state` and `screenshot --out` deliver absolute paths, `--out` omitted stays null.
    #[test]
    fn browser_state_and_screenshot_paths_are_absolute() {
        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "state",
            "save",
            "surface:3",
            "/tmp/state.json",
        ])
        .expect("state save should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.state.save");
        assert_eq!(params["path"], "/tmp/state.json");

        let cli = Cli::try_parse_from([
            "cmux",
            "browser",
            "screenshot",
            "surface:3",
            "--out",
            "/tmp/shot.png",
        ])
        .expect("screenshot --out should parse");
        let (method, params) = command_to_rpc(&cli.command);
        assert_eq!(method, "browser.screenshot");
        assert_eq!(params["path"], "/tmp/shot.png");

        let cli = Cli::try_parse_from(["cmux", "browser", "screenshot", "surface:3"])
            .expect("screenshot should parse");
        let (_, params) = command_to_rpc(&cli.command);
        assert!(params["path"].is_null());
    }

    /// Browser usage errors are command errors reported before any connection.
    #[test]
    fn browser_usage_errors_are_reported_before_connecting() {
        let cli = Cli::try_parse_from(["cmux", "browser", "get", "attr", "surface:3", "#i"])
            .expect("get attr should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("get attr without a name must fail"),
        };
        assert_eq!(message, "browser get attr requires --attr <name>");

        let cli = Cli::try_parse_from(["cmux", "browser", "scroll", "surface:3"])
            .expect("scroll should parse");
        let message = match run(cli) {
            Err(CliError::Command(message)) => message,
            _ => panic!("scroll without a direction must fail"),
        };
        assert_eq!(
            message,
            "browser scroll requires a direction (up/down/left/right) or --dx/--dy"
        );
    }

    /// Browser page fields are read from `data` first, then from the top level.
    #[test]
    fn browser_page_fields_fall_back_to_the_top_level() {
        assert_eq!(
            browser_page_field(
                &serde_json::json!({"success": true, "data": {"url": "https://x"}}),
                "url"
            ),
            "https://x"
        );
        assert_eq!(
            browser_page_field(&serde_json::json!({"title": "Page"}), "title"),
            "Page"
        );
        assert_eq!(browser_page_field(&serde_json::json!({}), "url"), "");
    }
}
