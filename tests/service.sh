#!/bin/bash
# Checks start, stop, self-healing and (with "login") the login service, in its own ONIPA_HOME.
# Usage: service.sh <path to onipa> [login]
cd "$(dirname "$0")" || exit 1
O=$1; HERE=$PWD; export ONIPA_HOME; ONIPA_HOME=$(mktemp -d /tmp/onipa-svc.XXXXXX)
[ "$2" = login ] && PORT=19811 M=19814 || PORT=19821 M=19824
P=$ONIPA_HOME/service.pid; U=http://127.0.0.1:$PORT; BAD=0
cat > "$ONIPA_HOME/config.yml" <<Y
{host: 127.0.0.1, port: $PORT, require_api_key: false, cooldown_seconds: 1, stop_grace_seconds: 4, models: [
 {name: s-a$PORT, command: "python3 $HERE/fake_model.py s-a$PORT $M 1", port: $M, ready: /ready},
 {name: s-b$PORT, command: "python3 $HERE/fake_model.py s-b$PORT $M 1", port: $M, ready: /ready}]}
Y
say() { curl -s -m 30 $U/v1/chat/completions -d "{\"messages\":[{\"role\":\"user\",\"content\":\"$1\"}]}"; }
up() { for _ in $(seq 60); do curl -sf -m 1 $U/health >/dev/null && return; sleep .25; done; echo DOWN; }
ok() { if [[ $2 == *"$3"* ]]; then echo "ok  $1"; else echo "BAD $1: $2"; BAD=1; fi; }
left() { pgrep -fl "fake_model.py s-[ab]$PORT"; }
if [ "$2" = login ]; then
  ok "install service" "$($O --install-service 2>&1)" "is running in the background"
  up; ok "switch" "$(say "!model s-a$PORT")" "switched"
  read -r SP GP < "$P"; ok "service manager is the parent" "$(ps -o comm= -p "$(ps -o ppid= -p "$SP" | tr -d ' ')")" "d"
  kill -9 "$SP"; sleep 15; up; read -r SP2 _ < "$P"
  [ "$SP" != "$SP2" ] && ok "restarted by the system" x x || ok "restarted by the system" "$SP2" new
  ok "status" "$($O --status)" "Starts when you log in: yes"
  ok "stop" "$($O --stop)" "It starts again when you log in"; sleep 3
  ok "stays stopped" "$($O --status)" "onipa: stopped"
  ok "start through the system" "$($O --start 2>&1)" "is running in the background"
  ok "uninstall" "$($O --uninstall-service 2>&1)" "no longer starts"
  ok "gone" "$($O --status)" "Starts when you log in: no"
else
  ok "start" "$($O --start)" "is running in the background"; ok "start twice" "$($O start)" "already running"
  ok "switch" "$(say "!model s-a$PORT")" "switched"
  read -r SP GP < "$P"; kill -9 "$GP"; sleep .5; up; read -r SP2 GP2 < "$P"
  [ "$SP" = "$SP2" ] && [ "$GP" != "$GP2" ] && ok "same supervisor, new gateway" x x || ok "same supervisor, new gateway" "$SP2 $GP2" "$SP"
  ok "model adopted after a crash" "$(say '!model')" "listening"
  kill -9 "$GP2"; sleep .5; up; ok "switch from adopted model" "$(say "!model s-b$PORT")" "switched"
  ok "old model stopped" "$(left | wc -l | tr -d ' ')" 1
  ok "stop" "$($O --stop)" "onipa is stopped"; ok "stop twice" "$($O --stop)" "not running"
  ok "nothing left" "none$(left)." "none."
  $O --start >/dev/null; read -r SP GP < "$P"; kill -9 "$SP"; sleep .3; up
  ok "supervisor killed, still running" "$($O --start)" "already running"; ok "stop without supervisor" "$($O --stop)" "stopped"
  python3 fake_model.py other $PORT 0 2>/dev/null & F=$!; sleep .7
  ok "port taken" "$($O --start 2>&1)" "in use"; kill $F
  cp "$ONIPA_HOME/config.yml" "$ONIPA_HOME/good"; echo "modles: x" > "$ONIPA_HOME/config.yml"
  ok "broken config is explained" "$($O --start 2>&1)" "unknown field"
  cp "$ONIPA_HOME/good" "$ONIPA_HOME/config.yml"; ok "restart" "$($O --restart 2>&1)" "is running"; $O --stop >/dev/null
  $O --key --set 'my own key 1' 2>/dev/null; $O --key --set my-own-key-123456 >/dev/null
  ok "own key" "$($O --key)$(ls -l "$ONIPA_HOME/api_key" | cut -c1-10)" "my-own-key-123456-rw-------"
fi
echo "FAILURES $BAD"; exit $BAD
