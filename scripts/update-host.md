# Local desktop updates

Run `bash scripts/prepare-host-update.sh` from the trusted Linux checkout to test and stage the current source. Use a separate build directory from the running executable. No remote build is fetched. This updates cmux-app and the cmux command built beside it, which agent hooks run. A change limited to the cmux command leaves the app digest unchanged and is not offered as an update.

The desktop menu and paired Android settings confirm the staged digest. The user service cmux-update runs independently of the terminal. It requires the default cmux data directory, a managed cmux-*.service, ~/.local/bin/cmux-app and ~/.local/bin/cmux, Python 3.11+, systemd and the Tailscale listener on 7443. Ordinary shell launches are unsupported. Commands in terminals may stop. A fresh session snapshot is required before switching.

Check `journalctl --user -u cmux-update` after a switch. Three consecutive checks verify the running binary, workspace availability and mobile chat. Startup failure triggers recovery from the saved executables and snapshot. The update directory under ~/.local/share/cmux retains backups. Test the switch and recovery with `python3 scripts/test-update-host.py`.
