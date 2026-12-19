#!/usr/bin/env python3
"""Independent golden fixtures for the actual offline forma-ask CLI."""

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


PROTOCOLS = ('anthropic-messages', 'openai-responses', 'compatible-chat-completions')
MODEL = 'synthetic-selection/exact:revision-1'
MISMATCH = 'synthetic-selection/different:revision-1'
MARK = 'opaque-response-fixture-marker'
TEXT = '试验 🦀 ' + MARK + ' {"type":"tool_use","name":"not-run"}'
MAX_INPUT = 64 * 1024
MAX_FRAME = 4 * 1024


def encoded(data):
    return json.dumps(data, ensure_ascii=False, separators=(',', ':')).encode()


def receipt(protocol):
    if protocol == 'anthropic-messages':
        return {
            'type': 'message', 'id': MARK, 'role': 'assistant', 'model': MODEL,
            'content': [{'type': 'text', 'text': TEXT}], 'stop_reason': 'end_turn',
            'stop_sequence': None, 'usage': {'input_tokens': 17, 'output_tokens': 4},
        }
    if protocol == 'openai-responses':
        return {
            'object': 'response', 'id': MARK, 'created_at': 2200000000, 'model': MODEL,
            'status': 'completed', 'error': None, 'incomplete_details': None,
            'output': [{'type': 'message', 'id': MARK, 'role': 'assistant', 'status': 'completed',
                        'content': [{'type': 'output_text', 'text': TEXT, 'annotations': []}]}],
            'usage': {'input_tokens': 23, 'output_tokens': 0, 'total_tokens': 23},
        }
    assert protocol == 'compatible-chat-completions'
    return {
        'object': 'chat.completion', 'id': MARK, 'created': 2200000000, 'model': MODEL,
        'choices': [{'index': 0, 'message': {'role': 'assistant', 'content': TEXT, 'refusal': None},
                     'finish_reason': 'stop', 'logprobs': None}],
        'system_fingerprint': None, 'usage': {'prompt_tokens': 31, 'completion_tokens': 11, 'total_tokens': 42},
    }


def expected(protocol, input_tokens, output_tokens):
    return {
        'format': 'forma-provider-response-inspection', 'version': 1,
        'protocol': protocol, 'fixture_only': True,
        'model_identity': {'status': 'exact_provider_reported_match', 'upstream_verified': False},
        'reported_usage': {'input_tokens': input_tokens, 'output_tokens': output_tokens},
        'cost': 'unknown',
        'capabilities': dict.fromkeys(('streaming', 'images', 'audio', 'context_limits', 'tools', 'strict_schema'), 'untested'),
        'endpoint_contacted': False, 'execution': 'disabled',
    }


def fixture_signature(path):
    meta = path.stat()
    return (hashlib.sha256(path.read_bytes()).digest(), meta.st_size, meta.st_mtime_ns,
            meta.st_ctime_ns, meta.st_ino)


def invoke(binary, root, *argv):
    # The binary is explicit; never pass ambient provider configuration or keys.
    env = {'LC_ALL': 'C', 'HOME': str(root), 'TMP': str(root), 'TEMP': str(root)}
    if os.name == 'nt' and 'SystemRoot' in os.environ:
        env['SystemRoot'] = os.environ['SystemRoot']
    return subprocess.run([str(binary), *map(str, argv)], input=b'', capture_output=True,
                          timeout=5, cwd=root, env=env, check=False)


def checked(result, root, error=None):
    combined = result.stdout + result.stderr
    for private in (MARK.encode(), MODEL.encode(), MISMATCH.encode(), os.fsencode(root)):
        assert private not in combined
    if error is not None:
        assert result.returncode == 1 and not result.stdout
        assert result.stderr.splitlines() == [f'forma-ask: {error}'.encode()]
        return None
    assert result.returncode == 0 and not result.stderr
    assert 0 < len(result.stdout) <= MAX_FRAME and result.stdout.endswith(b'\n')
    assert len(result.stdout.splitlines()) == 1
    return json.loads(result.stdout)


def call(binary, root, protocol, file, *, expected_model=MODEL, error=None):
    return checked(invoke(binary, root, 'inspect-response', protocol, expected_model, file), root, error)


def check(binary, root, protocol, body, *, counts=None, error=None):
    assert (counts is None) != (error is None)
    fixture = root / (MARK + '-selected.json')
    fixture.write_bytes(body)
    before = fixture_signature(fixture)
    files = sorted(p.name for p in root.iterdir())
    observed = call(binary, root, protocol, fixture, error=error)
    if error is None:
        assert observed == expected(protocol, *counts)
    assert fixture_signature(fixture) == before
    assert sorted(p.name for p in root.iterdir()) == files


def check_wire_contracts(binary, root):
    for i, protocol in enumerate(PROTOCOLS):
        body = receipt(protocol)
        check(binary, root, protocol, encoded(body), counts=((17, 4), (23, 0), (31, 11))[i])
        for other in PROTOCOLS:
            if other != protocol:
                check(binary, root, other, encoded(body), error='fixture_protocol_mismatch')
        for unknown in (None, {}):
            body['usage'] = unknown
            check(binary, root, protocol, encoded(body), counts=(None, None))
        del body['usage']
        check(binary, root, protocol, encoded(body), counts=(None, None))
        body['model'] = MISMATCH
        check(binary, root, protocol, encoded(body), error='reported_model_mismatch')
        body['model'] = MODEL.upper()
        check(binary, root, protocol, encoded(body), error='reported_model_mismatch')
        del body['model']
        check(binary, root, protocol, encoded(body), error='missing_or_invalid_reported_model')

    openai = receipt('openai-responses')
    openai['usage'] = {'total_tokens': 123, 'output_tokens': 0}
    check(binary, root, 'openai-responses', encoded(openai), counts=(None, 0))
    chat = receipt('compatible-chat-completions')
    chat['usage'] = {'total_tokens': 47, 'prompt_tokens': None}
    check(binary, root, 'compatible-chat-completions', encoded(chat), counts=(None, None))
    messages = receipt('anthropic-messages')
    messages['usage'] = {'output_tokens': 0}
    check(binary, root, 'anthropic-messages', encoded(messages), counts=(None, 0))


def check_refusals(binary, root):
    messages, responses, chat = PROTOCOLS
    for protocol in PROTOCOLS:
        doc = receipt(protocol)
        input_name = 'prompt_tokens' if protocol == chat else 'input_tokens'
        for bad in (-1, 0.5, '7', True, 1_000_000_001):
            doc['usage'][input_name] = bad
            check(binary, root, protocol, encoded(doc), error='invalid_reported_usage')
        doc['usage'] = {'cache_hint': 5}
        check(binary, root, protocol, encoded(doc), error='invalid_reported_usage')
        doc['usage'] = [1, 2]
        check(binary, root, protocol, encoded(doc), error='invalid_reported_usage')
        doc = receipt(protocol)
        doc['error'] = {'message': MARK, 'type': 'opaque_fixture_error'}
        check(binary, root, protocol, encoded(doc), error='provider_error_payload_withheld')
        doc = receipt(protocol)
        doc['capabilities'] = {'tools': True, 'vision': True}
        check(binary, root, protocol, encoded(doc), error='unsupported_response_shape')
        doc = receipt(protocol)
        doc['model'] = {'unexpected': MODEL}
        check(binary, root, protocol, encoded(doc), error='missing_or_invalid_reported_model')

    doc = receipt(messages)
    doc['object'] = 'response'
    check(binary, root, messages, encoded(doc), error='unsupported_response_shape')
    doc = receipt(messages)
    doc['content'].append({'type': 'tool_use', 'input': {'opaque': MARK}})
    check(binary, root, messages, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(messages)
    doc['content'] = [{'type': 'image', 'source': MARK}]
    check(binary, root, messages, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(messages)
    doc['stop_reason'] = 'max_tokens'
    check(binary, root, messages, encoded(doc), error='response_not_completed_text')
    check(binary, root, messages, encoded({'type': 'error', 'error': {'message': MARK}}),
          error='provider_error_payload_withheld')

    doc = receipt(responses)
    doc['output'] = [{'type': 'function_call', 'arguments': MARK}]
    check(binary, root, responses, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(responses)
    doc['output'][0]['content'][0]['annotations'] = [{'untrusted_reference': MARK}]
    check(binary, root, responses, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(responses)
    doc['output'][0]['content'][0]['audio'] = None
    check(binary, root, responses, encoded(doc), error='unsupported_response_shape')
    doc = receipt(responses)
    doc['status'] = 'in_progress'
    check(binary, root, responses, encoded(doc), error='response_not_completed_text')

    doc = receipt(chat)
    doc['choices'][0]['message']['tool_calls'] = [{'arguments': MARK}]
    check(binary, root, chat, encoded(doc), error='unsupported_response_shape')
    doc = receipt(chat)
    doc['choices'][0]['message']['audio'] = {'opaque': MARK}
    check(binary, root, chat, encoded(doc), error='unsupported_response_shape')
    doc = receipt(chat)
    doc['choices'][0]['message']['content'] = [{'type': 'image', 'data': MARK}]
    check(binary, root, chat, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(chat)
    doc['choices'].append(doc['choices'][0].copy())
    check(binary, root, chat, encoded(doc), error='nontext_or_unsupported_content')
    doc = receipt(chat)
    doc['choices'][0]['finish_reason'] = 'length'
    check(binary, root, chat, encoded(doc), error='response_not_completed_text')


class OpenWatch:
    """Linux only: verify a synthetic unselected file remains unopened."""
    def __init__(self, path):
        self.fd = None
        if sys.platform == 'linux':
            libc = ctypes.CDLL(None, use_errno=True)
            self.fd = libc.inotify_init1(os.O_CLOEXEC | os.O_NONBLOCK)
            assert self.fd >= 0
            assert libc.inotify_add_watch(self.fd, os.fsencode(path), 0x20) >= 0

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.fd is not None:
            os.close(self.fd)

    def has_open(self):
        assert self.fd is not None
        try:
            return bool(os.read(self.fd, 4096))
        except BlockingIOError:
            return False


def check_input_and_inert_text(binary, root):
    protocol = PROTOCOLS[0]
    decoy = root / (MARK + '-unselected.json')
    decoy.write_bytes(b'not a response fixture')
    before = fixture_signature(decoy)
    doc = receipt(protocol)
    doc['content'][0]['text'] += ' inert file mention: ' + decoy.as_uri()
    good = encoded(doc)
    with OpenWatch(decoy) as watch:
        check(binary, root, protocol, good, counts=(17, 4))
        if watch.fd is not None:
            assert watch.has_open() is False
            # Positive probe control after the CLI is gone. No child data read.
            with decoy.open('rb'):
                pass
            assert watch.has_open() is True
    assert fixture_signature(decoy) == before
    padded = good + b' ' * (MAX_INPUT - len(good))
    check(binary, root, protocol, padded, counts=(17, 4))
    for bad, error in (
        (padded + b' ', 'fixture_byte_limit'), (good + b' {}', 'invalid_fixture_json'),
        (good + b'\xff', 'fixture_not_utf8'), (b'', 'invalid_fixture_json'),
        (good[:-1] + br',"mo\u0064el":"other"}', 'duplicate_fixture_key'),
        (b'[' * 33 + b'0' + b']' * 33, 'fixture_depth_limit'),
        (b'[' + b'0,' * 16383 + b'0]', 'fixture_node_limit'),
    ):
        check(binary, root, protocol, bad, error=error)

    fixture = root / (MARK + '-selected.json')
    fixture.write_bytes(good)
    call(binary, root, 'guess-protocol', fixture, error='unsupported_fixture_protocol')
    call(binary, root, protocol, fixture, expected_model='not://a/model', error='invalid_expected_model')
    checked(invoke(binary, root, 'inspect-response', protocol, MODEL), root, 'invalid_inspect_response_arguments')
    checked(invoke(binary, root, 'inspect-response', protocol, MODEL, fixture, MARK),
            root, 'invalid_inspect_response_arguments')
    call(binary, root, protocol, '-', error='invalid_fixture_path')
    call(binary, root, protocol, 'file:/not-followed', error='invalid_fixture_path')
    call(binary, root, protocol, root, error='fixture_not_single_regular_file')
    if os.name == 'posix':
        alias = root / (MARK + '-leaf.json')
        alias.symlink_to(fixture)
        call(binary, root, protocol, alias, error='fixture_not_single_regular_file')
        alias.unlink()
        os.link(fixture, alias)
        call(binary, root, protocol, alias, error='fixture_not_single_regular_file')
        alias.unlink()
        inside = root / 'inside'
        inside.mkdir()
        (inside / 'response.json').write_bytes(good)
        alias.symlink_to(inside, target_is_directory=True)
        call(binary, root, protocol, alias / 'response.json', error='invalid_fixture_path')


if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('binary', type=Path)
    exe = cli.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='forma-provider-response-oracle-') as td:
        root = Path(td).resolve()
        check_wire_contracts(exe, root)
        check_refusals(exe, root)
        check_input_and_inert_text(exe, root)
    print('PASS: actual offline CLI vs three synthetic golden envelopes; cross-schema/model/counter/limit '
          'refusals, inert content, no raw disclosure, source bytes/metadata and file list preserved.')
