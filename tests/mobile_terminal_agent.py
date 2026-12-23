"""The mobile workspace list says which agent runs in each terminal. Isolated network namespace only."""

import json
import os
import shlex
import shutil
import socket
import struct
import tempfile
import time
import uuid
from pathlib import Path
from linux_app import running_app


def main():
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise SystemExit("Requires an isolated network namespace with only loopback")
    for key in ("CMUX_SOCKET", "CMUX_SOCKET_PATH", "CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID"):
        os.environ.pop(key, None)
    with tempfile.TemporaryDirectory(dir=os.environ["XDG_RUNTIME_DIR"]) as tmp:
        root = Path(tmp)
        with running_app(root, dict(HOME=tmp, SHELL="/bin/bash", PWD=tmp)) as app:
            app.wait_for(lambda: bool(app.surfaces()), "terminal")
            surface = app.surfaces()[0]["uuid"]
            token = (root / "config/cmux/mobile-token").read_text().strip()

            def call(method):
                body = json.dumps(dict(id=1, method=method, params={}, auth=dict(attach_token=token))).encode()
                with socket.create_connection(("127.0.0.1", 7443), 4) as s:
                    s.sendall(struct.pack(">I", len(body)) + body)
                    f = s.makefile("rb")
                    return json.loads(f.read(int.from_bytes(f.read(4), "big")))["result"]

            def agent():
                rows = [t for w in call("mobile.workspace.list")["workspaces"] for t in w["terminals"]]
                row = next(t for t in rows if t["id"] == surface)
                return row["agent_source"], row["agent_state"]

            def raw(method, **params):
                app.cli("raw", method, "--params", json.dumps(params), "--json")

            def record(kind, session):
                raw("surface.resume.set", surface_id=surface, command=f"{kind} {session}",
                    kind=kind, checkpoint_id=session, cwd=tmp)

            def hook(kind, name):
                raw("events.agent_hook", surface_id=surface, source=kind, hook_event_name=name)

            assert "terminal.agent.v1" in call("mobile.host.status")["capabilities"], "capability"
            assert agent() == (None, None), agent()
            print("PASS plain terminal")
            session = str(uuid.uuid4())
            record("claude", session)
            assert agent() == ("claude_code", None), agent()
            for name, state in (("UserPromptSubmit", "Running"), ("PermissionRequest", "Needs input"), ("Stop", "Idle")):
                hook("claude", name)
                app.wait_for(lambda: agent() == ("claude_code", state), state)
            print("PASS Claude states")
            raw("surface.resume.clear", surface_id=surface, checkpoint_id=session)
            assert agent() == (None, None), agent()
            record("local-tmux", "session")
            assert agent() == (None, None), agent()
            print("PASS ended agent and tmux binding are plain terminals")
            record("pi", session)
            hook("pi", "agent_start")
            app.wait_for(lambda: agent() == ("pi", "Running"), "pi running")
            print("PASS pi")

            # Codex reports itself only on the first prompt: until then its process tells.
            raw("surface.resume.clear", surface_id=surface, checkpoint_id=session)
            assert agent() == (None, None), agent()
            shutil.copy(shutil.which("sleep"), root / "codex")
            (root / "hermes").write_text("import time\ntime.sleep(2)\n")
            (root / "opencode").touch()

            def run(command):
                body = dict(id=1, method="mobile.terminal.input", auth=dict(attach_token=token),
                            params=dict(surface_id=surface, text=command + "\r"))
                data = json.dumps(body).encode()
                with socket.create_connection(("127.0.0.1", 7443), 4) as s:
                    s.sendall(struct.pack(">I", len(data)) + data)
                    f = s.makefile("rb")
                    assert json.loads(f.read(int.from_bytes(f.read(4), "big"))).get("ok"), command

            at = shlex.quote(tmp)
            run(f"{at}/codex 2")
            app.wait_for(lambda: agent() == ("codex", None), "codex process")
            app.wait_for(lambda: agent() == (None, None), "codex exited")
            run(f"python3 {at}/hermes x")
            app.wait_for(lambda: agent() == ("hermes-agent", None), "script agent")
            app.wait_for(lambda: agent() == (None, None), "script exited")
            run(f"{at}/codex 3 & touch {at}/started; tail -f {at}/opencode")
            app.wait_for(lambda: (root / "started").exists(), "background agent")
            for _ in range(5):
                assert agent() == (None, None), agent()
                time.sleep(0.1)
            print("PASS foreground agent without hooks; background job and file argument are not agents")


if __name__ == "__main__":
    main()
