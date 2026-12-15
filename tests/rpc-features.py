#!/usr/bin/env python3
"""Drive the previously missing RPC operations against the installed binary."""
import argparse,json,os,pathlib,subprocess,tempfile
def main():
    parser=argparse.ArgumentParser();parser.add_argument('--binary',type=pathlib.Path,required=True);args=parser.parse_args()
    binary=args.binary.resolve()
    with tempfile.TemporaryDirectory() as tmp:
        cwd=pathlib.Path(tmp)
        (cwd/'models.json').write_text(json.dumps({'providers':{'localtest':{'baseUrl':'http://127.0.0.1:1/v1','models':[{'id':'a','reasoning':True},{'id':'b','reasoning':True}]}}}))
        proc=subprocess.Popen([binary,'--mode','rpc','--no-session','--no-mcp'],cwd=cwd,
            env={'HOME':tmp,'PI_CODING_AGENT_DIR':tmp,'PATH':'/nonexistent'},stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True,bufsize=1)
        events=[]
        def send(kind,**fields):
            proc.stdin.write(json.dumps(dict(fields,type=kind,id=kind))+'\n');proc.stdin.flush()
        def reply(kind):
            for line in proc.stdout:
                v=json.loads(line)
                if v.get('type')=='response' and v['id']==kind:
                    assert v['success'],v
                    return v.get('data')
                events.append(v)
            raise AssertionError('unexpected EOF')
        def call(kind,**fields):send(kind,**fields);return reply(kind)
        try:
            assert call('get_state')['thinkingLevel']=='medium'
            assert call('cycle_model')['model']['id']=='b'
            assert call('get_available_thinking_levels')['levels']==['off','minimal','low','medium','high']
            assert call('cycle_thinking_level')['level']=='high'
            call('set_steering_mode',mode='all');call('set_follow_up_mode',mode='all')
            assert call('get_state')['steeringMode']=='all'
            for name in ('steer','follow_up'):assert call(name,message=name)['disposition']=='queued'
            assert call('get_state')['pendingMessageCount']==2
            assert call('clear_queue')=={'steering':['steer'],'followUp':['follow_up']}
            call('set_auto_retry',enabled=False);call('abort_retry')
            assert call('get_commands')=={'commands':[]}
            res=call('bash',command='printf native; exit 7',excludeFromContext=True)
            assert res['output']=='native' and res['exitCode']==7 and not res['cancelled'] and not res['truncated'],res
            assert any(v.get('type')=='bash_execution_update' and v['delta']=='native' for v in events)
            entries=call('get_entries');leaf=entries['leafId'];assert entries['entries'][-1]['message']['excludeFromContext']
            assert call('get_entries',since=leaf)['entries']==[]
            tree=call('get_tree');assert tree['tree'] and tree['leafId']==leaf
            assert call('get_session_stats')['totalMessages']==1
            send('bash',command='printf ready; exec /bin/sleep 30')
            assert json.loads(proc.stdout.readline())['delta']=='ready'
            send('abort_bash')
            records=[json.loads(proc.stdout.readline()),json.loads(proc.stdout.readline())]
            assert any(v.get('command')=='bash' and v['data']['cancelled'] for v in records),records
            print('PASS RPC cycling, queue controls, retry controls, discovery, shell execution, cancellation, session tree, incremental entries, and statistics')
        finally:
            proc.stdin.close();proc.wait(timeout=5)
if __name__=='__main__':main()
