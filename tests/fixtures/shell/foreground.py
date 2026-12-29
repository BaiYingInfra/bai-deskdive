"""A one-turn ACP peer exercising the real DeskDive stdio callback."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import uuid

root, deskdive = map(Path, sys.argv[1:])


def send(**fields):
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)


def receive(method):
    packet = json.loads(sys.stdin.readline())
    assert packet["method"] == method
    return packet


def permission(stage, request_id, session, prompt_id=None):
    request = dict(jsonrpc="2.0", id=request_id, method="session/request_permission",
                   params={"sessionId": session, "options": []})
    terminal = dict(jsonrpc="2.0", id=prompt_id, result={"stopReason": "end_turn"})
    packets = [request]
    if stage == "cancel":
        assert receive("session/cancel")["params"]["sessionId"] == session
    elif stage in ("prompt", "terminal"):
        packets.insert(0 if stage == "terminal" else 1, terminal)
    os.write(1, "".join(json.dumps(p) + "\n" for p in packets).encode())
    reply = json.loads(sys.stdin.readline())
    assert type(reply["id"]) is type(request_id)
    assert reply == {"jsonrpc": "2.0", "id": request_id,
                     "result": {"outcome": {"outcome": "cancelled"}}}
    if stage != "cancel":
        assert receive("session/cancel")["params"]["sessionId"] == session
    (root / "cancelled").touch()


def start_callback(server):
    assert "type" not in server
    assert server["args"] == ["mcp", "--attach-only"]
    env = os.environ.copy()
    env.update({var["name"]: var["value"] for var in server["env"]})
    env["HOME"] = str(root)
    command = [str(deskdive), *server["args"], "--config", str(root / "invalid.toml")]
    init = json.dumps(dict(jsonrpc="2.0", method="initialize", id=0, params={
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "fixture", "version": "1"},
    })) + "\n"
    run = root / "previous-run"
    if run.exists():
        old = run.read_text()
        assert old != env["DESKDIVE_SHELL_RUN_ID"]
        stale = dict(env, DESKDIVE_SHELL_RUN_ID=old)
        result = subprocess.run(command, input=init, text=True, capture_output=True,
                                env=stale, timeout=4)
        assert result.returncode and not result.stdout
        with (root / "stale-denied").open("a") as log:
            print("denied", file=log)
    run.write_text(env["DESKDIVE_SHELL_RUN_ID"])
    for instance in [None, str(uuid.uuid4())]:
        invalid = env.copy()
        if instance:
            invalid["DESKDIVE_IPC_INSTANCE"] = instance
        else:
            del invalid["DESKDIVE_IPC_INSTANCE"]
        result = subprocess.run(command, input=init, text=True, capture_output=True,
                                env=invalid, timeout=4)
        assert result.returncode and not result.stdout
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, env=env)
    proc.stdin.write(init)
    proc.stdin.flush()
    assert "result" in json.loads(proc.stdout.readline())
    return proc


def call(name, **args):
    packet = dict(jsonrpc="2.0", id=1, method="tools/call",
                  params={"name": name, "arguments": args})
    callback.stdin.write(json.dumps(packet) + "\n")
    callback.stdin.flush()
    reply = callback.stdout.readline()
    if not reply:
        status = callback.wait(timeout=2)
        raise AssertionError((name, args.get("request_id"), (root / "opened").read_text(),
                              status, callback.stderr.read(2048)))
    result = json.loads(reply)["result"]
    if name == "desktop_observe":
        assert result["content"][1]["mimeType"] == "image/jpeg"
        return
    return result["structuredContent"]


def run():
    global callback
    init = receive("initialize")
    assert init["params"] == {"protocolVersion": 1, "clientCapabilities": {}}
    send(id=init["id"], result={"protocolVersion": 1, "agentCapabilities": {
        "sessionCapabilities": {"resume": {}}}})
    setup = json.loads(sys.stdin.readline())
    restored = setup["method"] == "session/resume"
    assert setup["method"] in ("session/new", "session/resume")
    session = "private-handle"
    with (root / "opened").open("a") as log:
        print(setup["method"], file=log)
    if restored:
        assert setup["params"]["sessionId"] == session
        send(method="session/update", params={"sessionId": session, "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "old history"}}})
        if (root / "interrupt-resume").exists():
            (root / "resuming").touch()
            assert receive("session/cancel")["params"]["sessionId"] == session
            (root / "resume-cancelled").touch()
            return
    if (root / "permission-setup").exists():
        return permission("setup", 2, session)
    servers = setup["params"]["mcpServers"]
    # A cached catalog and an advertised transport are not a registration.
    if (root / "ignore-server").exists():
        assert len(servers) == 1
        if (root / "cached").exists():
            send(method="session/update", params={"sessionId": session, "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{"name": "desktop_act", "description": "cached"}]}})
            send(method="mcp/ready", params={"name": "deskdive"})
        send(id=setup["id"], result={"sessionId": session})
        prompt = receive("session/prompt")
        (root / "pending").touch()
        while not (root / "finish").exists():
            time.sleep(0.005)
        send(id=prompt["id"], result={"stopReason": "end_turn"})
        return
    if servers:
        callback = start_callback(servers[0])
        caps = call("session_status")["host_capabilities"]
        env = {v["name"]: v["value"] for v in servers[0]["env"]}
        assert caps["instance_id"] != env["DESKDIVE_IPC_INSTANCE"]
        (root / "client").write_text(caps["client_scope"])
    send(id=setup["id"], result={"sessionId": session})
    req = receive("session/prompt")
    prompt = req["params"]["prompt"][0]["text"]
    with (root / "submitted").open("a") as log:
        print(prompt, file=log)
    if prompt in ("retained", "blocked"):
        # The descendant keeps both output pipes open after leader exit.
        descendant = subprocess.Popen(["/bin/sleep", "30"])
        (root / "pids").write_text(f"{os.getpid()} {descendant.pid}")
        (root / "spawned").touch()
        if prompt == "blocked":
            time.sleep(30)
        send(id=req["id"], result={"stopReason": "end_turn"})
        return
    if prompt.startswith("permission-"):
        stage = prompt.removeprefix("permission-")
        return permission(stage, {"prompt": "003", "terminal": 3, "cancel": "42"}[stage],
                          session, req["id"])
    if servers:
        first, second = [call("desktop_act", request_id=i, action={"begin_turn": {}})
                         ["state"]["begun"] for i in ("1", "2")]
        assert first == second
        if prompt == "legacy":
            call("desktop_observe")
            # Omit the public request ID for both legacy operations. Refresh
            # the same registration, then use the very next explicit ID (3).
            data = call("desktop_act", action={"move": {"target": {"point": {"x": 0.2, "y": 0.4}}}})
            assert data["status"] in ("executed", "verified", "applied_unverified"), data
            call("desktop_observe")
            annotation = call("overlay_annotate", shapes=[])
            assert annotation["status"] in ("executed", "verified", "applied_unverified"), annotation
            current = call("session_status")["host_capabilities"]
            for key in ("client_scope", "instance_id", "surface"):
                assert current[key] == caps[key]
        if prompt == "lost":
            callback.kill()
            callback.wait()
            time.sleep(30)
        call("desktop_observe")
        data = call("desktop_act", request_id="3",
                    action={"move": {"target": {"point": {"x": 0.5, "y": 0.5}}}})
        assert data["status"] in ("executed", "verified", "applied_unverified", "planned"), data
        if prompt == "permission":
            return permission("prompt", "009", session, req["id"])
        for key in ("4", "4", "5"):
            finish = call("desktop_act", request_id=key, action={"finish": {"turn_id": first["turn_id"]}})
            assert finish["state"] == "completed"
        assert "refused" in call("desktop_act", request_id="6", action={"begin_turn": {}})["state"]
        callback.stdin.close()
        assert callback.wait(timeout=4) == 0
        (root / "finished").touch()
    if prompt == "wait":
        time.sleep(30)
    if prompt == "fail":
        sys.exit(9)
    send(method="session/update", params={"sessionId": session, "update": {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "continued" if restored else "first reply"}}})
    send(id=req["id"], result={"stopReason": "end_turn"})


try:
    run()
except Exception:
    import traceback
    (root / "failure.tmp").write_text(traceback.format_exc())
    (root / "failure.tmp").replace(root / "failure")
    raise
