"""Run with only loopback in an isolated network namespace and a disposable XDG runtime."""

import os
import json
import socket
import struct
import time
import tempfile
import uuid
import shlex
from pathlib import Path
from linux_app import running_app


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
        sid = str(uuid.uuid4())
        path = (
            root
            / ".codex/sessions/2026/12/23"
            / f"rollout-2026-12-23T12-00-00-{sid}.jsonl"
        )
        path.parent.mkdir(parents=True)

        def append(role, text):
            with path.open("a") as f:
                print(
                    json.dumps(
                        dict(
                            type="response_item",
                            payload=dict(
                                type="message",
                                role=role,
                                content=[
                                    dict(
                                        type="input_text"
                                        if role == "user"
                                        else "output_text",
                                        text=text,
                                    )
                                ],
                            ),
                        )
                    ),
                    file=f,
                )

        append("developer", "hidden")
        append("user", "# AGENTS.md instructions for test")
        append("user", "bonjour")
        append("assistant", "salut")
        with running_app(
            root,
            dict(HOME=tmp, CODEX_HOME=str(root / ".codex"), SHELL="/bin/bash", PWD=tmp),
        ) as app:
            ident = json.loads(app.cli("identify", "--json"))
            if str(app.socket_path) not in str(ident):
                raise RuntimeError("wrong socket")
            app.wait_for(lambda: bool(app.surfaces()), "terminal")
            surface = app.surfaces()[0]["uuid"]
            params = dict(
                surface_id=surface,
                command="codex resume " + sid,
                kind="codex",
                checkpoint_id=sid,
                cwd=tmp,
            )
            app.cli(
                "raw", "surface.resume.set", "--params", json.dumps(params), "--json"
            )
            token = (root / "config/cmux/mobile-token").read_text().strip()
            s = socket.create_connection(("127.0.0.1", 7443), 4)
            reader = s.makefile("rb")

            def read():
                return json.loads(reader.read(int.from_bytes(reader.read(4), "big")))

            def call(method, **params):
                data = json.dumps(
                    dict(
                        id=1,
                        method="mobile." + method,
                        params=params,
                        auth=dict(attach_token=token),
                    )
                ).encode()
                s.sendall(struct.pack(">I", len(data)) + data)
                reply = read()
                assert "result" in reply, reply
                return reply["result"]

            sessions = call("chat.sessions")["sessions"]
            assert any(
                t["session_id"] == sid and t["terminal_id"] == surface for t in sessions
            ), sessions
            history = call("chat.history", session_id=sid)["messages"]
            assert [m["kind"]["text"] for m in history] == ["bonjour", "salut"], history
            call(
                "chat.send",
                session_id=sid,
                text="echo mobile-ok > " + shlex.quote(tmp + "/received"),
            )
            app.wait_for(lambda: (root / "received").exists(), "Enter in terminal")
            assert (root / "received").read_text().strip() == "mobile-ok"
            call("events.subscribe", topics=["chat.message"])
            time.sleep(1)
            append("assistant", "suite")
            event = read()
            assert "suite" in str(event), event
            print("PASS sessions, history, send + Enter, live update")

            # Claude creates its transcript on the first prompt, not at launch.
            claude = str(uuid.uuid4())
            app.cli(
                "raw",
                "surface.resume.set",
                "--params",
                json.dumps(
                    dict(
                        surface_id=surface,
                        command="claude --resume " + claude,
                        kind="claude",
                        checkpoint_id=claude,
                        cwd=tmp,
                    )
                ),
                "--json",
            )
            s.settimeout(10)
            event = read()
            while event["payload"]["session_id"] != claude:
                event = read()
            time.sleep(1)
            page = call("chat.history", session_id=claude)
            assert page["messages"] == [] and page["has_more"] is False, page
            print("PASS empty history before the first prompt")
            projects = root / ".claude/projects/new"
            projects.mkdir(parents=True)
            draft = projects / "draft"
            draft.write_text(
                json.dumps(
                    dict(
                        type="user",
                        uuid=str(uuid.uuid4()),
                        timestamp="2026-12-23T12:00:00Z",
                        message=dict(role="user", content="premier message"),
                    )
                )
                + "\n"
            )
            draft.rename(projects / f"{claude}.jsonl")
            event = read()
            while event["payload"]["event"]["event"] != "appended":
                event = read()
            assert "premier message" in str(event), event
            print("PASS first prompt reaches an open chat")


if __name__ == "__main__":
    main()
