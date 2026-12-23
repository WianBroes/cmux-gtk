use anyhow::{bail, Result};

/// Only the local build pipeline can stage an executable. Clients pin its digest.
pub fn pending_host_update() -> Option<String> {
    host_update_key("pending")
}

pub fn host_update_key(marker: &str) -> Option<String> {
    let path = crate::session::session_path()
        .with_file_name("updates")
        .join(marker);
    std::fs::read_to_string(path)
        .ok()
        .filter(|key| key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub fn restart_host(state: &crate::app_state::AppState, key: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if pending_host_update().as_deref() != Some(key) {
        bail!("Update changed or unavailable");
    }
    let inode = crate::session::session_path().metadata()?.ino();
    state.trigger_session_save();
    let result = std::process::Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--unit=cmux-update",
            "/usr/bin/python3",
            "-c",
            include_str!("../scripts/update-host.py"),
            "apply",
            &std::process::id().to_string(),
            key,
            &inode.to_string(),
        ])
        .output()?;
    if !result.status.success() {
        bail!("Cannot start cmux-update");
    }
    Ok(())
}
