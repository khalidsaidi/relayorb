#!/bin/sh
# Verify a RelayOrb gateway config without spending anything.
#
# Starts a throwaway gateway on loopback from a copy of the config in which
# every app budget is 1 micro and every base_url points at a closed local port
# (unless the price list needs the address to find the route's price),
# with placeholder values for every key variable, the prices your routes have
# now, and a temporary ledger. That
# gateway cannot reach a provider: the copy's budgets are below any priced
# reservation, and routes with a price of 0 lead nowhere. Your own keys, ledger
# and running gateway are not touched. A vertex route needs Google Application
# Default Credentials to be present, but no request is sent with them.
#
# Usage: verify_gateway.sh [-r [API:]request.json]... CONFIG APP_KEY_ENV [ALIAS...]
#
#   CONFIG       path to relayorb.json
#   APP_KEY_ENV  the key_env of the app to check
#   ALIAS        route aliases GET /v1/models must list for that app
#   -r FILE      a request body the application will send; it must be refused
#                only for budget (402), which shows the gateway accepts its
#                fields. Prefix the file with responses:, messages: or
#                embeddings: for those APIs. Repeatable.
#
# Needs sh, curl, grep, sed, python3 and the relayorb CLI (or RELAYORB_BIN).
# Exit status: 0 all checks passed, 1 a check failed, 2 usage or setup error.

requests=""
while getopts "r:" option; do
  case "$option" in
    r) requests="$requests
$OPTARG" ;;
    *) echo "usage: verify_gateway.sh [-r [API:]request.json]... CONFIG APP_KEY_ENV [ALIAS...]" >&2; exit 2 ;;
  esac
done
shift $((OPTIND - 1))
if [ "$#" -lt 2 ]; then
  echo "usage: verify_gateway.sh [-r [API:]request.json]... CONFIG APP_KEY_ENV [ALIAS...]" >&2
  exit 2
fi
config=$1
app_key_env=$2
shift 2

relayorb=${RELAYORB_BIN:-relayorb}
command -v "$relayorb" >/dev/null 2>&1 || { echo "verify_gateway: $relayorb not found; install it with: npm install -g @khalidsaidi/relayorb" >&2; exit 2; }
command -v curl >/dev/null 2>&1 || { echo "verify_gateway: curl not found" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "verify_gateway: python3 not found" >&2; exit 2; }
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
names=$(grep -o '"\(admin_\)\{0,1\}key_env"[[:space:]]*:[[:space:]]*"[^"]*"' "$config" | sed 's/.*:[[:space:]]*"\([^"]*\)"$/\1/' | sort -u)
app_key=""
index=0
for name in $names; do
  case "$name" in
    *[!A-Za-z0-9_]* | [0-9]* | "") echo "verify_gateway: $name is not a valid environment variable name" >&2; exit 2 ;;
  esac
  index=$((index + 1))
  export "$name=relayorb-verify-throwaway-placeholder-$index"
  [ "$name" = "$app_key_env" ] && app_key="relayorb-verify-throwaway-placeholder-$index"
done
[ -n "$app_key" ] || { echo "verify_gateway: no key_env named $app_key_env in $config" >&2; exit 2; }

export AWS_ACCESS_KEY_ID=relayorb-verify-placeholder AWS_SECRET_ACCESS_KEY=relayorb-verify-placeholder
unset AWS_SESSION_TOKEN

# Use the prices in the real gateway's ledger, if there is one, or the ones in the CLI.
"$relayorb" --db "$work/gateway.db" gateway prices --config "$config" --json > "$work/prices.json" 2> "$work/prices.log" || echo '{"routes":{}}' > "$work/prices.json"
ledger=${RELAYORB_DB:-$HOME/.relayorb/gateway.db}
if [ -f "$ledger" ]; then
  python3 - "$ledger" "$work/gateway.db" <<'PY' && "$relayorb" --db "$work/gateway.db" gateway prices --config "$config" --json > "$work/newer.json" 2>/dev/null && mv "$work/newer.json" "$work/prices.json"
import pathlib
import sqlite3
import sys

real = sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + "?mode=ro", uri=True)
copy = sqlite3.connect(sys.argv[2])
try:
    saved = real.execute("SELECT list, published, fetched_ms FROM gateway_prices").fetchone()
    copy.execute("UPDATE gateway_prices SET list=?, published=?, fetched_ms=?", saved)
    copy.commit()
except sqlite3.Error:
    sys.exit(1)  # A ledger from before the price list.
PY
fi
python3 - "$config" "$work/prices.json" "$work/relayorb.json" <<'PY' || { echo "verify_gateway: $config is not a JSON object" >&2; exit 2; }
import json
import sys
import urllib.parse

config, prices = (json.load(open(path, encoding="utf-8")) for path in sys.argv[1:3])
config["price_updates"] = False
for app in config.get("apps", {}).values():
    app.update({field: 1 for field in app if field.endswith("budget_micros")})
for name, route in config.get("routes", {}).items():
    if "base_url" not in route:
        continue
    found = prices["routes"].get(name, {})
    if "prices" not in found:
        # The gateway says what is wrong when it starts.
        if "prices" in route:
            route["base_url"] = "http://127.0.0.1:9/v1"
        continue
    if (urllib.parse.urlsplit(route["base_url"]).hostname or "").endswith("openrouter.ai"):
        # Some rules depend on this address. Prices that a 1-micro budget can't cover keep
        # requests from it.
        if not found.get("listing"):
            for field in ("input_micros_per_million", "output_micros_per_million"):
                route["prices"][field] = max(route["prices"][field], 1_000_000)
            continue
        if found["prices"]["input_micros_per_million"] < 1_000:
            print(f"NOTE  {name}: this model is free, so the rules on files and nonstandard fields weren't checked")
    if route.get("provider") != "azure":
        # The list knows this server by its address. A 1-micro budget keeps requests from it,
        # except to a model that is nearly free.
        if found.get("listing") and found["prices"]["input_micros_per_million"] >= 1_000:
            continue
        route.update({field: found[field] for field in ("context_tokens", "max_output_tokens", "prices")})
    route["base_url"] = "http://127.0.0.1:9/v1"
json.dump(config, open(sys.argv[3], "w", encoding="utf-8"))
PY
listen=$(grep -o '"listen"[[:space:]]*:[[:space:]]*"[^"]*"' "$config" | sed 's/.*:[[:space:]]*"\([^"]*\)"$/\1/')
listen="127.0.0.1:$(echo "${listen:-127.0.0.1:8787}" | sed 's/.*://')"
base="http://$listen/v1"

"$relayorb" --db "$work/gateway.db" gateway serve --listen "$listen" --config "$work/relayorb.json" 2> "$work/gateway.log" &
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
  case "$request" in
    responses:*) path=/responses request=${request#*:} ;;
    messages:*) path=/messages request=${request#*:} ;;
    embeddings:*) path=/embeddings request=${request#*:} ;;
    *) path=/chat/completions ;;
  esac
  if [ ! -r "$request" ]; then
    fail "request   cannot read $request"
    continue
  fi
  status=$(call POST "$path" "$app_key" "$request")
  if [ "$status" = 402 ] && has_code over_budget; then
    pass "request   $request: fields accepted, held back only by the 1-micro test budget (402 over_budget)"
  elif [ "$status" = 502 ] && has_code upstream_connection; then
    pass "request   $request: fields accepted on a route with no price"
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
