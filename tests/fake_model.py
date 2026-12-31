import sys,json,time,hashlib
from http.server import *
name,port,ready=sys.argv[1],int(sys.argv[2]),time.time()+float(sys.argv[3])
CUT=[0]; LAST={}
class H(BaseHTTPRequestHandler):
    protocol_version="HTTP/1.1"
    def log_message(s,*a): pass
    def j(s,c,d,raw=None):
        b=raw if raw is not None else json.dumps(d).encode(); s.send_response(c); s.send_header("Content-Length",str(len(b))); s.send_header("X-Up","a"); s.send_header("X-Up","b"); s.end_headers(); s.wfile.write(b)
    def do_GET(s):
        if s.path=="/ready": return s.j(200 if time.time()>ready else 503,{})
        if s.path=="/v1/models": return s.j(200,{"data":[{"id":name,"context_length":65536}]})
        if s.path=="/cut": return s.j(200,CUT[0])
        if s.path.startswith("/images/"): return s.j(200,None,bytes(range(256))*4000)
        s.j(404,{"nope":s.path})
    def do_POST(s):
        b=s.rfile.read(int(s.headers["Content-Length"]))
        if s.path=="/cancel": return s.j(200,{"cancelled":1 if LAST.get("busy") else 0})
        if "multipart" in s.headers["Content-Type"]: return s.j(200,{"sha":hashlib.sha256(b).hexdigest(),"n":len(b),"ct":s.headers["Content-Type"]})
        d=json.loads(b)
        if d.get("model")!=name: return s.j(404,{"error":"model not found "+str(d.get("model"))})
        if d.get("boom"): return s.j(400,{"error":{"message":"template failed at: "+d["messages"][-1]["content"]+" (code 77)"}})
        if d.get("die"): s.wfile.write(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nabc"); s.close_connection=True; return
        if d.get("slow"):
            try:
                s.connection.settimeout(.1)
                for i in range(200):
                    try:
                        if s.connection.recv(1)==b"": raise BrokenPipeError
                    except TimeoutError: pass
            except OSError: CUT[0]+=1; s.close_connection=True; return
        if d.get("stream"):
            s.send_response(200); s.send_header("Content-Type","text/event-stream"); s.send_header("Transfer-Encoding","chunked"); s.end_headers()
            try:
                for i in range(d.get("n",5)):
                    p=("data: %d é\n\n"%i).encode(); s.wfile.write(b"%x\r\n%s\r\n"%(len(p),p)); time.sleep(.2)
                s.wfile.write(b"0\r\n\r\n")
            except OSError: CUT[0]+=1; s.close_connection=True
            return
        s.j(200,{"echo":d,"host":s.headers["Host"],"auth":s.headers["Authorization"]})
ThreadingHTTPServer(("127.0.0.1",port),H).serve_forever()
