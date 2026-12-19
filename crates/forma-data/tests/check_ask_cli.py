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
PROMPT = b'Type one non-sensitive question for the selected local model:\n'
USAGE_FINAL = {
    'usage-missing': {'eval_count': None},
    'usage-zero': {'prompt_eval_count': 0, 'eval_count': 0},
    'usage-exact': {'prompt_eval_count': (1 << 64) - 1, 'eval_count': 4},
    'usage-length': {'prompt_eval_count': 5, 'eval_count': 512, 'done_reason': 'length'},
    'usage-other': {'prompt_eval_count': 7, 'done_reason': MARK},
    'usage-bad-counter': {'prompt_eval_count': '4', 'eval_count': 1},
    'usage-over-cap': {'prompt_eval_count': 5, 'eval_count': 513},
    'usage-after-done': {'prompt_eval_count': 8, 'eval_count': 2},
}


class Api(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def parse_request(self):
        accepted = super().parse_request()
        if accepted:
            self.server.requests.append((self.command, self.path))
        return accepted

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
            elif mode in USAGE_FINAL:
                self.usage_chat(mode)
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

    def usage_chat(self, mode):
        def record(content, done, fields):
            data = {'done': done, 'model': MARK,
                    'message': {'role': 'assistant', 'content': content, 'thinking': MARK},
                    **fields}
            self.chunk(json.dumps(data, ensure_ascii=False).encode() + b'\n')

        # Counters on a nonterminal frame must not become final observations.
        record('你好 🦀', False, {'prompt_eval_count': 59, 'eval_count': 9})
        record('!\x1b[0m', True, {'done_reason': 'stop', **USAGE_FINAL[mode]})
        if mode == 'usage-after-done':
            # Even valid final counters are withheld if the stream fails later.
            self.chunk(json.dumps({'error': MARK}).encode() + b'\n')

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
        server.requests = []
        server.release = threading.Event()
        server.transport_closed = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f'http://127.0.0.1:{server.server_port}'
        env = {k: os.environ[k] for k in ('PATH', 'SystemRoot', 'TEMP', 'TMP') if k in os.environ}
        env.update({'API_KEY': MARK, 'AUTHORIZATION': MARK, 'HTTP_PROXY': 'http://127.0.0.1:1', 'HOME': home, 'XDG_CACHE_HOME': str(isolated / 'cache'), 'XDG_CONFIG_HOME': str(isolated / 'config'), 'XDG_STATE_HOME': str(isolated / 'state'), 'TMPDIR': home})

        def cli(mode, *flags, cancel=False, partial=False, addr=origin, split_stderr=False):
            master, slave = pty.openpty()
            tty.setraw(slave)
            cmd = [str(binary), addr, 'fixture:' + mode, '--trust-local', *flags]
            requests_before_enter = len(server.requests)
            child = subprocess.Popen(cmd, stdin=slave, stdout=slave,
                                     stderr=subprocess.PIPE if split_stderr else slave,
                                     env=env, cwd=project, close_fds=True)
            os.close(slave)
            received = bytearray()
            diagnostics = bytearray()
            readers = {master: received}
            if child.stderr is not None:
                readers[child.stderr.fileno()] = diagnostics
            entered = False
            action = False
            try:
                end = time.monotonic() + 7
                while readers and time.monotonic() < end:
                    ready, _, _ = select.select(readers, [], [], max(0, end-time.monotonic()))
                    for fd in ready:
                        try:
                            chunk = os.read(fd, 16384)
                        except OSError as e:
                            if fd != master or e.errno != errno.EIO:
                                raise
                            chunk = b''
                        if not chunk:
                            del readers[fd]
                            continue
                        readers[fd].extend(chunk)
                        assert len(readers[fd]) <= 64 * 1024, 'unexpected excess fixture output'
                    if not entered and PROMPT in received:
                        assert len(server.requests) == requests_before_enter, 'client contacted backend before user input'
                        os.write(master, (QUESTION + '\n').encode())
                        entered = True
                    if not action and '你好 🦀'.encode() in received:
                        if mode == 'live':
                            # This answer piece arrived before the server sent `done`.
                            server.release.set()
                        if cancel:
                            child.send_signal(signal.SIGINT)
                        action = True
                assert not readers, 'fixture did not close its output pipes'
                if partial:
                    assert action, 'fixture should have delivered one visible partial result'
                code = child.wait(timeout=2)
                combined = received + diagnostics
                assert MARK.encode() not in combined and QUESTION.encode() not in combined and b'\x1b' not in combined
                if split_stderr:
                    return code, bytes(received), bytes(diagnostics)
                return code, received.decode('utf-8', 'strict')
            finally:
                os.close(master)
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=2)
                if child.stderr is not None:
                    child.stderr.close()

        try:
            noninteractive = subprocess.run([str(binary), origin, 'fixture:live', '--trust-local'], input=QUESTION + '\n', capture_output=True, encoding='utf-8', timeout=3, env=env, cwd=project)
            assert noninteractive.returncode != 0 and not server.visits
            noninteractive_usage = subprocess.run(
                [str(binary), origin, 'fixture:usage-zero', '--trust-local', '--usage-json'],
                input=(QUESTION + '\n').encode(), capture_output=True, timeout=3, env=env, cwd=project,
            )
            assert noninteractive_usage.returncode == 1 and not noninteractive_usage.stdout
            assert noninteractive_usage.stderr == b'forma-ask: an interactive terminal is required; piped questions/output are disabled\n'
            assert not server.requests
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
            verify_usage(cli, server)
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


def verify_usage(cli, server):
    expected_answer = PROMPT + '你好 🦀!�[0m\n'.encode()
    both = [('POST', '/api/show'), ('POST', '/api/chat')]

    def unique_fields(pairs):
        record = dict(pairs)
        assert len(record) == len(pairs)
        return record

    def counted(mode, *flags, paths=both, **kwargs):
        start = len(server.requests)
        result = cli(mode, *flags, split_stderr=True, **kwargs)
        assert server.requests[start:] == paths, 'usage option changed HTTP request count or route'
        return result

    for mode, inputs, outputs, end in (
        ('usage-missing', None, None, 'stop'),
        ('usage-zero', '0', '0', 'stop'),
        ('usage-exact', '18446744073709551615', '4', 'stop'),
        ('usage-length', '5', '512', 'length'),
        ('usage-other', '7', None, 'other'),
    ):
        legacy = b'forma-ask: the model stopped at its generation limit\n' if end == 'length' else b''
        assert counted(mode) == (0, expected_answer, legacy)
        code, stdout, stderr = counted(mode, '--usage-json')
        assert code == 0 and stdout == expected_answer
        assert 0 < len(stderr) <= 256 and stderr.endswith(b'\n') and len(stderr.splitlines()) == 1
        assert b'fixture:' not in stderr and b'localhost' not in stderr and b'127.0.0.1' not in stderr
        assert json.loads(stderr.decode('ascii'), object_pairs_hook=unique_fields) == {
            'format': 'forma-ollama-usage', 'version': 1, 'end': end, 'cost': 'unknown',
            'reported_usage': {'input_tokens': inputs, 'output_tokens': outputs},
        }

    for mode, paths, diagnostic in (
        ('reroute', both[:1], b'local Ollama Preflight returned HTTP 302; raw payload withheld'),
        ('tool', both, b'Ollama returned a tool or non-assistant message; not executed'),
        ('error', both, b'Ollama reported a stream error; raw message withheld'),
        ('torn', both, b'Ollama response ended before a valid final record'),
        ('usage-bad-counter', both, b'invalid or unsupported Ollama response; raw payload withheld'),
        ('usage-over-cap', both, b'Ollama reported a token count above the requested generation cap'),
        ('usage-after-done', both, b'invalid or unsupported Ollama response; raw payload withheld'),
    ):
        code, _, stderr = counted(mode, '--usage-json', paths=paths)
        assert code == 1 and stderr == b'forma-ask: ' + diagnostic + b'\n'
    for mode, opts, cancel, code, diagnostic in (
        ('cancel', (), True, 130, b'Ollama Ask cancelled; output may be incomplete'),
        ('deadline', ('--timeout-ms', '750'), False, 1, b'Ollama Ask deadline expired; output may be incomplete'),
    ):
        server.transport_closed.clear()
        outcome, _, stderr = counted(mode, '--usage-json', *opts, cancel=cancel, partial=True)
        assert outcome == code and stderr == b'forma-ask: ' + diagnostic + b'\n'
        assert server.transport_closed.wait(2)
    print('PASS: opt-in usage JSON exactly one stderr record on success; identical stdout, '
          'unknown/zero/exact counts, no failure usage, exact POST count and route.')


if __name__ == '__main__':
    arg = argparse.ArgumentParser(description=__doc__)
    arg.add_argument('binary', type=Path)
    verify(arg.parse_args().binary)
