#!/usr/bin/env python3
"""Exercise rolling checkpoints, resume, cancellation and overflow recovery through RPC."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


WINDOW = 4096
MARKER = re.compile(r'@F[0-9]+@')
MODEL = 'fixture'
CHECKPOINT = 'Retained fixture facts: '


def body_text(message):
    body = message['content']
    if isinstance(body, str):
        return body
    return ''.join(part['text'] for part in body or [] if part['type'] == 'text')


def content_message(role, text):
    return {'role': role, 'content': [{'type': 'text', 'text': text}]}


def seed(path, count, filler=800):
    """Produce an ordinary v3 legacy session with no previously reported token usage."""
    parent = None
    entries = [{'type': 'session', 'version': 3, 'id': 'synthetic', 'cwd': str(path.parent)}]
    for index in range(count):
        message = content_message('assistant' if index % 2 else 'user', f'@F{index}@ ' + 'x' * filler)
        if message['role'] == 'assistant':
            message.update(model=MODEL, provider='local', stopReason='stop')
        entry_id = f'entry-{index}'
        entries.append({'type': 'message', 'id': entry_id, 'parentId': parent, 'message': message})
        parent = entry_id
    path.write_text(''.join(json.dumps(entry) + '\n' for entry in entries))


def checkpoints(path):
    return [e for e in map(json.loads, path.read_text().splitlines()) if e['type'] == 'compaction']


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def reply(self, value, status=200):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass  # The cancellation test disconnects deliberately.

    def do_GET(self):
        self.server.lookups.append(self.path)
        if self.path == '/v1/models':
            self.reply(self.server.metadata, self.server.metadata_status)
        else:
            self.send_error(404)

    def do_POST(self):
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        messages = request['messages']
        # The fake server's token accounting is deterministic and includes the rendered envelope.
        serialized = json.dumps([messages, request.get('tools', [])], separators=(',', ':'))
        prompt_tokens = (len(serialized.encode()) + 3) // 4
        state = self.server
        summary = '<conversation>' in body_text(messages[-1]) if messages[-1].get('content') else False
        budget = request['max_completion_tokens']

        if summary:
            prompt = body_text(messages[-1])
            fresh = prompt.split('<conversation>\n', 1)[1].split('</conversation>', 1)[0]
            if state.mode == 'adaptive' and len(fresh.encode()) > 850:
                state.summary_rejections += 1
                prompt_tokens = WINDOW + 1
        else:
            state.chats.append(messages)
            if state.mode == 'measured' and len(state.chats) == 1:
                prompt_tokens = 3834
        # In recovery mode the tool result is more expensive to tokenize than the
        # client estimated. The server reports the same diagnostic as the real incident.
        if (state.mode == 'tool' and messages[-1]['role'] == 'tool'
                and all(CHECKPOINT not in body_text(m) for m in messages)):
            prompt_tokens = WINDOW + 1
        if prompt_tokens + budget > WINDOW:
            self.reply({'error': {'type': 'BadRequestError', 'code': 400, 'param': 'input_tokens',
                                  'message': f"This model's maximum context length is {WINDOW} tokens. "
                                  f"However, your prompt contains {prompt_tokens} input tokens. "
                                  "Please reduce the length of the input prompt."}}, 400)
            return
        reason = 'stop'
        if summary:
            state.summary_inputs.append(prompt_tokens)
            state.fragments.append(fresh)
            previous = re.search(r'<previous-summary>\n(.*?)\n</previous-summary>', prompt, re.S)
            previous = previous.group(1) if previous else ''
            facts = MARKER.findall(previous) + MARKER.findall(fresh)
            result = CHECKPOINT + ' '.join(facts)
            state.passes.append((previous, MARKER.findall(fresh), result))
            if state.mode == 'truncate' and len(state.passes) == 2:
                reason = 'length'
            if state.mode == 'abort' and len(state.passes) == 2:
                state.paused.set()
                state.release.wait(10)
            message = {'content': result}
        elif state.mode == 'bad':
            self.reply({'error': {'type': 'BadRequestError', 'code': 400, 'param': 'temperature',
                                  'message': 'Invalid temperature for this sampling context'}}, 400)
            return
        elif ((state.mode == 'tool' and len(state.chats) == 1)
              or (state.mode == 'tools-loop' and len(state.chats) <= state.tool_rounds)):
            reason = 'tool_calls'
            command = ("printf 'once\\n' >> executions; printf result-ok" if state.mode == 'tool'
                       else f'cat chunk-{len(state.chats) - 1}.txt')
            message = {'tool_calls': [{'id': f'call-{len(state.chats)}', 'type': 'function', 'function': {
                'name': 'bash', 'arguments': json.dumps({'command': command})}}]}
        else:
            message = {'content': 'continued'}
        usage = {'prompt_tokens': prompt_tokens, 'completion_tokens': 8, 'total_tokens': prompt_tokens + 8}
        if state.mode == 'measured' and not summary and len(state.chats) == 1:
            usage['prompt_tokens_details'] = {'cached_tokens': 3800}
        self.reply({'choices': [{'message': message, 'finish_reason': reason}], 'usage': usage})


@contextlib.contextmanager
def rpc(binary, root, path, tools=False):
    args = [binary, '--mode', 'rpc', '--session', path, '--model', MODEL,
            '--no-context-files', '--no-mcp', '--no-extensions', '--system-prompt', 'Regression fixture.']
    args += ['--tools', 'bash'] if tools else ['--no-tools']
    proc = subprocess.Popen(args, cwd=root, env={'HOME': str(root), 'PATH': os.defpath,
                            'PI_CODING_AGENT_DIR': str(root)}, text=True, bufsize=1,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    events = queue.Queue()

    def read():
        for line in proc.stdout:
            events.put(json.loads(line))
        events.put(None)

    def until(predicate):
        deadline = time.monotonic() + 10
        seen = []
        while True:
            try:
                event = events.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise AssertionError(f'RPC timeout; recent events {[e["type"] for e in seen[-8:]]}') from None
            assert event is not None, 'unexpected RPC EOF'
            seen.append(event)
            if predicate(event):
                return seen

    def call(kind, **fields):
        proc.stdin.write(json.dumps(dict(fields, type=kind, id=kind)) + '\n')
        proc.stdin.flush()
        return until(lambda e: e.get('type') == 'response' and e.get('id') == kind)[-1]

    def prompt(text):
        assert call('prompt', message=text)['success']
        return until(lambda e: e['type'] == 'agent_settled')

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        yield call, prompt
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        reader.join()
        proc.stdout.close()


def assert_continued(events):
    messages = [e['message'] for e in events if e['type'] == 'message_end']
    assert messages and body_text(messages[-1]) == 'continued', messages[-1:] or events[-3:]


def verify_history(messages, count):
    markers = [marker for m in messages for marker in MARKER.findall(body_text(m))]
    assert markers == [f'@F{i}@' for i in range(count)], markers


def reset(server, mode='normal'):
    server.mode = mode
    server.lookups = []
    server.metadata = {'data': [{'id': MODEL, 'max_model_len': WINDOW}]}
    server.metadata_status = 200
    server.chats = []
    server.summary_rejections = 0
    server.fragments = []
    server.summary_inputs = []
    server.passes = []
    server.paused = threading.Event()
    server.release = threading.Event()


def startup_window(binary, root, server):
    reset(server)
    config_path = root / 'models.json'
    original = config_path.read_text()
    config = json.loads(original)
    selected = config['providers']['local']
    config['providers']['unselected'] = {
        'baseUrl': f'http://127.0.0.1:{server.server_port}/unselected/v1',
        'models': [{'id': 'unselected-model', 'contextWindow': 1024}]}
    config_path.write_text(json.dumps(config))
    fresh = root / 'startup.jsonl'
    restored = root / 'startup-restored.jsonl'
    seed(restored, 2, 10)
    records = list(map(json.loads, restored.read_text().splitlines()))
    records[-1]['message'].update(contextWindow=1536, usage={'input': 56, 'output': 8, 'totalTokens': 64})
    restored.write_text(''.join(json.dumps(r) + '\n' for r in records))
    original_history = restored.read_bytes()

    def check(path, expected):
        server.lookups.clear()
        with rpc(binary, root, path) as (call, _):
            state = call('get_state')['data']
            assert state['model']['id'] == MODEL and state['model']['contextWindow'] == expected, state
            assert call('get_session_stats')['data']['contextUsage']['contextWindow'] == expected
            catalog = call('get_available_models')['data']['models']
            assert next(m for m in catalog if m['id'] == MODEL) == state['model']
            assert next(m for m in catalog if m['id'] == 'unselected-model')['contextWindow'] == 1024
        assert server.lookups == ['/v1/models'], server.lookups
        assert not server.chats

    try:
        # Live metadata is authoritative even when a saved turn observed a smaller window.
        server.metadata['data'].insert(0, {'id': 'another-model', 'max_model_len': 128})
        check(fresh, WINDOW)
        check(restored, WINDOW)
        selected['models'][0]['contextWindow'] = 2048
        config_path.write_text(json.dumps(config))
        check(restored, 2048)
        for metadata, status in [({'data': [{'id': MODEL}]}, 200), ({'error': 'unavailable'}, 503)]:
            server.metadata, server.metadata_status = metadata, status
            check(fresh, 2048)
            check(restored, 1536)
        assert restored.read_bytes() == original_history
    finally:
        config_path.write_text(original)
    print('PASS startup context before first prompt, model scoping, profile cap and fallback after resume')


def rollover(binary, root, server):
    reset(server)
    path = root / 'rolling.jsonl'
    seed(path, 60)
    original = path.read_bytes()
    with rpc(binary, root, path) as (call, prompt):
        events = prompt('@F60@')
        assert_continued(events)
        assert any(e['type'] == 'turn_start' and e.get('contextWindow') == WINDOW for e in events)
        assert len(server.passes) > 1, 'oversized legacy history must roll through smaller summary calls'
        verify_history(server.chats[-1], 61)
        first = checkpoints(path)
        assert first and path.read_bytes().startswith(original)
        progress = [e for e in events if e['type'] == 'compaction_progress' and e['requestUsage']]
        totals = first[-1]['usage']
        assert progress[-1]['usage'] == totals
        assert totals['input'] == sum(server.summary_inputs) and totals['output'] == 8 * len(server.passes)
        assert [e['requestUsage']['input'] for e in progress] == server.summary_inputs
        assert [e['pass'] for e in progress] == list(range(1, len(server.passes) + 1))
        before_restart = call('get_session_stats')['data']['tokens']
        assert before_restart['output'] == totals['output'] + 8  # the continued assistant reply
        assert call('get_state')['data']['model']['contextWindow'] == WINDOW
    with rpc(binary, root, path) as (call, prompt):
        assert call('get_session_stats')['data']['tokens'] == before_restart
        verify_history(call('get_messages')['data']['messages'], 61)
        for i in range(61, 75):
            assert_continued(prompt(f'@F{i}@ ' + 'y' * 1600))
            verify_history(server.chats[-1], i + 1)
        assert len(checkpoints(path)) > len(first)
    # A later pass consumes the exact last successful summary and only subsequent history.
    previous = ''
    for supplied, added, result in server.passes:
        assert supplied == previous, (supplied, previous)
        assert result == CHECKPOINT + ' '.join(MARKER.findall(previous) + added)
        previous = result
    assert path.read_bytes().startswith(original)
    with rpc(binary, root, path) as (call, _):
        verify_history(call('get_messages')['data']['messages'], 75)
    print('PASS rolling checkpoints, bounded summary requests, ordered history, continued replies and resume')


def sizing_cases(binary, root, server):
    reset(server, 'adaptive')
    path = root / 'adaptive.jsonl'
    seed(path, 4, 1)
    records = list(map(json.loads, path.read_text().splitlines()))
    original = '@F0@ ' + '雪🙂' * 2400
    records[1]['message']['content'][0]['text'] = original
    path.write_text(''.join(json.dumps(rec) + '\n' for rec in records))
    with rpc(binary, root, path) as (call, _):
        assert call('compact')['success']
    assert server.summary_rejections and len(server.fragments) > 1
    complete = ''.join(server.fragments)
    assert complete.count(original) == 1, 'a rejected or split fragment was skipped or repeated'
    print('PASS smaller retries of rejected summary requests preserve oversized Unicode messages')

    reset(server, 'measured')
    path = root / 'measured.jsonl'
    seed(path, 8, 10)
    with rpc(binary, root, path) as (_, prompt):
        assert_continued(prompt('@F8@'))
        assert not server.passes
        events = prompt('@F9@')
        assert_continued(events)
        assert any(e['type'] == 'compaction_start' and e['reason'] == 'threshold' for e in events)
        assert len(server.chats) == 2, 'the prior measured context should trigger before a rejected chat'
        verify_history(server.chats[-1], 10)
    print('PASS provider measurements including cached input trigger compaction before the next request')


def failure_atomicity(binary, root, server):
    reset(server, 'truncate')
    path = root / 'truncated.jsonl'
    seed(path, 60)
    original = path.read_bytes()
    with rpc(binary, root, path) as (call, _):
        reply = call('compact')
        assert not reply['success'] and len(server.passes) == 2, reply
    assert path.read_bytes() == original, 'a truncated later pass must not commit a partial checkpoint'

    reset(server, 'abort')
    with rpc(binary, root, path) as (call, _):
        try:
            assert call('prompt', message='continue')['success']
            assert server.paused.wait(5), 'second summary pass never started'
            assert call('abort')['success']
        finally:
            server.release.set()
        assert not checkpoints(path)
        verify_history(call('get_messages')['data']['messages'], 60)
    assert path.read_bytes().startswith(original)
    print('PASS cancellation and incomplete later summary leave original history intact')


def long_tool_turn(binary, root, server):
    reset(server, 'tools-loop')
    server.tool_rounds = 28
    for i in range(server.tool_rounds):
        (root / f'chunk-{i}.txt').write_text(f'@F{i}@ ' + 'a' * 1500)
    path = root / 'long-tools.jsonl'
    request = 'Keep this exact active request across every tool result and checkpoint.'
    with rpc(binary, root, path, tools=True) as (_, prompt):
        assert_continued(prompt(request))
    assert len(checkpoints(path)) >= 2
    assert len(server.chats) == server.tool_rounds + 1
    for i, messages in enumerate(server.chats):
        assert sum(m['role'] == 'user' and body_text(m) == request for m in messages) == 1
        verify_history(messages, i)
        for prev, current in zip(messages, messages[1:]):
            if current['role'] == 'tool':
                assert current['tool_call_id'] in [c['id'] for c in prev.get('tool_calls', [])]
    with rpc(binary, root, path) as (call, _):
        restored = call('get_messages')['data']['messages']
        verify_history(restored, server.tool_rounds)
        assert sum(body_text(m) == request for m in restored) == 1
    print('PASS a tool-only continuation retains the exact active request and intact tool groups across checkpoints')


def overflow_cases(binary, root, server):
    reset(server, 'tool')
    path = root / 'tool.jsonl'
    seed(path, 8, 200)
    with rpc(binary, root, path, tools=True) as (_, prompt):
        events = prompt('@F8@ run the test tool')
        assert_continued(events)
    assert (root / 'executions').read_text().splitlines() == ['once']
    assert server.passes and len(server.chats) >= 3
    verify_history(server.chats[-1], 9)
    assert 'result-ok' in json.dumps(server.chats[-1]), 'tool result missing on retry'
    print('PASS underestimated tool continuation recovers without re-executing the tool')

    for name, disabled, size in [('giant', False, 24000), ('disabled', True, 400), ('bad', False, 5)]:
        reset(server, name)
        path = root / f'{name}.jsonl'
        # Disabled compaction must also reject an over-window prompt when older history exists.
        if disabled:
            seed(path, 35)
        else:
            seed(path, 8 if name == 'bad' else 0, 200)
        latest = 'z' * size
        with rpc(binary, root, path) as (call, prompt):
            if disabled:
                assert call('set_auto_compaction', enabled=False)['success']
            events = prompt(latest)
            assert any(e['type'] == 'agent_settled' for e in events)
            messages = call('get_messages')['data']['messages']
            assert latest in [body_text(m) for m in messages]
            assert all(body_text(m) != 'continued' for m in messages)
        assert len(server.chats) <= 1 and not server.passes and not checkpoints(path), name
        if name == 'bad':
            errors = [m.get('errorMessage', '') for m in messages]
            assert any('Invalid temperature' in err for err in errors), errors
    print('PASS irreducible user input, disabled compaction and unrelated HTTP errors terminate cleanly')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Fixture) as server:
        root = Path(tmp)
        (root / 'models.json').write_text(json.dumps({'providers': {'local': {
            'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
            'models': [{'id': MODEL, 'contextWindow': 8192, 'maxTokens': 256}]}}}))
        (root / 'settings.json').write_text(json.dumps({'compaction': {
            'enabled': True, 'reserveTokens': 256, 'keepRecentTokens': 256}}))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            startup_window(binary, root, server)
            rollover(binary, root, server)
            sizing_cases(binary, root, server)
            failure_atomicity(binary, root, server)
            long_tool_turn(binary, root, server)
            overflow_cases(binary, root, server)
        finally:
            server.shutdown()
            thread.join()


if __name__ == '__main__':
    main()
