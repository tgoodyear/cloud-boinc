# Shared by the scripts of the migration check. Source it; it expects WORK (the work
# directory) and sets the names the scripts share.
HERE="$(cd "$(dirname "$0")" && pwd)"
PROJECT=proj
PROJECT_HOST=project.test
MASTER_URL="http://$PROJECT_HOST/$PROJECT/"
STOCK_NAME=cb-migration-stock

log() { echo "### $(date -u +%T) $*"; }
redact() { sed -E 's/[0-9a-f]{32,}/<redacted>/g'; }
die() { echo "$(basename "$0"): $*" >&2; exit 1; }
# redacted CMD ARGS...: runs the command, prints its output (stderr included) with every
# run of 32 or more hex digits replaced, and returns the command's own exit status, which a
# plain `cmd | redact` would hide (sh has no pipefail).
redacted() {
    _st="$(mktemp)"
    { _rc=0; "$@" 2>&1 || _rc=$?; echo "$_rc" > "$_st"; } | redact
    _rc="$(cat "$_st")"
    rm -f "$_st"
    return "$_rc"
}

# secret USERNO FIELD: a value of fixtures/secrets.json. Never printed by the scripts.
secret() {
    python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]][sys.argv[3]])' \
        "$WORK/fixtures/secrets.json" "$1" "$2"
}

# stock_exec ARGS...: a command in the stock project's directory, as the project's user.
stock_exec() {
    podman exec -u boincadm -e USER=boincadm -e HOME=/home/boincadm -w /state/project "$STOCK_NAME" "$@"
}
stock_sql() {
    podman exec "$STOCK_NAME" mariadb --socket=/run/mysqld/mysqld.sock "$PROJECT" -e "$1"
}

# Client table: one line per client, `TAG VERSION USERNO BOINC BOINCCMD LIB PORT MODE`
# (LIB is `-` for none; MODE is what the switch does with the client's rows: `copied` for a
# client whose host and job rows are carried, `notcopied` for one whose host row is carried
# and job rows are not, `nohost` for one whose job rows are carried and host row is not).
# The functions below take a line's fields as globals.
load_client() {
    line="$(grep -E "^$1 " "$CLIENTS" || true)"
    [ -n "$line" ] || { echo "no client $1 in $CLIENTS" >&2; return 1; }
    set -- $line
    C_TAG=$1 C_VER=$2 C_USER=$3 C_BOINC=$4 C_BOINCCMD=$5 C_LIB=$6 C_PORT=$7 C_MODE=$8
    [ "$C_LIB" != - ] || C_LIB=""
    C_DIR="$WORK/clients/$C_TAG"
}
# pick_rpc_port FILE START WANT RESERVED: prints a GUI RPC port for a client the clients file
# FILE does not list. A port of WANT (when not empty) is used or refused; with no WANT the
# first free port from START up is used. A port is free when it is in 1-65535 and is neither
# the PORT of a client of FILE nor RESERVED (a port the check's own servers listen on).
# Prints nothing and returns 1, with the reason on stderr, when there is none.
pick_rpc_port() {
    awk -v start="$2" -v want="$3" -v reserved="$4" '
        function fail(m) { print "pick_rpc_port: " m > "/dev/stderr"; bad = 1; exit 1 }
        !/^#/ && NF >= 7 && $7 ~ /^[0-9]+$/ { used[$7 + 0] = 1 }
        END {
            if (bad) exit 1
            if (reserved ~ /^[0-9]+$/) used[reserved + 0] = 1
            if (want != "") {
                if (want !~ /^[0-9]+$/ || want + 0 < 1 || want + 0 > 65535) fail("port " want " is not in 1-65535")
                if ((want + 0) in used) fail("port " want " is the GUI RPC port of a client of the clients file or a port of the check")
                print want + 0; exit 0
            }
            for (p = start + 0; p <= 65535; p++) if (!(p in used) && p >= 1) { print p; exit 0 }
            fail("no free port from " start " up to 65535")
        }' "$1"
}
cc() { # boinccmd on the current client
    sh "$HERE/client.sh" --action cmd --dir "$C_DIR" --boinccmd "$C_BOINCCMD" --lib "$C_LIB" -- "$@"
}
client_log() { echo "$C_DIR/client.log"; }
# wait_log PATTERN COUNT SECONDS: until the client's log has COUNT lines matching.
wait_log() {
    i=0
    while [ "$(grep -c -- "$1" "$(client_log)" || true)" -lt "$2" ]; do
        i=$((i + 1))
        [ "$i" -le "$3" ] || { echo "timeout waiting for '$1' x$2 in $C_TAG" >&2; return 1; }
        /bin/sleep 1
    done
}

# ensure_cloud_secrets: the local cloud-boinc's password pepper and admin token, made once.
ensure_cloud_secrets() {
    mkdir -p "$WORK/cloud-state"
    [ -f "$WORK/cloud-state/pepper" ] ||
        (umask 077; od -An -N24 -tx1 /dev/urandom | tr -d ' \n' > "$WORK/cloud-state/pepper")
    [ -f "$WORK/cloud-state/token" ] ||
        (umask 077; od -An -N24 -tx1 /dev/urandom | tr -d ' \n' > "$WORK/cloud-state/token")
}

# Paths given as flags are made absolute here, before any script changes directory: the
# work directory (made if it is missing), the clients file, and the --cboinc and --app-binary
# files when the sourcing script has them in `cboinc` and `app`.
_abs() { _d="$(cd "$(dirname "$1")" 2>/dev/null && pwd)" || die "no such directory for $1"; echo "$_d/$(basename "$1")"; }
if [ -n "${WORK:-}" ]; then mkdir -p "$WORK" && WORK="$(cd "$WORK" && pwd)"; fi
[ -z "${CLIENTS:-}" ] || CLIENTS="$(_abs "$CLIENTS")"
[ -z "${cboinc:-}" ] || cboinc="$(_abs "$cboinc")"
[ -z "${app:-}" ] || app="$(_abs "$app")"
