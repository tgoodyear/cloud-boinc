#!/bin/sh
# Checks how appfetch.sh picks the new client's GUI RPC port (pick_rpc_port of lib.sh).
# Needs no client, no cloud-boinc and no network.
#   test-rpc-port.sh
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
. "$HERE/lib.sh"
fails=0
ok() { echo "ok: $1"; }
bad() { echo "FAIL: $1" >&2; fails=$((fails + 1)); }
# expect NAME WANTED_OUTPUT CMD...: the output of the command, stderr apart, is WANTED_OUTPUT
# (empty for a refusal, which must also return 1).
expect() {
    _name="$1" _want="$2"; shift 2
    _got="$("$@" 2> "$WORK/err")"; _rc=$?
    _good=0
    if [ -n "$_want" ]; then
        [ "$_got" = "$_want" ] && [ "$_rc" -eq 0 ] && _good=1
    else
        [ -z "$_got" ] && [ "$_rc" -eq 1 ] && [ -s "$WORK/err" ] && _good=1
    fi
    if [ "$_good" -eq 1 ]; then
        ok "$_name"
    else
        bad "$_name: wanted '$_want', got '$_got' (status $_rc, $(cat "$WORK/err"))"
    fi
}
cat > "$WORK/apart" <<'F'
# TAG VERSION USERNO BOINC BOINCCMD LIB PORT MODE
a 8.0.4 1 /b /c - 31605 copied
b 8.2.8 2 /b /c - 31705 copied
F
cat > "$WORK/high" <<'F'
a 8.0.4 1 /b /c - 65435 copied
b 8.2.8 2 /b /c - 65535 copied
F
: > "$WORK/empty"

# The case of the issue: the port 100 above a client's is another listed client's.
expect "port 100 above is a listed client's: the next free port" 31706 pick_rpc_port "$WORK/apart" 31705 "" 80
expect "port 100 above is free: used" 31705 pick_rpc_port "$WORK/empty" 31705 "" 80
expect "start beyond 65535 leaves nothing" "" pick_rpc_port "$WORK/high" 65535 "" 80
expect "start below the end skips the listed ports" 65436 pick_rpc_port "$WORK/high" 65435 "" 80
expect "the server's port is not given" 81 pick_rpc_port "$WORK/empty" 80 "" 80
expect "a requested port that is listed is refused" "" pick_rpc_port "$WORK/apart" 31705 31605 80
expect "a requested port of the server is refused" "" pick_rpc_port "$WORK/apart" 31705 80 80
expect "a requested free port is used" 40000 pick_rpc_port "$WORK/apart" 31705 40000 80
expect "port 0 is refused" "" pick_rpc_port "$WORK/apart" 31705 0 80
expect "port 65536 is refused" "" pick_rpc_port "$WORK/apart" 31705 65536 80
expect "a port that is not a number is refused" "" pick_rpc_port "$WORK/apart" 31705 abc 80

# A port spelled with leading zeros is the same port.
printf 'a 8.0.4 1 /b /c - 031605 copied\n' > "$WORK/zero"
expect "a listed port with leading zeros is still taken" 31606 pick_rpc_port "$WORK/zero" 31605 "" 80
expect "a requested port with leading zeros is the listed port" "" pick_rpc_port "$WORK/apart" 31705 031605 80
expect "a requested port 080 is the server's" "" pick_rpc_port "$WORK/apart" 31705 080 80
expect "a server port spelled 080 is reserved" 81 pick_rpc_port "$WORK/empty" 80 "" 080

# appfetch.sh refuses a listed client's port before it starts or changes anything.
mkdir "$WORK/w"
out="$(sh "$HERE/appfetch.sh" --work "$WORK/w" --clients "$WORK/apart" --tag a --cboinc /bin/true \
    --rpc-port 31705 2>&1)"; rc=$?
if [ "$rc" -eq 1 ] && printf '%s' "$out" | grep -q "GUI RPC port of a client" && [ ! -e "$WORK/w/appfetch-client" ] &&
    [ ! -e "$WORK/w/clients" ]; then ok "appfetch.sh refuses a listed client's port and starts nothing"
else bad "appfetch.sh with a listed client's port: status $rc, output: $out"; fi

# A listed port with leading zeros, as the default start is made from it.
printf 'a 8.0.4 1 /b /c - 09876 copied\nb 8.2.8 2 /b /c - 31705 copied\n' > "$WORK/zero2"
out="$(sh "$HERE/appfetch.sh" --work "$WORK/w" --clients "$WORK/zero2" --tag a --cboinc /bin/true \
    --rpc-port 31705 2>&1)"; rc=$?
if [ "$rc" -eq 1 ] && printf '%s' "$out" | grep -q "GUI RPC port of a client" && ! printf '%s' "$out" | grep -qi "arithmetic\|syntax"; then
    ok "appfetch.sh reads a client port with leading zeros as a decimal number"
else bad "appfetch.sh with a leading-zero client port: status $rc, output: $out"; fi

[ "$fails" -eq 0 ] || { echo "$fails check(s) failed" >&2; exit 1; }
echo "all checks passed"