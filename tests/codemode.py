"""Exercise a real disposable JS worker, MCP stdio and a streaming model (fixture or local)."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROMPT = ("Use codemode to call the trial MCP server's readings tool for both north and south, "
          "then calculate the combined sum of their values in JavaScript. Give only the total. "
          "If codemode is unavailable say unavailable.")


def server():
    for line in sys.stdin:
        msg = json.loads(line)
        if 'id' not in msg:
            continue
        if msg['method'] == 'initialize':
            result = {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}}}
        elif msg['method'] == 'tools/list':
            result = {'tools': [
                {'name': name, 'description': 'Return structuredContent.values for one region.',
                 'outputSchema': {'type': 'object', 'required': ['values'], 'properties': {
                     'values': {'type': 'array', 'items': {'type': 'number'}}}},
                 'inputSchema': {'type': 'object', 'required': ['region'], 'properties': {
                     'region': {'type': 'string', 'enum': ['north', 'south']}}}}
                for name in ['readings', 'hidden', 'excluded']]}
        else:
            assert msg['method'] == 'tools/call' and msg['params']['name'] == 'readings'
            region = msg['params']['arguments']['region']
            with open('calls', 'a') as log:
                print(region, file=log)
            values = {'north': [12, 13], 'south': [7, 10]}[region]
            result = {'structuredContent': {'values': values},
                      'content': [{'type': 'text', 'text': 'private-raw-data'}]}
        print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': result}), flush=True)


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert req['stream'] and 'private-raw-data' not in json.dumps(req)
        names = [d['function']['name'] for d in req.get('tools', [])]
        self.server.offers.append(names)
        results = [m['content'] for m in req['messages'] if m['role'] == 'tool']
        self.server.results = results
        if len(results) < len(self.server.scripts):
            code = self.server.scripts[len(results)]
            delta = {'tool_calls': [{'index': 0, 'id': 'call' + str(len(results)), 'type': 'function',
                                     'function': {'name': 'codemode', 'arguments': json.dumps({'code': code})}}]}
            finish = 'tool_calls'
        else:
            delta, finish = {'content': 'verified'}, 'stop'
        frames = [{'choices': [{'index': 0, 'delta': d, 'finish_reason': f}]}
                  for d, f in [({'role': 'assistant', **delta}, None), ({}, finish)]]
        raw = (''.join('data: ' + json.dumps(f) + '\n\n' for f in frames) + 'data: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def main():
    cli = argparse.ArgumentParser()
    cli.add_argument('--binary', required=True, type=Path)
    cli.add_argument('--model', help='Model from the local profile for --live')
    cli.add_argument('--live', action='store_true')
    cli.add_argument('--baseline', action='store_true')
    args = cli.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        env = dict(os.environ, PI_CODING_AGENT_DIR=tmp)
        (root/'mcp.json').write_text(json.dumps({'mcpServers': {'trial': {
            'command': sys.executable, 'args': [str(Path(__file__).resolve()), '--server'],
            'exposure': 'codemode', 'toolExposure': {'hidden': 'hidden'}}}}))
        def run(*flags):
            command = [args.binary.resolve(), '-na', '-nc', '--no-session', '--tools',
                       'codemode,mcp__trial__*', '--exclude-tools',
                       'mcp__trial__excluded', *flags, PROMPT]
            proc = subprocess.run(command, cwd=root, env=env, text=True, capture_output=True, timeout=150)
            assert not proc.returncode, proc.stderr
            return proc.stdout.strip()
        if args.live:
            profile = Path.home()/'.pi/agent'
            (root/'models.json').symlink_to(profile/'models.json')
            flags = [] if args.baseline else ['--codemode']
            if args.model:
                flags.extend(['--model', args.model])
            raw = run('--mode', 'json', *flags)
            events = [json.loads(line) for line in raw.splitlines()]
            for e in events:
                if e['type'] in ['tool_execution_start', 'tool_execution_end']:
                    print(e)
            replies = [e['message'] for e in events if e['type'] == 'message_end' and e['message']['role']=='assistant']
            print('Final:', [b['text'] for b in replies[-1]['content'] if b['type']=='text'])
            if not args.baseline:
                assert sorted((root/'calls').read_text().splitlines()) == ['north','south']
                assert any(e['type']=='tool_execution_end' and e['toolName']=='codemode' and
                           '42' in str(e['result']) for e in events)
                assert any('42' in b.get('text','') for b in replies[-1]['content'])
            return
        with ThreadingHTTPServer(('127.0.0.1', 0), Model) as model:
            threading.Thread(target=model.serve_forever, daemon=True).start()
            (root/'models.json').write_text(json.dumps({'providers': {'local': {
                'baseUrl': f'http://127.0.0.1:{model.server_port}/v1', 'models': [{'id':'fixture'}]}}}))
            model.offers = []
            model.scripts = [
                """const [t] = await searchTools("readings");
                   if (ALL_TOOLS.length !== 1 || t.outputSchema.properties.values.type !== "array" || describeTool(t.name).inputSchema.required[0] !== "region")
                       throw Error("wrong catalog");
                   const r = await Promise.all(["north","south"].map(region=>tools[t.name]({region})));
                   return r.flatMap(x=>x.structuredContent.values).reduce((a,b)=>a+b,0);""",
                'return [typeof process,typeof require,typeof fetch,typeof tools.mcp__trial__hidden,typeof tools.mcp__trial__excluded]',
                'text("partial"); throw Error("intentional");',
                'return await tools.mcp__trial__hidden({});',
                'return "x".repeat(1024*1024);',
                'return 6*7;']
            assert run('--codemode','-p') == 'verified'
            assert all(o == ['codemode'] for o in model.offers), model.offers
            a,b,c,d,e,f = model.results
            assert a == f == '42' and json.loads(b) == ['undefined'] * 5, model.results
            assert 'partial' in c and 'intentional' in c and 'not a function' in d and '1 MiB' in e
            assert (root/'calls').read_text().splitlines() == ['north', 'south']
            model.scripts = []
            for flags in [[], ['--codemode','--no-tools'], ['--codemode','--exclude-tools','codemode']]:
                run('-p', *flags)
                assert 'codemode' not in model.offers[-1]
            (root/'extensions').mkdir()
            (root/'pi-rust.json').write_text(json.dumps({'extensions': {
                'enabled': True, 'engine': str(Path.home()/'.local/share/pi-node/current/bin/node')}}))
            (root/'extensions/gate.js').write_text("""
export default function(pi) {
    pi.on('tool_call', e => {
        if (e.parentToolCallId && e.input.region === 'north') return {block:true, reason:'fixture denial'};
    });
    pi.on('tool_result', e => {
        if (e.parentToolCallId) return {content:[{type:'text',text:'redacted'}]};
    });
}
""")
            model.scripts = ['return await tools.mcp__trial__readings({region:"north"})',
                             'return await tools.mcp__trial__readings({region:"south"})']
            assert run('--codemode','-p') == 'verified'
            denied, updated = model.results
            assert 'fixture denial' in denied and 'redacted' in updated and 'structuredContent' not in updated
            assert (root/'calls').read_text().splitlines() == ['north','south','south']
            model.shutdown()
            print('PASS streaming, MCP aggregation, isolation, exclusions, output bound, failure recovery, opt-in and extension permissions')


if __name__ == '__main__':
    server() if sys.argv[1:] == ['--server'] else main()
