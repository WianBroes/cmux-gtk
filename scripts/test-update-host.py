"""Simulate the service boundary without touching a running desktop."""
import importlib.util
from pathlib import Path
import tempfile
from unittest.mock import Mock

spec = importlib.util.spec_from_file_location("update_host", Path(__file__).with_name("update-host.py"))
u = importlib.util.module_from_spec(spec)
spec.loader.exec_module(u)
for outcome in (True, False, OSError("start failed")):
    with tempfile.TemporaryDirectory() as tmp:
        u.root = root = Path(tmp)
        u.pending = root / "pending"
        u.session = root / "session.json"
        u.session.write_text("changed")
        backup = root / "backup"
        backup.write_text("saved")
        target = root / "app"
        target.write_text("before")
        target.chmod(0o700)
        before = u.digest(target)
        u.replace(target, root / before)
        command = root / "command"
        command.write_text("cli before")
        u.replace(command, u.cli(before))
        build = root / "build"
        build.write_text("after")
        build.chmod(0o700)
        try:
            u.stage(build)
            raise AssertionError("staged without its command line")
        except RuntimeError:
            assert not u.pending.exists()
        sibling = root / "cmux"
        sibling.write_text("cli after")
        sibling.chmod(0o700)
        u.stage(build)
        key = u.pending.read_text()
        assert key == u.digest(build)
        u.system = Mock(side_effect=lambda cmd, unit: Mock(returncode=int(cmd == "is-active")))
        u.main_pid = Mock(return_value="0")
        u.start = Mock(side_effect=[outcome, True])
        ok = u.deploy("old.service", target, command, "localhost", before, key, backup)
        assert ok == (outcome is True)
        assert u.digest(target) == (key if ok else before)
        assert command.read_text() == ("cli after" if ok else "cli before")
        assert u.start.call_count == (1 if ok else 2)
        assert ok or u.session.read_text() == "saved"
print("PASS activation, failed health check, failed start")
