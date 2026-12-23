"""Claude permission answered from a phone. Same isolation as mobile_codex_chat.py."""

import json
import os
import socket
import struct
import subprocess
import tempfile
import uuid
from pathlib import Path
from linux_app import running_app

RULE = [
    dict(
        type="addRules",
        behavior="allow",
        destination="localSettings",
        rules=[dict(toolName="Bash", ruleContent="npm config *")],
    )
]


def main():
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise SystemExit("Requires an isolated network namespace with only loopback")
    for key in (
        "CMUX_SOCKET",
        "CMUX_SOCKET_PATH",
        "CMUX_SURFACE_ID",
        "CMUX_WORKSPACE_ID",
    ):
        os.environ.pop(key, None)
    with tempfile.TemporaryDirectory(dir=os.environ["XDG_RUNTIME_DIR"]) as tmp:
        root = Path(tmp)
        with running_app(root, dict(HOME=tmp, SHELL="/bin/bash", PWD=tmp)) as app:
            app.wait_for(lambda: bool(app.surfaces()), "terminal")
            surface = app.surfaces()[0]["uuid"]
            token = (root / "config/cmux/mobile-token").read_text().strip()
            phone = socket.create_connection(("127.0.0.1", 7443), 4)
            reader = phone.makefile("rb")

            def call(method, **params):
                data = json.dumps(
                    dict(id=1, method=method, params=params, auth=dict(attach_token=token))
                ).encode()
                phone.sendall(struct.pack(">I", len(data)) + data)
                reply = json.loads(reader.read(int.from_bytes(reader.read(4), "big")))
                assert "result" in reply, reply
                return reply["result"]

            def ask(suggestions, mode):
                payload = dict(
                    hook_event_name="PermissionRequest",
                    session_id=str(uuid.uuid4()),
                    cwd=tmp,
                    tool_name="Bash",
                    tool_input=dict(command="npm config get cache"),
                )
                if suggestions is not None:
                    payload["permission_suggestions"] = suggestions
                env = dict(
                    os.environ,
                    HOME=tmp,
                    CMUX_SOCKET=str(app.socket_path),
                    CMUX_SOCKET_PATH=str(app.socket_path),
                    CMUX_SURFACE_ID=surface,
                )
                hook = subprocess.Popen(
                    [os.environ["CMUX_BIN_DIR"] + "/cmux", "hooks", "claude", "permission-request"],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    text=True,
                    env=env,
                )
                hook.stdin.write(json.dumps(payload))
                hook.stdin.close()

                def pending():
                    rows = call("feed.list")["items"]
                    return [row for row in rows if row["status"] == "pending"]

                try:
                    app.wait_for(lambda: bool(pending()), "pending permission")
                    row = pending()[0]
                    call("feed.permission.reply", request_id=row["request_id"], mode=mode)
                    output = hook.stdout.read()
                    assert hook.wait(5) == 0
                finally:
                    if hook.poll() is None:
                        hook.kill()
                return row, json.loads(output)["hookSpecificOutput"]["decision"]

            row, decision = ask(RULE, "always")
            assert row["permission_suggestions"] == RULE, row
            assert decision == dict(behavior="allow", updatedPermissions=RULE), decision
            print("PASS always: the phone sees the rule, Claude receives the same one")
            row, decision = ask(None, "once")
            assert row["permission_suggestions"] == [], row
            assert decision == dict(behavior="allow"), decision
            print("PASS nothing to persist is announced as empty")


if __name__ == "__main__":
    main()
