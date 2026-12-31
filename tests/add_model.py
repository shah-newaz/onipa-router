"""Adds a model by answering the questions in a terminal, then loads it. Usage: python3 add_model.py <path to onipa>"""
import json,os,pty,signal,subprocess,sys,tempfile,time,urllib.request
O=os.path.abspath(sys.argv[1]); HERE=os.path.dirname(os.path.abspath(__file__)); H=tempfile.mkdtemp(prefix="onipa-test-"); C=H+"/config.yml"; env={**os.environ,"ONIPA_HOME":H}; bad=0
def ok(l,c,x=""):
    global bad; bad+=not c; print("ok " if c else "BAD",l,"" if c else x)
def talk(steps):
    """Wait for each prompt and answer it. None means Ctrl+C."""
    pid,fd=pty.fork()
    if pid==0: signal.signal(signal.SIGINT,signal.SIG_DFL); os.execve(O,[O,"--add-local-model"],env)
    out=b""; at=0
    def more():
        nonlocal out
        try: d=os.read(fd,4096)
        except OSError: d=b""
        out+=d; return d
    for prompt,answer in steps:
        while prompt.encode() not in out[at:]:
            if not more(): ok("prompt "+prompt,False,out.decode()); break
        at=len(out); os.write(fd,b"\x03" if answer is None else answer.encode()+b"\n")
    while more(): pass
    return os.waitpid(pid,0)[1],out.decode()
fake=f"python3 {HERE}/fake_model.py"
code,out=talk([("on this computer?",""),("Command:",f"{fake} t-a 19971 1 | cat"),("sh -c","nope-server --x"),("anyway?",""),("Command:",f"{fake} t-a \\"),("","19971 1 --port 19971"),("Name:","qwen-omni"),("already one",""),("must not","t-a"),("[19971]","9901"),("already used",""),("[/health]","/ready"),("images?",""),("running first?","y"),("that program:",f"{fake} e 19972 0"),("[engine]",""),("listens on:","19971"),("already used","19972"),("[/health]","/ready"),("one more",""),("Add it?","")])
ok("local model added",code==0 and "Added t-a" in out,out); text=open(C).read()
ok("file kept private",os.stat(C).st_mode&0o777==0o600)
code,out=talk([("on this computer?","n"),("Address","http://x"),("Only the","192.0.2.7"),("Name:","far"),("listens on:","9901"),("[/health]",""),("images?","y"),("Add it?","")])
ok("remote model added",code==0 and "- name: far\n    host: 192.0.2.7\n    port: 9901\n" in open(C).read(),out)
now=open(C).read(); code,out=talk([("on this computer?","n"),("Address",None)]); code2,out2=talk([("on this computer?","n"),("Address",""),("Name:","zz"),("listens on:","7"),("[/health]",""),("images?",""),("Add it?","n")])
ok("cancelling changes nothing",code and code2 and "Nothing was changed" in out2 and open(C).read()==now,out+out2)
r=subprocess.run([O,"--add-local-model"],env=env,stdin=subprocess.DEVNULL,capture_output=True,text=True); ok("no terminal",r.returncode==1 and "Nothing was changed" in r.stderr,r)
s=open(C).read().replace("port: 9901\nrequire_api_key: true","port: 19970\nrequire_api_key: false").replace("host: 0.0.0.0  ","host: 127.0.0.1").replace("port: 998","port: 1996"); open(C,"w").write(s)  # not the ports of real models
g=subprocess.Popen([O,"serve"],env=env,stdout=subprocess.DEVNULL); time.sleep(1.5)
def say(t): return json.load(urllib.request.urlopen(urllib.request.Request("http://127.0.0.1:19970/v1/chat/completions",data=json.dumps({"messages":[{"role":"user","content":t}]}).encode()),timeout=60))["choices"][0]["message"]["content"]
try:
    x=say("!models"); ok("both are listed",all(n in x for n in ("- t-a","- far","- gemma-4-to")),x)
    x=say("!model t-a"); ok("added model loads","switched to t-a" in x,x)
finally: g.terminate(); g.wait(30)
print(text[text.index("- name: t-a")-20:text.index("# Coding agents")]); print("FAILURES",bad); sys.exit(bad>0)
