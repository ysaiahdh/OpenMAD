#!/usr/bin/env bash
# Smoke test lot 2b-2 (curl.exe, ASCII pur). Sans clavier : routes device -> 400/503.
PORT=9127
BASE="http://127.0.0.1:$PORT"
./target/release/openmad-rs.exe hud --port $PORT --no-browser > /tmp/hud2b2.log 2>&1 &
sleep 2

g() { printf 'GET %s -> ' "$1"; curl -s -w ' [%{http_code}]\n' "$BASE$1" | head -c 200; echo; }
p() { printf 'POST %s %s -> ' "$1" "$2"; curl -s -w ' [%{http_code}]\n' -X POST -H 'Content-Type: application/json' --data-binary "$2" "$BASE$1" | head -c 200; echo; }

g /api/state
g /api/device
g /api/settings
g /api/led-gain
g /api/profiles
g '/api/profile?name=Default'
g '/api/profile?name=Inexistant'
g /api/rules
g /api/processes
g '/api/keymap-status?name=Default'
g /api/config
g /api/inconnu

p /api/actuation '{}'
p /api/actuation '{"mm":1.5,"row":0,"col":0}'
p /api/apply-profile '{"profile":"NexistePas"}'
p /api/profile/create '{"name":"../evil"}'
p /api/board/unlock '{"confirm":"WRONG"}'
p /api/calibrate '{"action":"start"}'
p /api/factory-reset '{}'
p /api/macro/set '{"index":0,"steps":[{"kind":"bogus"}]}'
p /api/keycode '{"layer":0}'

p /api/profile/create-blank '{"name":"SmokeTest 2b2","description":"smoke"}'
g '/api/profile?name=SmokeTest%202b2'
p /api/profile/edit '{"name":"SmokeTest 2b2","patch":{"description":"patche"},"apply":false}'
p /api/profile/duplicate '{"name":"SmokeTest 2b2","new_name":"SmokeTest dup"}'
p /api/profile/rename '{"name":"SmokeTest dup","new_name":"SmokeTest renomme"}'
p /api/rules/save '{"default_profile":"SmokeTest renomme","rules":[{"profile":"SmokeTest renomme","exe":"game.exe"}]}'
g /api/rules
p /api/profile/default '{"name":"SmokeTest renomme"}'
p /api/settings/save '{"check_updates":false}'
g /api/settings

p /api/led-gain '{"r":1.0,"g":0.5,"b":0.5}'
g /api/led-gain
p /api/led-gain '{"r":1.0,"g":0.23,"b":0.27}'

# Nettoyage : profils de test, switcher et regle settings restaures.
p /api/profile/delete '{"name":"SmokeTest renomme"}'
p /api/profile/delete '{"name":"SmokeTest 2b2"}'
p /api/rules/save '{"default_profile":"","rules":[]}'
p /api/settings/save '{"check_updates":true}'

p /api/shutdown '{}'
sleep 1
curl -s --max-time 2 "$BASE/api/version" >/dev/null 2>&1 && echo "ECHEC: processus vivant" || echo "OK: arret propre"