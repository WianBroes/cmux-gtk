# Local desktop updates

Run `bash scripts/prepare-host-update.sh` from the trusted Linux checkout to test and stage the current source. Use a separate build directory from the running executable. No remote build is fetched. This updates cmux-app only.

The desktop menu and paired Android settings confirm the staged digest. The user service cmux-update runs independently of the terminal. It requires the default cmux data directory, a managed cmux-*.service, ~/.local/bin/cmux-app, Python 3.11+, systemd and the Tailscale listener on 7443. Ordinary shell launches are unsupported. Commands in terminals may stop. A fresh session snapshot is required before switching.

Check `journalctl --user -u cmux-update` after a switch. Three consecutive checks verify the running binary, workspace availability and mobile chat. Startup failure triggers recovery from the saved executable and snapshot. The update directory under ~/.local/share/cmux retains backups. Test the switch and recovery with `python3 scripts/test-update-host.py`.
