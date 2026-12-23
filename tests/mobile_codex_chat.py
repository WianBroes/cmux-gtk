"""Run with only loopback in an isolated network namespace and a disposable XDG runtime."""

import base64
import os
import json
import socket
import struct
import subprocess
import time
import tempfile
import uuid
import shlex
import zlib
from pathlib import Path
from linux_app import running_app


def png(width, height):
    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    rows = (b"\0" + b"\xc0\x40\x10" * width) * height
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )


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
                while reply.get("kind") == "event":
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

            later = int(time.time()) + 3600
            limits = dict(primary=dict(used_percent=82.0, window_minutes=300, resets_at=later))
            info = dict(last_token_usage=dict(total_tokens=45), model_context_window=100)
            with path.open("a") as f:
                payload = dict(type="token_count", info=info, rate_limits=limits)
                print(json.dumps(dict(type="event_msg", payload=payload)), file=f)
            usage = dict(
                context_percent=45.0,
                limits=[dict(minutes=300, percent=82.0, resets_at=later)],
            )
            event = read()["payload"]["event"]
            assert event == dict(event="usage_changed", usage=usage), event
            assert call("chat.history", session_id=sid)["usage"] == usage
            print("PASS Codex context and plan usage")

            # Claude drops an Enter that arrives while it loads a pasted image path.
            data = png(4, 4)
            uploaded = call(
                "task.attachment.upload",
                operation_id=str(uuid.uuid4()),
                upload_id=str(uuid.uuid4()),
                file_name="photo.png",
                total_bytes=len(data),
                offset=0,
                last=True,
                data_b64=base64.b64encode(data).decode(),
            )["path"]
            (root / "reader.py").write_text(
                "import os, time, tty\n"
                "tty.setraw(0)\n"
                "open('ready', 'w').close()\n"
                "text, pasted = b'', None\n"
                "while not text.endswith(b'\\r'):\n"
                "    text += os.read(0, 4096)\n"
                "    if pasted is None: pasted = time.monotonic()\n"
                "open('delay.tmp', 'w').write(str(time.monotonic() - pasted))\n"
                "os.rename('delay.tmp', 'delay')\n"
            )

            def enter_delay(text):
                for name in ("ready", "delay"):
                    (root / name).unlink(missing_ok=True)
                call(
                    "chat.send",
                    session_id=sid,
                    text=f"cd {shlex.quote(tmp)} && python3 reader.py; stty sane",
                )
                app.wait_for(lambda: (root / "ready").exists(), "raw reader")
                call("chat.send", session_id=sid, text=text)
                app.wait_for(lambda: (root / "delay").exists(), "Enter after paste")
                return float((root / "delay").read_text())

            assert enter_delay("bonjour") < 0.5
            assert enter_delay(shlex.quote(uploaded) + " ") > 0.8
            print("PASS Enter waits for an attached image, not for plain text")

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

            status = dict(
                session_id=claude,
                context_window=dict(used_percentage=45),
                rate_limits=dict(five_hour=dict(used_percentage=82, resets_at=later)),
            )
            shown = subprocess.run(
                [os.path.join(os.environ["CMUX_BIN_DIR"], "cmux"), "hooks", "status-line", "--then", "wc -c; exit 3"],
                input=json.dumps(status),
                env=dict(app.environment, CMUX_SURFACE_ID=surface),
                capture_output=True,
                text=True,
            )
            assert shown.stdout.strip() == str(len(json.dumps(status))), shown
            assert shown.returncode == 3, shown
            event = read()
            while event["payload"]["event"]["event"] != "usage_changed":
                event = read()
            assert event["payload"]["event"]["usage"] == usage, event
            assert call("chat.history", session_id=claude)["usage"] == usage
            print("PASS Claude usage, and the user's own status line still runs")

            def block(media, data):
                return dict(
                    type="image",
                    source=dict(
                        type="base64",
                        media_type=media,
                        data=base64.b64encode(data).decode(),
                    ),
                )

            def claude_line(role, content):
                with (projects / f"{claude}.jsonl").open("a") as f:
                    line = dict(
                        type=role,
                        uuid=str(uuid.uuid4()),
                        timestamp="2026-12-23T12:00:01Z",
                        message=dict(role=role, content=content),
                    )
                    print(json.dumps(line), file=f)

            def next_image():
                while True:
                    event = read()["payload"]["event"]
                    for message in event.get("messages", []):
                        if message["kind"]["type"] == "image":
                            return message

            def fetch(message, preview):
                data, more = b"", True
                offset = 0
                while more:
                    page = call(
                        "chat.image",
                        session_id=claude,
                        seq=message["seq"],
                        index=message["kind"]["index"],
                        preview=preview,
                        offset=offset,
                    )
                    data += base64.b64decode(page["data"])
                    offset += len(page["data"])
                    more = page["more"]
                return data

            sent = png(900, 300)
            text = dict(type="text", text="[Image #1] regarde")
            source = dict(type="text", text="[Image: source: /tmp/capture.png]")
            claude_line("user", [text, block("image/png", sent), source])
            message = next_image()
            assert message["role"] == "user", message
            assert fetch(message, False) == sent
            jpeg = fetch(message, True)
            assert jpeg[:3] == b"\xff\xd8\xff", jpeg[:8]
            tool = dict(type="tool_use", id="t1", name="Read", input=dict(file_path="a"))
            claude_line("assistant", [tool])
            shown = [block("image/jpeg", jpeg)]
            result = dict(type="tool_result", tool_use_id="t1", content=shown)
            claude_line("user", [result])
            message = next_image()
            assert message["role"] == "agent", message
            assert fetch(message, False) == jpeg
            assert fetch(message, True)[:3] == b"\xff\xd8\xff"
            history = str(call("chat.history", session_id=claude))
            assert "regarde" in history and "/tmp/capture.png" not in history, history
            print("PASS Claude images, sent and from tools, preview and original")


if __name__ == "__main__":
    main()
