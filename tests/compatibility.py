#!/usr/bin/env python3
"""Drive the installed binaries through public CLI, session, RPC and terminal interfaces."""
import argparse
import base64
import hashlib
import http.server
import shutil
import json
import os
from pathlib import Path
import pty
import re
import select
import subprocess
import tempfile
import threading
import time

MODEL = 'test-local'
PROMPT = 'Exercise the deterministic file tool sequence.'
CALLS = [('write', {'path': 'example.txt', 'content': 'red\n'}),
         ('edit', {'path': 'example.txt', 'edits': [{'oldText': 'red', 'newText': 'blue'}]}),
         ('bash', {'command': 'printf "size="; wc -c < example.txt'}),
         ('read', {'path': 'example.txt'})]


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != '/v1/models':
            self.send_error(404)
            return
        body = json.dumps({'data': [{'id': MODEL}]}).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        assert self.path == '/v1/chat/completions'
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.captured.append(request)
        assert request['model'] == MODEL
        if request['messages'][0]['content'].startswith('You are a context summarization assistant'):
            body = json.dumps({'choices':[{'message':{'content':'Fixture summary'}, 'finish_reason':'stop'}]}).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        tools = [m for m in request['messages'] if m['role'] == 'tool']
        count = len(tools)
        deltas = [{'role': 'assistant'}]
        if count < len(CALLS):
            name, args = CALLS[count]
            deltas.append({'tool_calls': [{'index': 0, 'id': f'call_{count}', 'type': 'function',
                            'function': {'name': name, 'arguments': json.dumps(args)}}]})
            finish = 'tool_calls'
        else:
            deltas.extend([{'content': 'Tools '}, {'content': 'verified.'}])
            finish = 'stop'
        events = [({'index': 0, 'delta': d, 'finish_reason': None}) for d in deltas]
        events.append({'index': 0, 'delta': {}, 'finish_reason': finish})
        packets = [b'data: ' + json.dumps({'id': 'fixture', 'object': 'chat.completion.chunk',
                   'created': 42, 'model': MODEL, 'choices': [e]}).encode() + b'\n\n' for e in events]
        packets.append(b'data: [DONE]\n\n')
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        for packet in packets:
            self.wfile.write(f'{len(packet):x}\r\n'.encode() + packet + b'\r\n')
        self.wfile.write(b'0\r\n\r\n')


def run(binary, env, cwd, *args, stdin=''):
    result = subprocess.run([binary, *args], cwd=cwd, env=env, input=stdin,
                            text=True, capture_output=True, timeout=45)
    assert result.returncode == 0, (result.returncode, result.stderr, result.stdout[-2000:])
    return result.stdout


def check_turn(binary, env, work, server):
    server.captured.clear()
    session = work / 'session.jsonl'
    stream = run(binary, env, work, '--mode', 'json', '-p', '-na', '--no-mcp',
                 '--model', f'fixture/{MODEL}', '--session', str(session), PROMPT)
    events = [json.loads(line) for line in stream.splitlines()]
    names = [e['toolName'] for e in events if e.get('type') == 'tool_execution_start']
    assert names == [name for name, _ in CALLS], names
    assert (work / 'example.txt').read_text() == 'blue\n'
    assert len(server.captured) == 5, len(server.captured)
    tools = server.captured[0]['tools']
    assert [t['function']['name'] for t in tools][:4] == ['read', 'bash', 'edit', 'write']
    replies = [m['content'] for m in server.captured[-1]['messages'] if m['role'] == 'tool']
    assert any('size=5' in str(reply) for reply in replies), replies
    assert 'blue' in str(replies[-1])
    assert any(e['type'] == 'tool_execution_update' and e['toolName'] == 'bash' for e in events)
    assert any(e['type'] == 'agent_end' for e in events), [e['type'] for e in events]
    expected = json.loads((Path(__file__).parent/'fixtures/pi-1.5.2-turn.json').read_bytes())
    canonical = json.dumps(tools, sort_keys=True, separators=(',', ':')).encode()
    assert hashlib.sha256(canonical).hexdigest() == expected['schemasSha256']
    history = server.captured[-1]['messages'][1:]
    for message in history:
        for call in message.get('tool_calls', []):
            call['function']['arguments'] = json.loads(call['function']['arguments'])
    assert history == expected['lastRequestHistory'], (history, expected['lastRequestHistory'])
    assert [e['type'] for e in events if e['type'] != 'tool_execution_update'] == expected['eventsWithoutToolProgress']
    records = [json.loads(line) for line in session.read_text().splitlines()]
    assert [r['type'] for r in records] == expected['sessionRecordTypes']
    # Session opened by the normal resume path; previous tool results still reach the model.
    assert run(binary, env, work, '-p', '-na', '--session', str(session), 'Repeat the outcome.').strip() == 'Tools verified.'
    assert any(m['role'] == 'tool' for m in server.captured[-1]['messages'])
    export = work/'session.html'
    run(binary, env, work, '--export', str(session), str(export))
    block = re.search(r'<script id="session-data"[^>]*>([^<]+)</script>', export.read_text())
    assert block and b'Tools verified.' in base64.b64decode(block[1], validate=True)
    export.unlink()

def compact_and_fork(binary, env, work):
    path = work/'session.jsonl'
    entries = list(map(json.loads, path.read_text().splitlines()))
    selected = next(e['id'] for e in reversed(entries) if e.get('message', {}).get('role') == 'user')
    commands = [{'type':'fork','entryId':selected}, {'type':'get_state'}, {'type':'compact'}, {'type':'get_messages'}]
    replies = [json.loads(line) for line in run(binary, env, work, '--mode', 'rpc', '--session', str(path),
             '--session-dir', str(work/'forks'), '-na', '--no-mcp', stdin=''.join(json.dumps(c)+'\n' for c in commands)).splitlines()]
    assert all(r['success'] for r in replies), replies
    branch = Path(replies[1]['data']['sessionFile'])
    assert branch != path and json.loads(branch.read_text().splitlines()[0])['parentSession'] == str(path)
    assert replies[2]['data']['summary'] == 'Fixture summary'
    assert 'Fixture summary' in str(replies[3]['data']['messages'][0])
    assert list(map(json.loads,path.read_text().splitlines())) == entries

def rpc(binary, env, work):
    commands = [{'id':'models','type':'get_available_models'}, {'id':'state','type':'get_state'},
                {'id':'cloud','type':'set_model','provider':'anthropic','modelId':'cloud-fixture'}]
    output = run(binary, env, work, '--mode', 'rpc', '--no-session', '-na', '--no-mcp',
                 stdin=''.join(json.dumps(c)+'\n' for c in commands))
    replies = {r.get('id'):r for r in map(json.loads, output.splitlines())}
    assert replies['state']['success'] and not replies['cloud']['success'], replies
    models = replies['models']['data']['models']
    assert [m['id'] for m in models] == [MODEL], models


def interactive(binary, env, work):
    master, slave = pty.openpty()
    import fcntl, struct, termios
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 35, 110, 0, 0))
    proc = subprocess.Popen([binary, '-na', '--no-session', '--no-mcp', '--tui-mode', 'regular'],
                            stdin=slave, stdout=slave, stderr=slave, cwd=work,
                            env=dict(env, TERM='xterm-256color'), start_new_session=True)
    os.close(slave)
    try:
        end = time.monotonic() + 15
        buf = b''
        while time.monotonic() < end and select.select([master], [], [], 0.5)[0]:
            buf += os.read(master, 65536)
            if MODEL.encode() in buf:
                break
        if MODEL.encode() not in buf:
            while time.monotonic() < end and MODEL.encode() not in buf:
                if select.select([master], [], [], 0.5)[0]:
                    buf += os.read(master, 65536)
        assert MODEL.encode() in buf, buf[-2000:]
        os.write(master, b'\x04')
        proc.wait(timeout=8)
    finally:
        proc.terminate()
        proc.wait(timeout=5)
        os.close(master)


def main():
    args = argparse.ArgumentParser()
    args.add_argument('--binary', type=Path, required=True)
    opts = args.parse_args()
    binary = opts.binary.resolve()
    with tempfile.TemporaryDirectory() as temp, http.server.ThreadingHTTPServer(('127.0.0.1',0), Fixture) as server:
        server.captured = []
        threading.Thread(target=server.serve_forever,daemon=True).start()
        work, agent = Path(temp)/'work', Path(temp)/'agent'
        work.mkdir(); agent.mkdir()
        url = f'http://127.0.0.1:{server.server_port}/v1'
        profiles = {'fixture': {'baseUrl':url,'api':'openai-completions','apiKey':'local','models':[{'id':MODEL}]}}
        (agent/'models.json').write_text(json.dumps({'providers':profiles}))
        (agent/'settings.json').write_text(json.dumps({'defaultProvider':'fixture','defaultModel':MODEL,'lastChangelogVersion':'1.5.2'}))
        bindir = Path(temp)/'bin'
        bindir.mkdir()
        (bindir/'wc').symlink_to('/usr/bin/wc')
        binary = Path(shutil.copy(binary, bindir/'pi-rust'))
        env = {'PATH':str(bindir), 'HOME':temp, 'PI_CODING_AGENT_DIR':str(agent),
               'PI_OFFLINE':'1','PI_TELEMETRY':'0','LANG':'C.UTF-8'}
        try:
            check_turn(binary, env, work, server)
            print('PASS model messages, tool schemas, four tool results, JSON event order, JSONL records, print and resume', flush=True)
            profiles['outside']={'baseUrl':'https://example.invalid/v1','api':'openai-completions','apiKey':'unused','models':[{'id':'cloud-fixture'}]}
            (agent/'models.json').write_text(json.dumps({'providers':profiles}))
            compact_and_fork(binary, env, work)
            print('PASS independent fork and local compaction of a saved session', flush=True)
            rpc(binary, env, work)
            print('PASS RPC model selection, state, and rejection of remote models', flush=True)
            isolated = dict(env, HTTP_PROXY='http://127.0.0.1:1', http_proxy='http://127.0.0.1:1', NO_PROXY='', no_proxy='')
            assert run(binary, isolated, work, '-na', '-p', '--no-session', 'Use the tools.').strip() == 'Tools verified.'
            print('PASS standalone executable with isolated PATH and inherited HTTP proxies', flush=True)
            interactive(binary, env, work)
            print('PASS interactive terminal startup and Ctrl-D exit', flush=True)
        finally:
            server.shutdown()


if __name__ == '__main__':
    main()
