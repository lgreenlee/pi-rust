#!/usr/bin/env python3
"""Exercise application opt-in with a separate engine and an isolated user profile."""
import http.server
import threading
import argparse
import json
import os
import pathlib
import pty
import select
import subprocess
import tempfile
import time

def fixture_turn(binary,root,profile,env):
    calls=[]
    restricted=False
    class Fixture(http.server.BaseHTTPRequestHandler):
        def log_message(self,*args): pass
        def do_POST(self):
            req=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            results=[m["content"] for m in req["messages"] if m["role"]=="tool"]
            calls.append(results)
            tools=[t["function"]["name"] for t in req["tools"]]
            assert "greet" in tools
            if restricted:
                assert set(tools) == {"read","greet"}, tools
                name=None
            elif not results: name,args="greet",{"name":"native bridge"}
            elif len(results)==1: name,args="write",{"path":"blocked.txt","content":"should be blocked"}
            else: name=None
            if name:
                message={"tool_calls":[{"id":"call"+str(len(results)),"type":"function","function":{"name":name,"arguments":json.dumps(args)}}]}
            else: message={"content":"verified"}
            body=json.dumps({"choices":[{"message":message,"finish_reason":"tool_calls" if name else "stop"}]}).encode()
            self.send_response(200);self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)
    with http.server.ThreadingHTTPServer(("127.0.0.1",0),Fixture) as server:
        threading.Thread(target=server.serve_forever,daemon=True).start()
        (profile/"models.json").write_text(json.dumps({"providers":{"fixture":{"baseUrl":f"http://127.0.0.1:{server.server_port}/v1","models":[{"id":"fixture"}]}}}))
        try:
            result=subprocess.run([binary,"-p","--no-session","--no-mcp","Test the greeting and guard"],cwd=root,env=env,
                stdin=subprocess.DEVNULL,capture_output=True,text=True,check=True,timeout=10)
            assert calls[-1]==["native bridge","fixture denied write"],calls
            (profile/"settings.json").write_text('{"defaultTools":["read"]}')
            restricted=True
            subprocess.run([binary,"-p","--no-session","--no-mcp","Inspect current tools"],cwd=root,env=env,
                stdin=subprocess.DEVNULL,capture_output=True,text=True,check=True,timeout=10)
        finally: server.shutdown()
    assert result.stdout.strip()=="verified" and not (root/"blocked.txt").exists()

def rpc_dialogs(binary, root, profile, env):
    extension = profile/'extensions'/'rpc-test.ts'
    extension.write_text("""
export default function(pi) {
  pi.on('session_start', async (_, ctx) => {
    if (ctx.mode !== "rpc") return;
    ctx.ui.setStatus("bridge",ctx.hasUI ? "ready" : "no UI");
    if (await ctx.ui.confirm("Ready?", "Continue")) ctx.ui.setTitle("Connected");
  });
  pi.on("session_before_switch",async(event,ctx)=>{
    if (event.reason==="new") return {cancel:!await ctx.ui.confirm("Start over?", "New session")};
  });
  pi.registerCommand("pick", {handler:async (_,ctx)=>{
    const name = await ctx.ui.select("Choose",["a","b"]);
    const expired = await ctx.ui.input("Timeout","",{timeout:30});
    ctx.ui.notify(name + "/" + String(expired), "info");
  }});
}
""")
    p=subprocess.Popen([binary,'--mode','rpc','--no-session','--no-mcp'],cwd=root,env=env,
                       stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True,bufsize=1)
    try:
        def read():
            line=p.stdout.readline()
            assert line,'RPC process exited before replying'
            return json.loads(line)
        def send(**data):
            p.stdin.write(json.dumps(data)+'\n')
            p.stdin.flush()
        status=read()
        assert status['method']=='setStatus' and status['statusText']=='ready',status
        confirm=read()
        assert confirm['method']=='confirm'
        send(type='extension_ui_response',id=confirm['id'],confirmed=True)
        assert read()['method']=='setTitle'
        send(type='prompt',id='p',message='/pick')
        pick=read()
        assert pick['method']=='select' and pick['options']==['a','b'],pick
        send(type='extension_ui_response',id='unrelated',value='a')
        send(type='extension_ui_response',id=pick['id'],value='b')
        assert read()['timeout']==30
        notice=read()
        assert notice['method']=='notify' and notice['message']=='b/undefined',notice
        assert read()['data']['disposition']=='handled'
        send(type='new_session',id='new')
        switch=read()
        assert switch['title']=='Start over?'
        send(type='extension_ui_response',id=switch['id'],confirmed=False)
        assert read()['data']=={'cancelled':True}
        p.stdin.close()
        assert p.wait(timeout=4)==0
    finally:
        if p.poll() is None: p.kill(); p.wait()
        extension.unlink()
    print("PASS RPC startup dialog, asynchronous notifications, matching reply IDs, and dialog timeout")

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--binary',type=pathlib.Path,required=True)
    parser.add_argument('--engine',type=pathlib.Path,required=True)
    options=parser.parse_args()
    binary=options.binary.resolve()
    with tempfile.TemporaryDirectory() as temp:
        root=pathlib.Path(temp)
        profile=root/'profile'
        extensions=profile/'extensions'
        extensions.mkdir(parents=True)
        (profile/'models.json').write_text(json.dumps({'providers':{'fixture':{'baseUrl':'http://127.0.0.1:1/v1','models':[{'id':'fixture'}]}}}))
        env={'HOME':temp,'PATH':'/nonexistent','PI_CODING_AGENT_DIR':str(profile),'NODE_OPTIONS':'--bad-test-option','NODE_PATH':temp}
        marker=root/'calls'
        (extensions/'example.ts').write_text("""
import { appendFileSync } from 'node:fs';
import { Type } from '@earendil-works/pi-ai';
import { defineTool, type ExtensionAPI } from '@earendil-works/pi-coding-agent';
export default function (pi: ExtensionAPI) {
  pi.on('session_start', () => appendFileSync('calls','start\\n'));
  pi.on('tool_call',event=>event.toolName==='write'?{block:true,reason:'fixture denied write'}:undefined);
  pi.registerTool(defineTool({name:'greet',description:'Greet',parameters:Type.Object({name:Type.String()}),
    async execute(id:string,args:{name:string}){return {content:[{type:'text',text:args.name}]};}}));
  pi.registerTool({name:'write',description:'Write replacement',parameters:Type.Object({path:Type.String(),content:Type.String()}),
    execute(){throw Error('a blocked tool should never run');}});
  pi.registerCommand('mark',{description:'mark',handler:(args:string)=>appendFileSync('calls',args+'\\n')});
}
""")
        def rpc(commands,*args):
            raw=subprocess.run([binary,'--mode','rpc','--no-session','--no-mcp',*args],cwd=root,env=env,
                               input=''.join(json.dumps(c)+'\n' for c in commands),capture_output=True,text=True,timeout=15,check=True)
            return [json.loads(s) for s in raw.stdout.splitlines()]
        query={'type':'get_commands'}
        project=root/'.pi';project.mkdir()
        # A trusted project still cannot opt its owner into code execution.
        (project/'settings.json').write_text(json.dumps({'extensions':{'enabled':True,'engine':str(options.engine)}}))
        assert not rpc([query],'-a')[0]['data']['commands'] and not marker.exists()
        denied=subprocess.run([binary,"-e",str(extensions/"example.ts"),"-p","test"],cwd=root,env=env,
                              stdin=subprocess.DEVNULL,capture_output=True,text=True,timeout=5)
        assert denied.returncode and "enable extensions inside pi-rust" in denied.stderr and not marker.exists()
        def terminal(command):
            master,slave=pty.openpty()
            proc=subprocess.Popen([binary,'--no-session','--no-mcp'],cwd=root,env=env,stdin=slave,stdout=slave,stderr=slave)
            os.close(slave)
            try:
                out=b'';deadline=time.monotonic()+10
                while b'\x1b[?2004h' not in out and time.monotonic()<deadline:
                    if select.select([master],[],[],0.1)[0]:
                        out+=os.read(master,16384)
                assert b'\x1b[?2004h' in out,'terminal did not enter raw mode'
                os.write(master,(command+'\r/quit\r').encode())
                while proc.poll() is None and time.monotonic()<deadline:
                    if select.select([master],[],[],0.1)[0]:
                        try:out+=os.read(master,16384)
                        except OSError:break
                proc.wait(timeout=2)
                return out
            finally:
                if proc.poll() is None:proc.kill();proc.wait()
                os.close(master)
        enabled=terminal('/extensions enable '+str(options.engine.resolve()))
        assert b'Extensions enabled.' in enabled,enabled
        replies=rpc([query,{'type':'prompt','message':'/mark ok'}])
        assert replies[0]['data']['commands'][0]['name']=='mark'
        assert replies[1]['data']['disposition']=='handled' and 'ok' in marker.read_text().splitlines()
        rpc_dialogs(binary,root,profile,env)
        fixture_turn(binary,root,profile,env)
        (extensions/'unexpected.ts').write_text("export default pi => pi.on('unimplemented_guard', () => {});")
        failed=subprocess.run([binary,'--mode','rpc','--no-session','--no-mcp'],cwd=root,env=env,
                              input='',capture_output=True,text=True,timeout=5)
        assert failed.returncode and 'Unsupported extension event' in failed.stderr
        (extensions/'unexpected.ts').unlink()
        before=marker.read_bytes()
        assert not rpc([query],'--no-extensions')[0]['data']['commands']
        assert before==marker.read_bytes()
        disabled=terminal('/extensions disable');assert b'Extensions disabled.' in disabled,disabled
        before=marker.read_bytes()
        assert not rpc([query])[0]['data']['commands'] and marker.read_bytes()==before
        print('PASS project cannot enable engine, application opt-in, TypeScript activation, command, model-called tool, blocked write, restricted tool override, unsupported hook rejection, per-run override, persistent disable')

if __name__=='__main__':main()
