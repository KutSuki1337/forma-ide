#!/usr/bin/env python3
"""Run the actual forma-http binary against one temporary loopback HTTP/1.1 fixture."""

import argparse
import json
import os
import signal
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


SECRET = "not-a-real-credential-5031"


class Service(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        route = self.path.partition("?")[0]
        state = self.server
        state.received.append((route, dict(self.headers)))
        if route == "/json":
            doc = {"name": "новая запись 🦀", "login": {"accessToken": SECRET}, "headers": {"x-test": SECRET}, "echo": self.path}
            data = json.dumps(doc, ensure_ascii=False).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Set-Cookie", f"key={SECRET}")
            self.send_header("X-Diagnostic", SECRET)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for i in range(0, len(data), 13):
                chunk = data[i:i+13]
                self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        elif route in ("/timeout", "/cancel"):
            self.send_response(200)
            self.send_header("Content-Length", "1000")
            self.end_headers()
            self.wfile.write(b"a")
            if route == "/cancel":
                state.cancel_seen.set()
            state.release_delay.wait(5)
        elif route == "/large":
            self.send_response(200)
            self.send_header("Content-Length", "3000")
            self.end_headers()
            self.wfile.write(b"x" * 3000)
        else:
            self.send_response(302)
            self.send_header("Location", f"/not-followed?token={SECRET}")
            self.send_header("Content-Length", "0")
            self.end_headers()


def verify(binary):
    binary = binary.resolve(strict=True)
    with ThreadingHTTPServer(("127.0.0.1", 0), Service) as server:
        server.received = []
        server.release_delay = threading.Event()
        server.cancel_seen = threading.Event()
        listen = threading.Thread(target=server.serve_forever, daemon=True)
        listen.start()
        origin = f"http://127.0.0.1:{server.server_port}"
        env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TMP", "TEMP") if k in os.environ}
        env.update({"HTTP_PROXY": "http://127.0.0.1:1", "ALL_PROXY": "http://127.0.0.1:1", "API_KEY": SECRET, "AUTHORIZATION": SECRET, "COOKIE": SECRET})

        def cli(path, *args, ok=True):
            proc = subprocess.run([str(binary), "get", origin + path, *args], env=env, encoding="utf-8", capture_output=True, timeout=7)
            assert (proc.returncode == 0) == ok, (path, proc.returncode, proc.stderr)
            assert SECRET not in proc.stdout + proc.stderr
            return proc

        try:
            doc = cli("/json?api_key=" + SECRET)
            assert len(doc.stdout.splitlines()) == 1 and "status=200" in doc.stdout and "media=json" in doc.stdout
            full = cli("/json?api_key=" + SECRET, "--json")
            payload = json.loads(full.stdout.splitlines()[1])
            assert payload == {"name": "новая запись 🦀", "login": {"accessToken": "[REDACTED]"}, "echo": "[REDACTED]", "headers": "[REDACTED]"}
            assert "status=302" in cli("/redirect").stdout
            assert "byte limit" in cli("/large", "--max-bytes", "20", ok=False).stderr
            assert "deadline" in cli("/timeout", "--timeout-ms", "250", ok=False).stderr
            expected = ["/json", "/json", "/redirect", "/large", "/timeout"]
            if os.name == "posix":
                with subprocess.Popen([str(binary), "get", origin + "/cancel"], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, encoding="utf-8") as client:
                    assert server.cancel_seen.wait(3), "fixture did not receive request"
                    client.send_signal(signal.SIGINT)
                    stdout, stderr = client.communicate(timeout=3)
                    assert client.returncode == 130 and "cancelled" in stderr and SECRET not in stdout + stderr, (client.returncode, stderr)
                expected.append("/cancel")
            assert [path for path, _ in server.received] == expected, "unexpected follow-up request"
            for _, headers in server.received:
                assert not any(key.lower() in {"cookie", "authorization", "proxy-authorization", "x-api-key"} for key in headers)
            print("PASS: HTTP/1.1 over loopback, chunked JSON, redaction, no redirect, response cap, timeout" + (", Ctrl+C" if os.name == "posix" else ""))
        finally:
            server.release_delay.set()
            server.shutdown()
            listen.join(timeout=3)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path, help="path to forma-http or forma-http.exe")
    verify(p.parse_args().binary)
