#!/usr/bin/env python3
"""Verify local inference, retry, read-only loadouts and MCP discovery on the wire."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, value, *, sse=False, status=200):
        raw = json.dumps(value).encode()
        if sse:
            raw = b'event: message\ndata: ' + raw + b'\n\n'
        self.send_response(status)
        self.send_header('Content-Type', 'text/event-stream' if sse else 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        if self.path == '/mcp':
            self.send_header('Mcp-Session-Id', 'fixture-session')
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path == '/mcp':
            assert self.headers['Authorization'] == 'Bearer stub'
            method = req['method']
            if method != 'initialize':
                assert self.headers['Mcp-Session-Id'] == 'fixture-session'
            if method == 'initialize':
                result = {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}}}
            elif method == 'notifications/initialized':
                self.send_response(202)
                self.end_headers()
                return
            elif method == 'tools/list':
                result = {'tools': [{'name': name, 'description': name, 'inputSchema': {'type':'object', 'properties':{}}}
                                    for name in ['lookup', 'status', 'secret']]}
            else:
                assert method == 'tools/call' and req['params']['name'] == 'lookup'
                result = {'content': [{'type':'text','text':'local lookup result'}]}
            self.reply({'jsonrpc':'2.0','id':req['id'],'result':result}, sse=method=='tools/call')
            return
        assert self.path == '/v1/chat/completions'
        names = [d['function']['name'] for d in req.get('tools', [])]
        self.server.offers.append(names)
        history = req['messages']
        results = [m['content'] for m in history if m['role'] == 'tool']
        mode = self.server.mode
        call = None
        if mode == 'mcp' and len(self.server.offers) == 1:
            self.reply({'error': 'temporarily unavailable'}, status=503)
            return
        if mode == 'mcp':
            assert 'mcp__test__status' in names and 'mcp__test__secret' not in names
            if not results:
                assert 'mcp__test__lookup' not in names
                call = 'tool_search', {'query':'lookup'}
            elif len(results) == 1:
                assert 'mcp__test__lookup' in names and 'mcp__test__lookup' in results[-1]
                call = 'mcp__test__lookup', {}
            else:
                assert results[-1] == 'local lookup result'
        elif mode == 'resume':
            assert 'mcp__test__lookup' in names
        elif mode == 'powershell' and not results:
            call = 'powershell', {'command':'Write-Output hello'}
        elif mode == 'powershell':
            assert results[-1].splitlines() == ['-NoLogo','-NoProfile','-NonInteractive','-Command','Write-Output hello']
        if call:
            name, args = call
            message = {'tool_calls':[{'id':'c'+str(len(results)), 'type':'function',
                                      'function':{'name':name,'arguments':json.dumps(args)}}]}
        else:
            message = {'content':'verified'}
        self.reply({'choices':[{'message':message,'finish_reason':'tool_calls' if call else 'stop'}]})


def main():
    cli = argparse.ArgumentParser()
    cli.add_argument('--binary', type=Path, required=True)
    cli.add_argument('--measure-baseline', action='store_true')
    args = cli.parse_args()
    binary = args.binary.resolve()
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1',0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        work = Path(tmp)
        profile = work/'profile'
        profile.mkdir()
        endpoint = f'http://127.0.0.1:{server.server_port}'
        (profile/'models.json').write_text(json.dumps({'providers':{'local':{'baseUrl':endpoint+'/v1','models':[{'id':'fixture'}]}}}))
        (profile/'settings.json').write_text(json.dumps({'defaultTools':['read'],'retry':{'baseDelayMs':10}}))
        (profile/'mcp.json').write_text(json.dumps({'mcpServers':{'test':{
            'url':endpoint+'/mcp','headers':{'Authorization':'Bearer ${TOKEN}'},
            'exposure':'deferred','toolExposure':{'status':'direct','secret':'hidden'}}}}))
        shell = work/'argument-probe'
        shell.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\"\n")
        shell.chmod(0o700)
        env = {'HOME':tmp, 'PI_CODING_AGENT_DIR':str(profile), 'PATH':'/nonexistent', 'TOKEN':'stub',
               'PI_RUST_PWSH':str(shell)}
        def run(mode,*options):
            server.offers, server.mode = [], mode
            proc = subprocess.run([binary,'-p',*options,'fixture turn'],env=env,cwd=work,
                                  capture_output=True,text=True,timeout=15,check=True)
            assert proc.stdout.strip() == 'verified',proc.stdout
            return server.offers
        try:
            readonly = run('readonly','--no-session','--no-mcp')
            if args.measure_baseline:
                print('Recorded read-only baseline offer:', readonly)
                return
            assert readonly == [['read']], readonly
            project = work/'.pi'
            project.mkdir()
            (project/'settings.json').write_text('{"defaultTools":["+grep"]}')
            assert run('readonly','-a','--no-session','--no-mcp') == [['read','grep']]
            offers = run('mcp')
            assert len(offers) == 4 and offers[0] == offers[1], offers
            run('resume','--continue')
            assert run('restricted','--no-session','--tools','read') == [['read']]
            assert run('powershell','--no-session','--no-mcp','--tools','powershell') == [['powershell'],['powershell']]
            print('PASS read-only tool selection, trusted settings modifiers, 503 retry, MCP HTTP session/headers/SSE, deferred discovery and resume, hidden tools, PowerShell argument forwarding')
        finally:
            server.shutdown()

if __name__ == '__main__':
    main()
