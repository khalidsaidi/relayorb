#!/bin/sh
# Verify a RelayOrb gateway config without spending anything.
#
# Starts a throwaway gateway from a copy of the config in which every app
# budget is 1 micro, with placeholder values for every key variable and a
# temporary ledger. That gateway cannot dispatch a request: the copy's budgets
# are below any reservation, and the provider keys are not real. Your own
# keys, ledger and running gateway are not touched.
#
# Usage: verify_gateway.sh [-r request.json]... CONFIG APP_KEY_ENV [ALIAS...]
#
#   CONFIG       path to relayorb.json
#   APP_KEY_ENV  the key_env of the app to check
#   ALIAS        route aliases GET /v1/models must list for that app
#   -r FILE      a chat completions request body the application will send;
#                it must be refused only for budget (402), which shows the
#                gateway accepts its fields. Repeatable.
#
# Needs sh, curl, grep, sed and the relayorb CLI (or RELAYORB_BIN).
# Exit status: 0 all checks passed, 1 a check failed, 2 usage or setup error.

requests=""
while getopts "r:" option; do
  case "$option" in
    r) requests="$requests
$OPTARG" ;;
    *) echo "usage: verify_gateway.sh [-r request.json]... CONFIG APP_KEY_ENV [ALIAS...]" >&2; exit 2 ;;
  esac
done
shift $((OPTIND - 1))
if [ "$#" -lt 2 ]; then
  echo "usage: verify_gateway.sh [-r request.json]... CONFIG APP_KEY_ENV [ALIAS...]" >&2
  exit 2
fi
config=$1
app_key_env=$2
shift 2

relayorb=${RELAYORB_BIN:-relayorb}
command -v "$relayorb" >/dev/null 2>&1 || { echo "verify_gateway: $relayorb not found; install it with: npm install -g @khalidsaidi/relayorb" >&2; exit 2; }
command -v curl >/dev/null 2>&1 || { echo "verify_gateway: curl not found" >&2; exit 2; }
[ -r "$config" ] || { echo "verify_gateway: cannot read $config" >&2; exit 2; }

work=$(mktemp -d) || exit 2
gateway_pid=""
cleanup() {
  [ -n "$gateway_pid" ] && kill "$gateway_pid" 2>/dev/null && wait "$gateway_pid" 2>/dev/null
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 2' INT TERM

# Placeholder values for every key variable the config names, in this process only.
names=$(grep -o '"key_env"[[:space:]]*:[[:space:]]*"[^"]*"' "$config" | sed 's/.*:[[:space:]]*"\([^"]*\)"$/\1/' | sort -u)
app_key=""
index=0
for name in $names; do
  case "$name" in
    *[!A-Za-z0-9_]* | [0-9]* | "") echo "verify_gateway: $name is not a valid environment variable name" >&2; exit 2 ;;
  esac
  index=$((index + 1))
  export "$name=relayorb-verify-placeholder-$index"
  [ "$name" = "$app_key_env" ] && app_key="relayorb-verify-placeholder-$index"
done
[ -n "$app_key" ] || { echo "verify_gateway: no key_env named $app_key_env in $config" >&2; exit 2; }

sed 's/\("budget_micros"[[:space:]]*:[[:space:]]*\)[0-9][0-9]*/\11/g' "$config" > "$work/relayorb.json"
listen=$(grep -o '"listen"[[:space:]]*:[[:space:]]*"[^"]*"' "$config" | sed 's/.*:[[:space:]]*"\([^"]*\)"$/\1/')
base="http://${listen:-127.0.0.1:8787}/v1"

"$relayorb" --db "$work/gateway.db" gateway serve --config "$work/relayorb.json" 2> "$work/gateway.log" &
gateway_pid=$!
waited=0
until grep -q "RelayOrb gateway listening at" "$work/gateway.log" 2>/dev/null; do
  if ! kill -0 "$gateway_pid" 2>/dev/null || [ "$waited" -ge 150 ]; then
    echo "FAIL  start     the gateway did not start from $config:"
    sed 's/^/        /' "$work/gateway.log"
    gateway_pid=""
    exit 1
  fi
  waited=$((waited + 1))
  sleep 0.1 2>/dev/null || sleep 1
done
echo "PASS  start     gateway accepted the config and listens at $base"

failures=0
pass() { echo "PASS  $1"; }
fail() { echo "FAIL  $1"; failures=$((failures + 1)); }
# call METHOD PATH KEY [BODY_FILE]: prints the HTTP status, leaves the body in $work/body.
call() {
  if [ -n "$4" ]; then
    curl -sS -m 20 -o "$work/body" -w '%{http_code}' -X "$1" "$base$2" \
      -H "Authorization: Bearer $3" -H "Content-Type: application/json" --data-binary "@$4"
  else
    curl -sS -m 20 -o "$work/body" -w '%{http_code}' -X "$1" "$base$2" -H "Authorization: Bearer $3"
  fi
}
has_code() { grep -q "\"code\":\"$1\"" "$work/body"; }
show_body() { sed 's/^/        /' "$work/body"; echo; }

status=$(call GET /models "$app_key")
if [ "$status" = 200 ]; then
  missing=""
  for alias in "$@"; do
    grep -q "\"id\":\"$alias\"" "$work/body" || missing="$missing $alias"
  done
  listed=$(grep -o '"id":"[^"]*"' "$work/body" | sed 's/"id":"\(.*\)"/\1/' | tr '\n' ' ')
  if [ -z "$missing" ]; then
    pass "models    200, the app key lists: $listed"
  else
    fail "models    200, but not listed for this app:$missing (listed: $listed)"
  fi
else
  fail "models    expected 200 with the app key, got $status"; show_body
fi

status=$(call GET /models "relayorb-verify-wrong-key")
if [ "$status" = 401 ] && has_code invalid_api_key; then
  pass "wrong key 401 invalid_api_key"
else
  fail "wrong key expected 401 invalid_api_key, got $status"; show_body
fi

printf '%s' '{"model":"relayorb-verify-no-such-route","messages":[{"role":"user","content":"x"}]}' > "$work/denied.json"
status=$(call POST /chat/completions "$app_key" "$work/denied.json")
if [ "$status" = 403 ] && has_code route_denied; then
  pass "route     403 route_denied for a model outside the app's routes"
else
  fail "route     expected 403 route_denied, got $status"; show_body
fi

old_ifs=$IFS
IFS='
'
for request in $requests; do
  [ -n "$request" ] || continue
  if [ ! -r "$request" ]; then
    fail "request   cannot read $request"
    continue
  fi
  status=$(call POST /chat/completions "$app_key" "$request")
  if [ "$status" = 402 ] && has_code over_budget; then
    pass "request   $request: fields accepted, held back only by the 1-micro test budget (402 over_budget)"
  else
    fail "request   $request: expected 402 over_budget, got $status"; show_body
  fi
done
IFS=$old_ifs

if [ "$failures" -eq 0 ]; then
  echo "verify_gateway: all checks passed; nothing was sent to a provider"
  exit 0
fi
echo "verify_gateway: $failures check(s) failed"
exit 1
