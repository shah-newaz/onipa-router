"""Checks --home with fake agents that report the home they were given. Usage: python3 homes.py <path to onipa>"""
import json, os, signal, subprocess, sys, tempfile, time, urllib.request

ONIPA, HOME, PORT, bad = os.path.abspath(sys.argv[1]), os.path.realpath(tempfile.mkdtemp(prefix="onipa-test-")), 19931, 0
AGENT = f"{HOME}/agent"
with open(AGENT, "w") as file:
    file.write("""#!/bin/sh
case "$*" in
  "agents --json") echo "[]" ;;
  *models) printf 'fake\\t[%s]\\n' "$*" ;;
  *) echo "claude=[$CLAUDE_CONFIG_DIR] hermes=[$HERMES_HOME]" ;;
esac
""")
os.chmod(AGENT, 0o755)
ids = {"one": "11111111-1111-4111-8111-111111111111", "two two": "22222222-2222-4222-8222-222222222222"}
for name, id in ids.items():
    os.makedirs(f"{HOME}/{name}/projects/x")
    open(f"{HOME}/{name}/projects/x/{id}.jsonl", "w").close()
json.dump({"host": "127.0.0.1", "port": PORT, "require_api_key": False, "models": [], "agents": {
    "claude": {"command": AGENT, "home": f"{HOME}/one"}, "hermes": {"command": AGENT}, "agy": {"command": AGENT}}},
    open(f"{HOME}/config.yml", "w"))


def launch():
    env = {**os.environ, "ONIPA_HOME": HOME, "HERMES_HOME": "/inherited"}
    started = subprocess.Popen([ONIPA, "serve"], env=env, stdout=open(f"{HOME}/gw.log", "a"), stderr=subprocess.STDOUT)
    time.sleep(1)
    return started


def say(text):
    body = json.dumps({"model": "onipa", "messages": [{"role": "user", "content": text}]}).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{PORT}/v1/chat/completions", body, {"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(request, timeout=60))["choices"][0]["message"]["content"]


def ok(label, passed, shown=""):
    global bad
    bad += not passed
    print("ok " if passed else "BAD", label, "" if passed else shown)


gateway = launch()
x = say("!provider claude"); ok("home from config is not repeated", "Provider: claude ·" in x, x)
x = say("!sessions"); ok("sessions of the home from config", "11111111" in x and "22222222" not in x, x)
x = say(f"!provider claude —home “{HOME}/two two/”"); ok("home chosen in the chat", f"Provider: claude ({HOME}/two two) ·" in x, x)
x = say("!sessions"); ok("sessions of the chosen home", "22222222" in x and "11111111" not in x, x)
gateway.kill(); gateway.wait(); gateway = launch()
x = say("!provider"); ok("kept after a restart", f"- `claude` ({HOME}/two two) (active)" in x, x)
x = say("!sessions"); ok("sessions after a restart", "22222222" in x, x)
x = say(f"!provider claude --home {HOME}/nope"); ok("missing home explained", "does not exist" in x and "two two" in x, x)
x = say("!provider claude --home"); ok("missing value explained", "needs a folder" in x, x)
x = say("!provider claude --home one"); ok("relative path explained", "whole path" in x, x)
x = say(f"!start {HOME}/nope --home {HOME}/one"); ok("failed start keeps the home", "does not exist" in x and "two two)" in x, x)
x = say(f"!provider claude --home={HOME}/one"); ok("home from config, given again", "Provider: claude ·" in x, x)
x = say(f"!provider hermes --home {HOME}/one"); x = say("!usage"); ok("hermes gets its home", f"hermes=[{HOME}/one]" in x, x)
x = say("!provider hermes"); x = say("!usage"); ok("hermes default", "hermes=[]" in x, x)
x = say(f"!provider agy --home {HOME}/one"); x = say("!models"); ok("agy gets its home", f"[--gemini_dir={HOME}/one models]" in x, x)
x = say(f"!provider agy --home {HOME}/one/antigravity-cli"); ok("agy inner folder means the same home", "Provider: agy" in x, x)
x = say("!provider agy"); x = say("!models"); ok("agy default", "[models]" in x, x)
x = say(f"!provider local --home {HOME}/one"); ok("local has no home", "only for agents" in x, x)
say("!provider local")
gateway.send_signal(signal.SIGINT); gateway.wait(15)
ok("folders stay out of the log", HOME + "/one" not in open(f"{HOME}/gw.log").read())
print("FAILURES", bad)
sys.exit(bad > 0)
