#!/usr/bin/python3
"""Stage a trusted local build, or apply a pinned build outside cmux's cgroup."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time

home = Path.home()
root = home / ".local/share/cmux/updates"
session = root.parent / "session.json"
app = home / ".local/bin/cmux-app"
command = home / ".local/bin/cmux"
pending = root / "pending"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def replace(source, target):
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as out:
        with source.open("rb") as inp:
            shutil.copyfileobj(inp, out)
        out.flush()
        os.fsync(out.fileno())
    tmp = Path(out.name)
    tmp.chmod(0o700)
    tmp.replace(target)


def cli(key):
    """The command line built with an app: agent hooks run it, so both change together."""
    return root / (key + ".cli")


def install(key, target, cli_target):
    replace(root / key, target)
    replace(cli(key), cli_target)


def stage(binary):
    sibling = binary.with_name("cmux")
    for built in (binary, sibling):
        require(os.access(built, os.X_OK), f"Build not executable: {built}")
    key = digest(binary)
    replace(binary, root / key)
    replace(sibling, cli(key))
    require(digest(root / key) == key and digest(cli(key)) == digest(sibling),
            "Build changed during staging")
    tmp = root / "pending.tmp"
    tmp.write_text(key)
    tmp.replace(pending)
    print(key)


def system(*args):
    return subprocess.run(["systemctl", "--user", *args], capture_output=True, text=True, timeout=100)


def main_pid(unit):
    return system("show", unit, "-p", "MainPID", "--value").stdout.strip()


def status(address):
    with socket.create_connection((address, 7443), 2) as sock:
        body = b'{"id":1,"method":"mobile.host.status"}'
        sock.sendall(len(body).to_bytes(4, "big") + body)
        with sock.makefile("rb") as stream:
            n = int.from_bytes(stream.read(4), "big")
            require(0 < n < 65536, "Invalid response")
            result = json.loads(stream.read(n))["result"]
            return "chat.v1" in result["capabilities"] and result["workspace_count"] > 0


def start(unit, address, key):
    result = subprocess.run(["systemd-run", "--user", "--collect", "--unit=" + unit,
        "--setenv=CMUX_AGENT_BROWSER=" + str(home / ".local/share/cmux/bin/agent-browser"),
        str(app.resolve())], timeout=15)
    if result.returncode:
        return False
    successes = 0
    for _ in range(35):
        time.sleep(1)
        pid = main_pid(unit)
        if not pid or pid == "0":
            return False
        try:
            if status(address) and digest(Path("/proc") / pid / "exe") == key:
                successes += 1
                if successes == 3:
                    return True
            else:
                successes = 0
        except (OSError, ValueError, KeyError, RuntimeError):
            successes = 0
    return False


def deploy(old, target, cli_target, address, before, key, backup):
    new = "cmux-managed-" + key[:12] + ".service"
    require(system("is-active", new).returncode != 0, "Candidate already running")
    require(system("stop", old).returncode == 0, "Stop failed")
    try:
        install(key, target, cli_target)
        if start(new, address, key):
            return True
    except Exception as error:
        print(error, flush=True)
    system("stop", new)
    require(main_pid(new) in ("", "0") and system("is-active", new).returncode != 0,
            "Candidate still running")
    install(before, target, cli_target)
    replace(backup, session)
    require(start("cmux-managed-" + before[:12] + ".service", address, before), "Recovery failed")
    return False


def apply(pid, key, inode, check):
    require(pid.isdecimal() and int(pid) > 1, "Invalid PID")
    proc = Path("/proc") / pid
    old = Path((proc / "cgroup").read_text().strip().split("::")[-1]).name
    require(old.startswith("cmux-") and old.endswith(".service") and main_pid(old) == pid,
            "Expected a managed cmux service")
    target = app.resolve(strict=True)
    require((proc / "exe").samefile(target), "Installed executable changed")
    cli_target = command.resolve(strict=True)
    before = digest(target)
    require(len(key) == 64 and all(c in "0123456789abcdef" for c in key)
            and key == pending.read_text() and key != before and digest(root / key) == key,
            "No matching update")
    require(os.access(cli(key), os.X_OK), "Update has no cmux command")
    require(system("is-active", "graphical-session.target").returncode == 0, "No desktop")
    address = subprocess.check_output(["tailscale", "ip", "-4"], text=True, timeout=5).strip()
    require(status(address), "Mobile host unavailable")
    for _ in range(50):
        if session.stat().st_ino != int(inode):
            break
        time.sleep(.1)
    require(session.stat().st_ino != int(inode), "Session save timed out")
    data = session.read_bytes()
    require(json.loads(data)["workspaces"], "Empty session")
    require(shutil.disk_usage(target.parent).free > 3 * (target.stat().st_size + cli_target.stat().st_size) + len(data),
            "Insufficient disk space")
    print("Preflight passed", flush=True)
    if check:
        return
    replace(target, root / before)
    replace(cli_target, cli(before))
    require(digest(root / before) == before and main_pid(old) == pid, "Host changed")
    backup = root / ("session-" + str(time.time_ns()) + ".json")
    backup.write_bytes(data)
    success = deploy(old, target, cli_target, address, before, key, backup)
    previous = root / ("failed" if success else "installed")
    if previous.exists() and previous.read_text() == key:
        previous.replace(root / ("prior-" + str(time.time_ns())))
    pending.replace(root / ("installed" if success else "failed"))
    require(success, "Previous version restored")


if __name__ == "__main__":
    os.umask(0o077)
    root.mkdir(parents=True, exist_ok=True)
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if sys.argv[1] == "stage":
            stage(Path(sys.argv[2]))
        else:
            require(sys.argv[1] in ("apply", "check"), "Unknown action")
            apply(*sys.argv[2:], check=sys.argv[1] == "check")
