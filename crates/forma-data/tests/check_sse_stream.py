#!/usr/bin/env python3
"""Independent actual Linux CLI + synthetic one-shot HTTP/1.1 SSE oracle."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import sys
import threading
import time


PRIVATE = b"fixture-private-marker"
MAX_OUTPUT = 64 * 1024
HEAD = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=UTF-8\r\nTransfer-Encoding: chunked\r\nSet-Cookie: fixture-private-marker\r\n\r\n"


def listener(ipv6=False):
    sock = socket.socket(socket.AF_INET6 if ipv6 else socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("::1" if ipv6 else "127.0.0.1", 0))
        sock.listen(2)
    except BaseException:
        sock.close()
        raise
    return sock


def authority(sock):
    host, port, *_ = sock.getsockname()
    return f"[{host}]:{port}" if ":" in host else f"{host}:{port}"


def url(sock):
    return f"http://{authority(sock)}/events"


def no_connection(sock):
    sock.settimeout(0.15)
    try:
        peer, _ = sock.accept()
    except TimeoutError:
        return
    peer.close()
    raise AssertionError("unexpected second or refused HTTP connection")


def check_request(conn):
    conn.settimeout(8)
    data = b""
    while b"\r\n\r\n" not in data:
        fragment = conn.recv(512)
        assert fragment
        data += fragment
        assert len(data) < 4096
    request, after = data.split(b"\r\n\r\n", 1)
    line, *headers = request.split(b"\r\n")
    assert line == b"GET /events HTTP/1.1" and not after
    fields = dict(tuple(part.strip().lower() for part in header.split(b":", 1)) for header in headers)
    assert fields[b"accept"] == b"text/event-stream"
    assert fields[b"connection"] == b"close"
    assert fields[b"host"] == authority(conn).encode()
    for forbidden in (b"authorization", b"cookie", b"proxy-authorization", b"last-event-id"):
        assert forbidden not in fields


def chunk(conn, data):
    assert data
    conn.sendall(f"{len(data):x}\r\n".encode() + data + b"\r\n")


def wait_close(conn):
    try:
        assert conn.recv(1) == b""
    except ConnectionResetError:
        # On close with unread TCP input, the peer may see RST instead of FIN.
        pass


@contextmanager
def server(callback, ipv6=False):
    with listener(ipv6) as sock:
        sock.settimeout(8)
        errors = []

        def run():
            try:
                connection, _ = sock.accept()
                with connection:
                    check_request(connection)
                    callback(connection)
            except BaseException as error:
                errors.append(error)

        peer = threading.Thread(target=run, daemon=True)
        peer.start()
        yield url(sock)
        peer.join(10)
        assert not peer.is_alive(), "synthetic peer did not see completion or transport closure"
        if errors:
            raise errors[0]
        # Explicit proof there was no follow-up connection to this origin.
        no_connection(sock)


class Cli:
    def __init__(self, exe, endpoint, env=None):
        self.proc = subprocess.Popen([str(exe), "stream-sse", endpoint], stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, bufsize=0)
        self.endpoint = endpoint.encode()
        self.pending = b""
        self.prefix = []

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.communicate(timeout=2)

    def first(self):
        deadline = time.monotonic() + 3
        while b"\n" not in self.pending:
            remaining = deadline - time.monotonic()
            assert remaining > 0, "client did not emit an event while the peer held EOF"
            assert select.select([self.proc.stdout], [], [], remaining)[0], "client waited for EOF"
            fragment = os.read(self.proc.stdout.fileno(), 4096)
            assert fragment, "client closed without an SSE record"
            self.pending += fragment
            assert len(self.pending) <= MAX_OUTPUT
        record, self.pending = self.pending.split(b"\n", 1)
        self.prefix.append(record)
        return json.loads(record)

    def finish(self):
        stdout, stderr = self.proc.communicate(timeout=9)
        data = b"\n".join(self.prefix) + (b"\n" if self.prefix else b"") + self.pending + stdout
        assert len(data) <= MAX_OUTPUT
        assert PRIVATE not in data + stderr
        assert self.endpoint not in data + stderr
        return self.proc.returncode, [json.loads(line) for line in data.splitlines()], stderr


def event(index, kind, lines, byte_count):
    return {"format": "forma-sse-event", "version": 1, "index": index,
            "event_kind": kind, "data_lines": lines, "data_bytes": byte_count,
            "payloads_included": False}


def final(record, reason, total, ok, tail):
    assert record.pop("body_bytes_processed") <= 256 * 1024
    assert record == {"format": "forma-sse-stream-end", "version": 1, "ok": ok,
                      "reason": reason, "events": total, "discarded_incomplete_tail": tail}


def before_eof(exe):
    observed = threading.Event()
    first_value = b" " + "Ж".encode()
    second_value = PRIVATE + b":colon"
    fragments = [b"\xef", b"\xbb\xbf:" + PRIVATE + b"\r", b"\nevent:" + PRIVATE + b"\r\n",
                 b"data:  \xd0", b"\x96\r\ndata:" + second_value + b"\n", b"id:" + PRIVATE + b"\nretry: 0\r\n\r"]
    tail = b"\ndata\n\ndata: unfinished fixture\n"

    def hold_eof(conn):
        conn.sendall(HEAD)
        for fragment in fragments:
            chunk(conn, fragment)
        # This barrier is released only after the actual child stdout record.
        assert observed.wait(4), "no first metadata record before the peer can emit EOF"
        chunk(conn, tail)
        conn.sendall(b"0\r\n\r\n")

    with listener() as unused_proxy, server(hold_eof) as endpoint, Cli(exe, endpoint, {
        **os.environ, "http_proxy": url(unused_proxy), "HTTP_PROXY": url(unused_proxy),
        "ALL_PROXY": url(unused_proxy), "NO_PROXY": "", "no_proxy": "",
    }) as child:
        expected = event(1, "custom", 2, len(first_value + b"\n" + second_value))
        assert child.first() == expected
        observed.set()
        code, records, stderr = child.finish()
        assert code == 0 and not stderr
        assert records[:-1] == [expected, event(2, "message", 1, 0)]
        assert records[-1]["body_bytes_processed"] == sum(map(len, fragments)) + len(tail)
        final(records[-1], "eof", 2, True, True)
        no_connection(unused_proxy)


def held_open(exe, stop):
    def pause(conn):
        conn.sendall(HEAD)
        chunk(conn, b"data: held\n\n")
        wait_close(conn)

    with server(pause) as endpoint, Cli(exe, endpoint) as child:
        assert child.first() == event(1, "message", 1, 4)
        if stop == "cancelled":
            child.proc.send_signal(signal.SIGINT)
        code, records, stderr = child.finish()
        assert len(records) == 2
        assert code == (130 if stop == "cancelled" else 1)
        assert (b"cancelled" if stop == "cancelled" else b"deadline expired") in stderr
        final(records[-1], stop, 1, False, None)


def cancel_before_head(exe):
    ready = threading.Event()

    def no_headers(conn):
        ready.set()
        wait_close(conn)

    with server(no_headers) as endpoint, Cli(exe, endpoint) as child:
        assert ready.wait(2)
        child.proc.send_signal(signal.SIGINT)
        code, records, stderr = child.finish()
        assert code == 130 and not records and b"cancelled" in stderr


def numeric_ipv6(exe):
    with listener(True):
        pass

    def send(conn):
        conn.sendall(HEAD)
        chunk(conn, b"data: ipv6 fixture\n\n")
        conn.sendall(b"0\r\n\r\n")

    with server(send, ipv6=True) as endpoint, Cli(exe, endpoint) as child:
        code, records, stderr = child.finish()
        assert code == 0 and not stderr and records[0] == event(1, "message", 1, 12)
        final(records[-1], "eof", 1, True, False)


def prefix_errors_and_event_cap(exe):
    suffixes = [
        (b"data: \xff\n\n", "invalid_utf8"),
        (b"data: " + b"x" * (8 * 1024), "line_limit"),
        ((b"data:" + b"x" * 6000 + b"\n") * 3 + b"\n", "event_data_limit"),
        (b"\n" * (256 * 1024 + 1), "body_limit"),
    ]
    for later, reason in suffixes:
        def fail_suffix(conn):
            conn.sendall(HEAD)
            chunk(conn, b"data: okay\n\n")
            try:
                chunk(conn, later)
            except (BrokenPipeError, ConnectionResetError):
                return
            wait_close(conn)

        with server(fail_suffix) as endpoint, Cli(exe, endpoint) as child:
            code, records, stderr = child.finish()
            assert code == 1 and stderr
            assert records[0] == event(1, "message", 1, 4) and len(records) == 2
            final(records[-1], reason, 1, False, None)

    def early_eof(conn):
        conn.sendall(HEAD)
        chunk(conn, b"data: okay\n\n")
        # Closing without a final HTTP chunk is not clean SSE EOF.

    with server(early_eof) as endpoint, Cli(exe, endpoint) as child:
        code, records, stderr = child.finish()
        assert code == 1 and stderr and len(records) == 2
        final(records[-1], "protocol", 1, False, None)

    def endless(conn):
        conn.sendall(HEAD)
        chunk(conn, b"data:\n\n" * 129)
        wait_close(conn)

    with server(endless) as endpoint, Cli(exe, endpoint) as child:
        code, records, stderr = child.finish()
        assert code == 0 and not stderr
        assert records[:-1] == [event(i, "message", 1, 0) for i in range(1, 129)]
        final(records[-1], "event_limit", 128, True, None)


def reject_before_payload(exe):
    cases = (
        (b"Content-Type: text/plain", b"content type"),
        (b"Content-Type: text/event-stream; charset=latin-1", b"content type"),
        (b"Content-Type: text/event-stream\r\nContent-Type: text/event-stream", b"content type"),
        (b"Content-Type: text/event-stream\r\nContent-Encoding: gzip", b"content encoding"),
        (b"Content-Type: text/event-stream\r\nContent-Length: 262145", b"256 KiB"),
    )
    for headers, explanation in cases:
        def invalid(conn):
            conn.sendall(b"HTTP/1.1 200 OK\r\n" + headers + b"\r\n\r\n")
            wait_close(conn)
        with server(invalid) as endpoint, Cli(exe, endpoint) as child:
            code, records, stderr = child.finish()
            assert code == 1 and not records and explanation in stderr

    def old_http_version(conn):
        conn.sendall(HEAD.replace(b"HTTP/1.1", b"HTTP/1.0", 1))
        wait_close(conn)

    with server(old_http_version) as endpoint, Cli(exe, endpoint) as child:
        code, records, stderr = child.finish()
        assert code == 1 and not records and b"HTTP/1 response" in stderr

    with listener() as second:
        def redirect(conn):
            conn.sendall(b"HTTP/1.1 302 Found\r\nLocation: " + url(second).encode() + b"\r\nContent-Length: 0\r\n\r\n")
            wait_close(conn)
        with server(redirect) as endpoint, Cli(exe, endpoint) as child:
            code, records, stderr = child.finish()
            assert code == 1 and not records and b"no redirect was followed" in stderr
        no_connection(second)

    with listener() as should_not_connect:
        valid = url(should_not_connect)
        invalid = [valid.replace("127.0.0.1", "localhost"), valid + "?data=yes",
                   valid.replace("http://", "https://"), valid.replace("/events", "/%65vents"),
                   valid.replace("http://", "http://" + "fixture-name" + "@")]
        for endpoint in invalid:
            with Cli(exe, endpoint) as child:
                code, records, stderr = child.finish()
                assert code == 1 and not records and b"without query" in stderr
        no_connection(should_not_connect)


if __name__ == "__main__":
    exe = Path(sys.argv[1]).resolve(strict=True)
    before_eof(exe)
    held_open(exe, "cancelled")
    held_open(exe, "deadline")
    cancel_before_head(exe)
    numeric_ipv6(exe)
    prefix_errors_and_event_cap(exe)
    reject_before_payload(exe)
    print("PASS: native IPv4/IPv6 loopback SSE emitted before peer EOF; cancel/deadline closed socket; bounded prefix errors/event cap, no redirects/proxy/payloads")
