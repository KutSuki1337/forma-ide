#!/usr/bin/env python3
"""Independent loopback Ollama protocol fixture. It is not a real inference engine."""

import argparse
import errno
import json
import os
import select
import signal
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


QUESTION = 'Скажи «привет» на китайском 🦀'
MARK = 'opaque-fictional-fixture-content'


class Api(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        model = data.get('model')
        self.server.visits.append((self.path, data, {k.lower() for k in self.headers}))
        assert self.headers['Content-Type'] == 'application/json'
        self.close_connection = True
        if self.path == '/api/show':
            mode = model.split(':')[-1]
            if mode == 'reroute':
                self.send_response(302)
                self.send_header('Location', '/never-followed')
                self.send_header('Content-Length', 0)
                self.end_headers()
                return
            if mode == 'absent':
                self.one_json({'error': MARK}, 404)
                return
            meta = {'model_info': {'general.architecture': 'fixture'}, 'capabilities': ['completion'], 'modelfile': MARK}
            if mode == 'alias':
                meta.update(remote_model='linked:name', remote_host='http://uncontacted.invalid')
            self.one_json(meta)
        elif self.path == '/api/chat':
            self.stream_chat(model.split(':')[-1])
        else:
            self.one_json({'error': MARK}, 404)

    def one_json(self, doc, status=200):
        b = json.dumps(doc).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', len(b))
        self.end_headers()
        self.wfile.write(b)

    def stream_chat(self, mode):
        self.send_response(200)
        self.send_header('Content-Type', 'application/x-ndjson; charset=UTF-8')
        self.send_header('Set-Cookie', 'fixture=' + MARK)
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        pieces = lambda content, done=False: json.dumps({'message': {'role': 'assistant', 'content': content, 'thinking': MARK}, 'done': done, **({'done_reason': 'stop', 'eval_count': 4} if done else {})}, ensure_ascii=False).encode() + b'\n'
        try:
            if mode == 'tool':
                self.chunk(b'{"done":false,"message":{"role":"assistant","content":"withheld tool text","tool_calls":[{}]}}\n')
            elif mode == 'error':
                self.chunk(json.dumps({'error': MARK}).encode() + b'\n')
            elif mode == 'torn':
                self.chunk(pieces('incomplete text'))
            elif mode == 'huge':
                self.chunk(pieces('x' * 4000))
            else:
                # Fragment the UTF-8 bytes themselves, not just JSON lines.
                first = pieces('你好 🦀')
                for i in range(0, len(first), 3):
                    self.chunk(first[i:i+3])
                if mode == 'live':
                    assert self.server.release.wait(4), 'client did not render incrementally'
                    self.chunk(pieces('!\x1b[0m', done=True))
                elif mode in ('cancel', 'deadline'):
                    self.connection.settimeout(4)
                    try:
                        if self.connection.recv(1) == b'':
                            self.server.transport_closed.set()
                    except (ConnectionResetError, ConnectionAbortedError):
                        self.server.transport_closed.set()
                    except socket.timeout:
                        pass
                    return
                else:
                    self.chunk(pieces('!', done=True))
            self.wfile.write(b'0\r\n\r\n')
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass

    def chunk(self, data):
        self.wfile.write(f'{len(data):x}\r\n'.encode() + data + b'\r\n')


def verify(binary):
    binary = binary.resolve(strict=True)
    if os.name != 'posix':
        print('SKIP: terminal privacy/PTY acceptance requires POSIX; run native terminal acceptance separately')
        return
    import pty
    import tty

    with tempfile.TemporaryDirectory(prefix='forma-ask-clean-profile-') as home, ThreadingHTTPServer(('127.0.0.1', 0), Api) as server:
        isolated = Path(home)
        project = isolated / 'unshared-project'
        project.mkdir()
        (project / 'fixture_context.txt').write_text(MARK, encoding='utf-8')

        def snapshot_paths():
            return {str(p.relative_to(isolated)): p.read_bytes() if p.is_file() else None for p in isolated.rglob('*')}

        before = snapshot_paths()
        server.visits = []
        server.release = threading.Event()
        server.transport_closed = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f'http://127.0.0.1:{server.server_port}'
        env = {k: os.environ[k] for k in ('PATH', 'SystemRoot', 'TEMP', 'TMP') if k in os.environ}
        env.update({'API_KEY': MARK, 'AUTHORIZATION': MARK, 'HTTP_PROXY': 'http://127.0.0.1:1', 'HOME': home, 'XDG_CACHE_HOME': str(isolated / 'cache'), 'XDG_CONFIG_HOME': str(isolated / 'config'), 'XDG_STATE_HOME': str(isolated / 'state'), 'TMPDIR': home})

        def cli(mode, *flags, cancel=False, partial=False, addr=origin):
            master, slave = pty.openpty()
            tty.setraw(slave)
            cmd = [str(binary), addr, 'fixture:' + mode, '--trust-local', *flags]
            visits_before_enter = len(server.visits)
            child = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave, env=env, cwd=project, close_fds=True)
            os.close(slave)
            received = bytearray()
            entered = False
            action = False
            try:
                end = time.monotonic() + 7
                while time.monotonic() < end:
                    if not select.select([master], [], [], max(0, end-time.monotonic()))[0]:
                        break
                    try:
                        chunk = os.read(master, 16384)
                    except OSError as e:
                        if e.errno == errno.EIO:
                            break
                        raise
                    if not chunk:
                        break
                    received.extend(chunk)
                    if not entered and b'Type one non-sensitive question' in received:
                        assert len(server.visits) == visits_before_enter, 'client contacted backend before user input'
                        os.write(master, (QUESTION + '\n').encode())
                        entered = True
                    if not action and '你好 🦀'.encode() in received:
                        if mode == 'live':
                            # This answer piece arrived before the server sent `done`.
                            server.release.set()
                        if cancel:
                            child.send_signal(signal.SIGINT)
                        action = True
                if partial:
                    assert action, 'fixture should have delivered one visible partial result'
                code = child.wait(timeout=2)
                answer = received.decode('utf-8')
                assert MARK not in answer and QUESTION not in answer and '\x1b' not in answer
                return code, answer
            finally:
                os.close(master)
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=2)

        try:
            noninteractive = subprocess.run([str(binary), origin, 'fixture:live', '--trust-local'], input=QUESTION + '\n', capture_output=True, encoding='utf-8', timeout=3, env=env, cwd=project)
            assert noninteractive.returncode != 0 and not server.visits
            assert cli('live', addr='http://192.0.2.1:8000')[0] != 0 and not server.visits
            code, answer = cli('live', '--max-tokens', '12', partial=True)
            assert code == 0 and '你好 🦀!�[0m' in answer, answer
            for mode, message in [('alias', 'compatible local metadata'), ('reroute', 'HTTP 302'), ('absent', 'HTTP 404')]:
                start = len(server.visits)
                code, answer = cli(mode)
                assert code != 0 and message in answer, answer
                assert [v[0] for v in server.visits[start:]] == ['/api/show']
            for mode, message in [('tool', 'not executed'), ('error', 'raw message withheld'), ('torn', 'valid final record'), ('huge', 'byte cap')]:
                flags = ['--max-bytes', '120'] if mode == 'huge' else []
                code, answer = cli(mode, *flags)
                assert code != 0 and message in answer, answer
                assert 'withheld tool text' not in answer
            code, answer = cli('deadline', '--timeout-ms', '350', partial=True)
            assert code != 0 and 'deadline expired' in answer and server.transport_closed.wait(2)
            server.transport_closed.clear()
            code, answer = cli('cancel', cancel=True, partial=True)
            assert code == 130 and 'cancelled' in answer and server.transport_closed.wait(2)
            for path, body, headers in server.visits:
                assert not {'authorization', 'cookie', 'proxy-authorization', 'x-api-key'} & headers
                assert MARK not in json.dumps(body)
                if path == '/api/show':
                    assert set(body) == {'model', 'verbose'} and body['verbose'] is False
                else:
                    assert path == '/api/chat' and set(body) == {'model', 'messages', 'stream', 'think', 'keep_alive', 'options'}
                    assert body['messages'] == [{'role': 'user', 'content': QUESTION}]
                    assert body['stream'] is True and body['think'] is False and body['keep_alive'] == 0
                    assert body['options'] == {'num_ctx': 4096, 'num_predict': 12 if body['model'] == 'fixture:live' else 512}
            assert snapshot_paths() == before, 'Ask created or modified files in clean profile/project'
            print('PASS: user CLI versus local Ollama protocol fixture; incremental UTF-8 NDJSON, no pre-input contact, no profile/project writes, no tools/keys, blocked remote/redirect, cap, timeout, Ctrl+C and transport closure. Real inference not exercised.')
        finally:
            server.release.set()
            server.shutdown()
            thread.join(timeout=3)


if __name__ == '__main__':
    arg = argparse.ArgumentParser(description=__doc__)
    arg.add_argument('binary', type=Path)
    verify(arg.parse_args().binary)
