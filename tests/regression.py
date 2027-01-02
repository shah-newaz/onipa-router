"""Checks the gateway against small fake models. Usage: python3 regression.py <path to onipa>"""
import json,tempfile,subprocess,threading,time,urllib.request,urllib.error,hashlib,os,socket,signal,sys
U="http://127.0.0.1:19901"; bad=0
def req(path,d=None,raw=None,h={},base=U):
    r=urllib.request.Request(base+path,data=raw if raw is not None else (json.dumps(d).encode() if d is not None else None),headers={"Content-Type":"application/json",**h})
    try: x=urllib.request.urlopen(r,timeout=60); return x.status,x.read(),x.headers
    except urllib.error.HTTPError as e: return e.code,e.read(),e.headers
def say(t,**k): return json.loads(req("/v1/chat/completions",{"model":"onipa","messages":[{"role":"user","content":t}],**k})[1])["choices"][0]["message"]["content"].removesuffix("\n\n---\nProvider: local")
def ok(l,c,x=""):
    global bad; bad+=not c; print("ok " if c else "BAD",l,"" if c else x)
def up(p):
    try: socket.create_connection(("127.0.0.1",p),1).close(); return True
    except OSError: return False
HERE=os.path.dirname(os.path.abspath(__file__)); ONIPA=os.path.abspath(sys.argv[1]); HOME=tempfile.mkdtemp(prefix="onipa-test-"); FAKE=f"python3 {HERE}/fake_model.py"
json.dump({"host":"127.0.0.1","port":19901,"require_api_key":False,"cooldown_seconds":1,"start_timeout_seconds":20,"stop_grace_seconds":4,"agents":{},"models":[
    {"name":"m-a","command":f"{FAKE} m-a 19981 1","port":19981,"ready":"/ready","engine":"splash","text_only":True},
    {"name":"m-b","command":f"{FAKE} m-b 19981 1","port":19981,"ready":"/ready"},
    {"name":"m-slow","command":f"{FAKE} m-slow 19982 60","port":19982,"ready":"/ready"},
    {"name":"m-bad","command":"sh -c 'echo Missing file: x >&2; exit 1'","port":19985,"ready":"/ready"},
    {"name":"m-img","command":f"{FAKE} m-img 19983 1","port":19983,"ready":"/ready","cancel":"/cancel",
     "helpers":[{"name":"engine","command":f"{FAKE} engine 19984 0","port":19984,"ready":"/ready"}]}]},open(HOME+"/config.yml","w"))
def launch(): return subprocess.Popen([ONIPA,"serve"],env={**os.environ,"ONIPA_HOME":HOME},stdout=open(HOME+"/gw.log","a"),stderr=subprocess.STDOUT)
gw=launch(); time.sleep(1)
C="/v1/chat/completions"; M=lambda t,**k:{"model":"onipa","messages":[{"role":"user","content":t}],**k}
s,b,_=req(C,M("hi")); ok("nothing running -> 503",s==503 and b"No model is running" in b,b)
x=say("!models"); ok("!models",x.count("\n- ")==5 and "running" not in x,x)
x=say("!commands"); ok("!commands",x.count("\n- ")==14 and "!status" in x and "!system-status" in x and "!shutdown" in x and "!tunnel" in x and "!stop-tunnel" in x,x); print(x)
x=say("!model"); ok("status none",x=="Active model: none\nStatus: stopped",x)
x=say("!model zzz"); ok("unknown",x=="Unknown model zzz. Available models: m-a, m-b, m-slow, m-bad, m-img",x)
x=say("!shutdown"); ok("shutdown when idle","No inference server" in x,x)
x=say("!model m-a"); ok("switch",x=="Model switched to m-a!",x)
x=say("!model"); ok("status listening",x=="Active model: m-a\nStatus: listening",x)
x=say("!model m-a"); ok("already",x=="You are already using m-a",x)
s,b,h=req("/v1/models"); d=json.loads(b)["data"]; ok("models shows onipa + context",len(d)==1 and d[0]["id"]=="onipa" and d[0]["context_length"]==65536,b)
s,b,h=req(C,M("héllo 😀",temperature=0.1,tools=[{"x":[1,None]}]),h={"Authorization":"Bearer k"}); d=json.loads(b)
ok("forward: only model name changed",d["echo"]==M("héllo 😀",temperature=0.1,tools=[{"x":[1,None]}])|{"model":"m-a"} and not d["auth"] and d["host"]=="127.0.0.1:19981" and h.get_all("X-Up")==["a","b"],b)
s,b,_=req("/nope"); ok("404 relayed",s==404 and b=='{"nope": "/nope"}'.encode(),b)
t0=time.time(); r=urllib.request.urlopen(urllib.request.Request(U+C,data=json.dumps(M("x",stream=True)).encode(),headers={"Content-Type":"application/json"})); first=r.readline(); t1=time.time()-t0; rest=r.read(); t2=time.time()-t0
ok("stream is live and exact",t1<.4 and t2>.8 and first+rest=="".join(f"data: {i} é\n\n" for i in range(5)).encode(),(t1,t2,first+rest))
s,b,_=req("/images/x"); ok("binary exact",b==bytes(range(256))*4000)
blob=os.urandom(3_000_000); s,b,_=req("/v1/images/edits",raw=blob,h={"Content-Type":"multipart/form-data; boundary=q"}); ok("multipart exact",json.loads(b)["sha"]==hashlib.sha256(blob).hexdigest())
o=subprocess.run(["curl","-s","-H","Transfer-Encoding: chunked","-H","Content-Type: application/json","-d",json.dumps(M("c")),U+C],capture_output=True).stdout; ok("chunked upload",json.loads(o)["echo"]["model"]=="m-a",o)
# status + error log
import re
x=say("!status"); ok("!status",re.fullmatch(r"Status: listening\nActive model: m-a\nCPU usage: \d+%\nGPU usage: (\d+%|unavailable)\nMemory usage: \d+%\nCPU temperature: (\d+ °C|unavailable)\nGPU temperature: (\d+ °C|unavailable)",x),x); print(x)
S="zebra quantum pickle éclair"
s,b,_=req(C,M(S,boom=1)); ok("upstream error reaches client intact",s==400 and "éclair" in json.loads(b)["error"]["message"],b)
try: req(C,M(S,die=1)); ok("cut reply looks cut",False)
except Exception as e: ok("cut reply looks cut",type(e).__name__=="IncompleteRead",e)
s,b,_=req(C,raw=(S+"{{{").encode()); s,b,_=req("/v1/images/generations",{"prompt":"!stop"})
k=socket.create_connection(("127.0.0.1",19901)); k.sendall(b"POST "+C.encode()+b" HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"+S.encode()+b"\r\n"); b=k.recv(4000); k.close(); ok("garbage body -> 400",b" 400 " in b and b"zebra" not in b,b)
# stop
x=say("!stop"); ok("stop when idle",x=="No task is running on m-a.",x)
for label,k in (("waiting",{"slow":1}),("streaming",{"stream":True,"n":60})):
    before=int(req("/cut",base="http://127.0.0.1:19981")[1]); out=[]
    def go():
        try: out.append(req(C,M("x",**k))[:2])
        except Exception as e: out.append(type(e).__name__)
    t=threading.Thread(target=go); t.start(); time.sleep(1); x=say("!model"); y=say("!status"); ok("!status lists task",re.match(r"Status: working \(1 running\)\n- /v1/chat/completions, \d+ s\nActive model: m-a\nCPU",y),y); ok("status working",x=="Active model: m-a\nStatus: working (1 running)",x); x=say("!stop"); t.join(5); time.sleep(.6)
    ok(f"stop while {label}: {out}",x=="Stopped the running task on m-a." and int(req("/cut",base="http://127.0.0.1:19981")[1])==before+1,(x,out))
before=int(req("/cut",base="http://127.0.0.1:19981")[1]); subprocess.run(["curl","-s","-m","1","-H","Content-Type: application/json","-d",json.dumps(M("x",slow=1)),U+C]); time.sleep(.8); ok("client hang-up reaches model",int(req("/cut",base="http://127.0.0.1:19981")[1])==before+1)
# api shapes
B=[{"type":"text","text":"<reminder>ctx</reminder>"},{"type":"text","text":" !stop "}]
d=json.loads(req("/v1/messages?beta=true",{"model":"onipa","messages":[{"role":"user","content":B}]})[1]); ok("anthropic",d["content"][0]["text"].startswith("No task"),d)
d=json.loads(req("/v1/responses",{"model":"onipa","input":[{"role":"user","content":[{"type":"input_text","text":"!stop"}]}]})[1]); ok("responses",d["output"][0]["content"][0]["text"].startswith("No task"),d)
for p,q,want in ((C,M("!stop",stream=True),b"data: [DONE]"),("/v1/messages",M("!stop",stream=True),b"message_stop"),("/v1/responses",{"input":"!stop","stream":True},b"response.completed"),("/v1/completions",{"prompt":"!stop","stream":True},b"[DONE]")):
    s,b,_=req(p,q); ok("stream "+p,want in b and b"No task" in b,b)
s,b,_=req("/v1/images/generations",{"prompt":"!stop"}); ok("image prompt command refused",s==400,b)
H=[{"role":"user","content":"real one"},{"role":"assistant","content":"yes"},{"role":"user","content":"!model m-a"},{"role":"assistant","content":"Model switched to m-a!"},{"role":"user","content":B},{"role":"assistant","content":"No task"},{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:x"}}]},{"role":"assistant","content":"ok"},{"role":"user","content":[{"type":"text","text":"go"},{"type":"image_url","image_url":{"url":"data:y"}}]}]
d=json.loads(req(C,{"model":"onipa","messages":H})[1])["echo"]["messages"]; ok("commands and replies stripped",[m["role"] for m in d]==["user","assistant","user","user","assistant","user"] and "!" not in json.dumps(d) and "switched" not in json.dumps(d) and d[2]["content"]==B[:1],d)
ok("old image hidden, new one kept",d[3]["content"]==[{"type":"text","text":"[image]"}] and d[5]["content"]==H[-1]["content"],d)
d=json.loads(req("/v1/responses",{"input":[{"role":"user","content":"a"},{"type":"image_generation_call","result":"x"},{"type":"function_call","call_id":"1","name":"f","arguments":"{}"},{"role":"user","content":"!stop"},{"role":"assistant","content":"No"},{"role":"user","content":"b"}],"tools":[{"type":"image_generation"},{"type":"function","name":"f"}],"tool_choice":{"type":"image_generation"},"model":"onipa"})[1])["echo"]
ok("splash items and tools",[i.get("type",i.get("content")) for i in d["input"]]==["a","function_call","b"] and d["tools"]==[{"type":"function","name":"f"}] and "tool_choice" not in d,d)
q=json.loads(req("/v1/responses",{"model":"onipa","input":"!stop","previous_response_id":"resp_real"})[1])["id"]; b=req("/v1/responses",{"input":"!stop","stream":True,"previous_response_id":q})[1].decode(); q2=re.search(r'"id":"(resp_\w+)"',b)[1]
d=json.loads(req("/v1/responses",{"model":"onipa","input":"x","previous_response_id":q2})[1])["echo"]; ok("previous_response_id skips commands",d["previous_response_id"]=="resp_real",d)
q=json.loads(req("/v1/responses",{"model":"onipa","input":"!stop"})[1])["id"]; d=json.loads(req("/v1/responses",{"model":"onipa","input":"x","previous_response_id":q})[1])["echo"]; ok("first message after a command","previous_response_id" not in d,d)
ok("count_tokens of only a command",json.loads(req("/v1/messages/count_tokens",M("!stop"))[1])=={"input_tokens":0})
req("/v1/zebra/quantum pickle".replace(" ","%20")); say("!model zebraquantum")
for t in ("please !stop","!stop now","say !models"): ok("not a command: "+t,"echo" in json.loads(req(C,M(t))[1]))
# switching
x=say("!model m-b"); ok("switch on shared port",x=="Model switched to m-b!" and b"m-b" in req("/v1/models",base="http://127.0.0.1:19981")[1],x)
x=say("!model m-img"); ok("switch to image pair",x=="Model switched to m-img!" and up(19984) and not up(19981),x)
x=say("!model m-bad"); ok("failed start explains",x.startswith("Could not start m-bad") and "Missing file" in x and not up(19983) and not up(19984),x)
x=say("!model"); ok("status failed start",x.startswith("Active model: m-bad\nStatus: error (could not start") and "Missing file" in x,x)
out=[]; t=threading.Thread(target=lambda:out.append(say("!model m-slow"))); t.start(); time.sleep(2.5)
x=say("!model"); ok("status loading",x.startswith("Active model: m-slow\nStatus: loading ("),x)
x=say("!model m-a"); ok("busy",x.startswith("Busy switching"),x); s,b,_=req(C,M("hi")); ok("503 while switching",s==503,b)
x=say("!shutdown"); t.join(10); ok("shutdown cancels a start","cancelled" in out[0] and not up(19982),(x,out))
# adopt hand-started server
p=subprocess.Popen([*FAKE.split(),"m-b","19981","1"],start_new_session=True); time.sleep(1.5)
x=say("!models"); ok("adopts hand-started","m-b (running)" in x,x); x=say("!shutdown"); ok("stops hand-started",not up(19981) and "shut down" in x,x); p.wait()
say("!model m-a"); subprocess.run(["pkill","-9","-f","fake_model.py m-a "]); time.sleep(1); x=say("!model"); ok("status crash","m-a\nStatus: error (stopped unexpectedly" in x,x)
say("!model m-img"); gw.kill(); gw.wait(); gw=launch(); time.sleep(1); x=say("!models"); ok("restart adopts model","m-img (running)" in x,x); x=say("!model"); ok("status clears after recovery",x.endswith("listening"),x); gw.send_signal(signal.SIGINT); gw.wait(15); ok("Ctrl+C stops owned model",not up(19983) and not up(19984))
L=open(""+HOME+"/logs/errors.log").read(); ok("log has events",all(w in L for w in ("request_failed","reply_cut_off","start_failed","code 77")),L)
ok("log has no prompt",not re.search("zebra|quantum|pickle|clair|héllo",L),L); print(L)
O=open(HOME+"/gw.log").read(); ok("console has no prompt",not re.search("zebra|quantum|pickle|clair|héllo|real one|please|secret",O),re.findall(".*(?:zebra|quantum|pickle|clair|please|real one).*",O)[:3]); print("FAILURES",bad); sys.exit(bad>0)
