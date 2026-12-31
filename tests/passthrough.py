"""Checks that effort, tool and thinking fields arrive unchanged. Usage: python3 passthrough.py <path to onipa>"""
import os,tempfile
import json,threading,urllib.request,subprocess,sys,time
from http.server import *
got=[]
class H(BaseHTTPRequestHandler):
    def log_message(s,*a): pass
    def out(s,b):
        b=json.dumps(b).encode(); s.send_response(200); s.send_header("Content-Type","application/json"); s.send_header("Content-Length",str(len(b))); s.end_headers(); s.wfile.write(b)
    def do_GET(s): s.out({"status":"ok","data":[{"id":"real"}]})
    def do_POST(s): got.append((json.loads(s.rfile.read(int(s.headers["Content-Length"]))),{k.lower():v for k,v in s.headers.items()})); s.out({"ok":1})
fn={"name":"read_url","description":"Read a page","parameters":{"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}}
chat={"model":"onipa","reasoning_effort":"low","chat_template_kwargs":{"enable_thinking":True},"tools":[{"type":"function","function":fn}],"tool_choice":"auto","parallel_tool_calls":False,"messages":[{"role":"user","content":"read x"},{"role":"assistant","content":None,"reasoning_content":"hm","tool_calls":[{"id":"c1","type":"function","function":{"name":"read_url","arguments":"{\"url\":\"x\"}"}}]},{"role":"tool","tool_call_id":"c1","content":"!status is a page"},{"role":"user","content":"sum"}]}
resp={"model":"onipa","reasoning":{"effort":"high","summary":"auto"},"tools":[{"type":"function",**fn,"strict":False}],"tool_choice":"auto","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"read x"}]},{"type":"reasoning","id":"r1","summary":[{"type":"summary_text","text":"hm"}],"content":[{"type":"reasoning_text","text":"hm"}],"encrypted_content":"abc"},{"type":"function_call","call_id":"c1","name":"read_url","arguments":"{}"},{"type":"function_call_output","call_id":"c1","output":"!status"}]}
msg={"model":"onipa","max_tokens":9,"thinking":{"type":"adaptive"},"output_config":{"effort":"medium"},"tools":[{"name":"read_url","description":"d","input_schema":fn["parameters"]}],"tool_choice":{"type":"auto"},"messages":[{"role":"user","content":"read x"},{"role":"assistant","content":[{"type":"thinking","thinking":"hm","signature":"s"},{"type":"tool_use","id":"t1","name":"read_url","input":{"url":"x"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"!status"}]}]}
bad=0
for i,(eng,to) in enumerate((("splash",True),("splash",False),("llama.cpp",True))):
    ep,gp=19700+i,19750+i
    s=ThreadingHTTPServer(("127.0.0.1",ep),H); threading.Thread(target=s.serve_forever,daemon=True).start()
    home=tempfile.mkdtemp(prefix="onipa-test-")
    json.dump({"host":"127.0.0.1","port":gp,"require_api_key":False,"agents":{},"models":[{"name":"m","command":"false","port":ep,"engine":eng,"text_only":to}]},open(home+"/config.yml","w"))
    p=subprocess.Popen([os.path.abspath(sys.argv[1]),"serve"],env={**os.environ,"ONIPA_HOME":home},stdout=subprocess.DEVNULL)
    for _ in range(60):
        try: urllib.request.urlopen(f"http://127.0.0.1:{gp}/health",timeout=2); break
        except OSError: time.sleep(.2)
    for path,d in (("chat/completions",chat),("responses",resp),("messages?beta=true",msg)):
        try:
            urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{gp}/v1/{path}",data=json.dumps(d).encode(),headers={"Content-Type":"application/json","Host":"192.168.0.46:9901","anthropic-beta":"effort-x","anthropic-version":"2023-06-01"}),timeout=20).read()
            r,h=got[-1]; diff=[k for k in set(d)|set(r) if d.get(k)!=r.get(k)]; ok=diff in([],["model"]) and h["host"]==f"127.0.0.1:{ep}" and any(k.lower()=="anthropic-beta" for k in h)
            print("ok " if ok else "BAD",eng,"text" if to else "vision",path,"changed:",{k:r.get(k) for k in diff})
        except Exception as e: ok=False; print("BAD",eng,path,e, getattr(e,"read",lambda:b"")()[:200])
        bad+=not ok
    p.terminate(); p.wait()
print("FAILURES",bad)

sys.exit(bad>0)
