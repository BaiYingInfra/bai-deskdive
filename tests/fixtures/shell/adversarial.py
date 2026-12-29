#!/usr/bin/python3 -B
"""One deterministic exchange through a built-in launch descriptor."""
import json
import os
from pathlib import Path
import subprocess
import sys
import traceback

root = Path(__file__).parent
agent = Path(__file__).name
case = json.loads((root / "case.json").read_text())
session = "provider-session"
written = 0


def receive(method):
    request = json.loads(sys.stdin.readline())
    assert request["jsonrpc"] == "2.0" and request["method"] == method, request
    return request


def frame(**fields):
    return json.dumps(dict(jsonrpc="2.0", **fields)) + "\n"


def send(**fields):
    global written
    packet = frame(**fields)
    written += len(packet)
    print(packet, end="", flush=True)


def update(text, target=session, kind="agent_message_chunk"):
    return frame(method="session/update", params={"sessionId": target, "update": {
        "sessionUpdate": kind, "content": {"type": "text", "text": text}}})


def log(name, value):
    with (root / name).open("a") as stream:
        print(value, file=stream)


def padded(line, size):
    assert len(line) <= size
    return line.rstrip("\n").ljust(size - 1) + "\n"


def boundary(mode, prompt_id):
    # json.dumps emits ASCII. LF counts toward the aggregate, not the record.
    terminal = frame(id=prompt_id, result={"stopReason": "end_turn"})
    if mode == "malformed":
        sys.stdout.buffer.write(b'{"jsonrpc":"2.0"\n')
    elif mode == "utf8":
        sys.stdout.buffer.write(b'\xff\n')
    elif mode == "record":
        print(padded(update("hidden"), 256 * 1024 + 2), end="")
    elif mode == "stderr":
        sys.stderr.buffer.write(b"\xff\n" * (512 * 1024))
        print(update("x" * 32767 + "界") + update("later") + terminal, end="")
    elif mode in ("stdout", "exact"):
        remaining = 8 * 1024 * 1024 + int(mode == "stdout") - written - len(terminal)
        first = padded(update("fresh"), 256 * 1024 + 1)
        print(first, end="")
        remaining -= len(first)
        while remaining:
            packet = padded(update("hidden", kind="tool_call"), min(remaining, 256 * 1024))
            print(packet, end="")
            remaining -= len(packet)
        print(terminal, end="")
    else:
        raise AssertionError(mode)


def replay(setup):
    # A round trip makes the second replay batch deterministically later.
    print(update("old answer"), end="")
    send(id="fs", method="fs/read_text_file", params={"sessionId": session})
    response = json.loads(sys.stdin.readline())
    assert response["id"] == "fs" and response["error"]["code"] == -32601
    print(update("old tool", kind="tool_call") + update("old tail"), end="")
    send(id=3, result={"stopReason": "end_turn"})
    # All bytes in this pipe write precede reading the new prompt.
    batch = frame(id=setup["id"], result=None) + update("queued history")
    os.write(1, batch.encode())


def codex():
    keys = ["DESKDIVE_IPC_ENDPOINT", "DESKDIVE_IPC_INSTANCE",
            "DESKDIVE_SHELL_RUN_ID", "DESKDIVE_SHELL_SESSION_ID"]
    assert sorted(k for k in os.environ if k.startswith("DESKDIVE_")) == keys
    assert all(os.environ[k] and os.environ[k] != "stale" for k in keys)
    assert sys.argv[1:3] == ["exec", "-c"] and sys.argv[4:] == ["--json", "-"]
    log("overrides", sys.argv[3])
    log("prompts", sys.stdin.read())
    if case["mode"] == "deprecated":
        print("deprecated MCP override rejected", file=sys.stderr)
        sys.exit(2)
    # Simulate an agent dropping one forwarded variable. A successful
    # NDJSON result cannot compensate for an unacknowledged callback.
    env = os.environ.copy()
    del env["DESKDIVE_SHELL_RUN_ID"]
    env["HOME"] = case["home"]
    init = dict(jsonrpc="2.0", method="initialize", id=0, params={
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "fixture", "version": "1"}})
    result = subprocess.run([case["binary"], "mcp", "--attach-only"],
                            input=json.dumps(init) + "\n", text=True, capture_output=True,
                            env=env, timeout=4)
    assert result.returncode and not result.stdout
    print(json.dumps({"type": "thread.started", "thread_id": session}))
    print(json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": "hidden"}}))
    print(json.dumps({"type": "turn.completed"}))


def run():
    assert Path.cwd() == root
    if agent == "codex":
        return codex()
    if agent == "cline":
        assert sys.argv[1:] == ["--acp"]
        assert os.environ["CLINE_SESSION_BACKEND_MODE"] == "local"
    for key in ("DESKDIVE_SHELL_FIXTURE_ROOT", "OPENAI_API_KEY", "CODEX_THREAD_ID",
                "OPENCODE_AUTH_CONTENT", "DSH_PERMISSION_MODE", "DESKDIVE_SHELL_RUN_ID"):
        assert key not in os.environ, key
    init = receive("initialize")
    assert init["params"] == {"protocolVersion": 1, "clientCapabilities": {}}
    if "stderr" in case:
        print(case["stderr"], file=sys.stderr)
        sys.exit(7)
    if "error" in case:
        send(id=init["id"], error=case["error"])
        return
    send(id=init["id"], result={"protocolVersion": 1,
                                "agentInfo": {"name": agent, "version": case.get("version", "")},
                                "agentCapabilities": case.get("caps", {})})
    if case.get("unavailable"):
        assert sys.stdin.readline() == ""
        return
    setup = json.loads(sys.stdin.readline())
    method = setup["method"]
    log("methods", method)
    assert setup["params"]["cwd"] == str(root)
    assert setup["params"]["mcpServers"] == []
    if method == "session/new":
        assert "sessionId" not in setup["params"]
        send(id=setup["id"], result={"sessionId": session})
    else:
        assert setup["params"]["sessionId"] == session
        if method == "session/load":
            if case.get("replay") == "oversized":
                print(padded(update("old"), 256 * 1024 + 2), end="")
                return
            if case.get("replay") == "aggregate":
                for _ in range(32):
                    print(padded(update("old"), 256 * 1024), end="")
                return
            replay(setup)
        else:
            assert method == "session/resume"
            send(id=setup["id"], result=None)
    req = receive("session/prompt")
    assert req["params"]["sessionId"] == session
    prompt, = req["params"]["prompt"]
    assert prompt["type"] == "text"
    log("prompts", prompt["text"])
    if "boundary" in case:
        return boundary(case["boundary"], req["id"])
    if "stop" in case:
        send(id=req["id"], result={"stopReason": case["stop"]})
        return
    print(update("foreign", "old") + update("hidden", kind="agent_thought_chunk")
          + update("fresh "), end="")
    print(update("reply"), end="")
    send(id=req["id"], result={"stopReason": "end_turn"})
    assert sys.stdin.readline() == ""


try:
    run()
except Exception:
    (root / "failure.tmp").write_text(traceback.format_exc())
    (root / "failure.tmp").replace(root / "failure")
    raise
