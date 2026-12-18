"""Synthetic DAP fault injector. No networking or authentic adapter claims."""

import json
from pathlib import Path
import subprocess
import sys
import time

fixture = Path(__file__).resolve().parents[2]
scenario = (fixture / "peer-scenario").read_text()
incoming = sys.stdin.buffer
outgoing = sys.stdout.buffer
seq = 0
child = None
launch_request = None


def read_request():
    header = incoming.readline(128)
    if not header:
        return None
    if not header.startswith(b"Content-Length: ") or incoming.readline(8) != b"\r\n":
        raise ValueError("unexpected fixture frame")
    size = int(header[len(b"Content-Length: "):].strip())
    if not 0 < size <= 8192:
        raise ValueError("fixture frame limit")
    return json.loads(incoming.read(size))


def packet(**body):
    global seq
    seq += 1
    body["seq"] = seq
    data = json.dumps(body).encode("utf-8")
    return f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data


def response(request, body):
    return packet(type="response", request_seq=request["seq"], command=request["command"], success=True, body=body)


def event(name, **body):
    return packet(type="event", event=name, body=body)


def send(*frames):
    outgoing.write(b"".join(frames))
    outgoing.flush()


try:
    while True:
        request = read_request()
        if request is None:
            break
        command = request["command"]
        if command == "initialize":
            send(response(request, {"supportsConfigurationDoneRequest": True}))
        elif command == "debugpySystemInfo":
            send(response(request, {"debugpy": {"version": "1.8.16"}}))
        elif command == "launch":
            selected = Path(request["arguments"]["program"]).resolve()
            if selected != fixture / "owned-child.py":
                raise ValueError("refuse anything except owned synthetic child")
            launch_request = request
            send(event("initialized"))
        elif command == "setBreakpoints":
            send(response(request, {"breakpoints": [{"id": 1, "line": 1, "verified": True}]}))
        elif command == "configurationDone":
            child = subprocess.Popen(
                [sys.executable, "-I", "-S", "-B", str(fixture / "owned-child.py")],
                cwd=fixture,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            limit = time.monotonic() + 2
            while not (fixture / "paused-fixture-pid").is_file() and time.monotonic() < limit:
                time.sleep(0.005)
            if not (fixture / "paused-fixture-pid").is_file():
                raise ValueError("fixture child did not start")
            send(response(request, {}), response(launch_request, {}), event("stopped", reason="breakpoint", threadId=11))
        elif command == "threads":
            row = {"id": 11, "name": "PEER_UNSHARED_THREAD_NAME"}
            if scenario == "duplicate":
                send(response(request, {"threads": [row, row]}))
            elif scenario == "continued":
                send(event("continued", threadId=11), response(request, {"threads": [row]}))
            elif scenario == "newer_stop":
                # Coalesced, generation-changing event immediately after the
                # response, before the observation is handed to the caller.
                send(response(request, {"threads": [row]}), event("stopped", reason="breakpoint", threadId=12))
            elif scenario == "exited":
                send(event("exited", exitCode=0), response(request, {"threads": [row]}))
            elif scenario == "terminated":
                send(event("terminated"), response(request, {"threads": [row]}))
            elif scenario == "timeout":
                # Stay alive without replying until the client's abort closes
                # stdin. A pending DAP request really reaches its deadline.
                pass
            else:
                raise ValueError("unknown fixture scenario")
        else:
            raise ValueError("unexpected fixture command")
finally:
    if child is not None:
        child.terminate()
        child.wait(timeout=2)
