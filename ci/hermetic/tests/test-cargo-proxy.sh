#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Tests for ci/hermetic/cargo-proxy.sh, the fetch phase's Cargo proxy default.
# Sources THAT file, not a copy, so a change to the helper is a change here.
#
#   ci/hermetic/tests/test-cargo-proxy.sh             offline checks (make lint-check-cargo-proxy)
#   ci/hermetic/tests/test-cargo-proxy.sh --network   also the networked red control
#
# The networked control needs crates.io through an https proxy in the
# environment (on Meta hosts: with-proxy ci/hermetic/tests/test-cargo-proxy.sh
# --network). In a throwaway HOME whose Git config names an unreachable
# http.proxy, with a cold CARGO_HOME, it shows that:
#   1. a plain `cargo fetch` (what the fetch phase did before this helper,
#      whenever its nightly-only config check could not run) fails, because
#      Cargo prefers Git's http.proxy to the environment's;
#   2. the same fetch after cargo_proxy_default succeeds;
#   3. a Cargo config that names a proxy is left alone, so that proxy (here the
#      same unreachable one) is the one Cargo uses, and the fetch fails.
set -uo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=ci/hermetic/cargo-proxy.sh
source "$HERE/../cargo-proxy.sh"

network=0
case ${1:-} in
    "") ;;
    --network) network=1 ;;
    -h | --help) awk '!body && /^$/ { body = 1; next } body && !/^#/ { exit } body { sub(/^# ?/, ""); print }' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "test-cargo-proxy: unknown argument $1 (try --help)" >&2; exit 2 ;;
esac

failures=0
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; failures=$((failures + 1)); }
skip() { echo "skip - $1"; }

work=
rc=
for sig in 1 2 3 13 15; do
    # shellcheck disable=SC2064
    trap "exit $((sig + 128))" "$sig"
done
trap 'rc=$?; set +e; [[ -z $work ]] || rm -rf -- "$work"; exit $rc' EXIT
work=$(mktemp -d "${TMPDIR:-/tmp}/test-cargo-proxy.XXXXXX") || exit 1

# Every case's answer must come from the Cargo config files it plants, never
# from one ABOVE $work: Cargo, and so cargo_config_proxy_file, reads every
# parent directory's .cargo/config(.toml), and a host whose home sets
# http.proxy otherwise fails every "no Cargo setting" case. Each child
# therefore runs under lib/isolate-cargo-ancestry.sh, which hides the files
# above its root (it starts in that root), or refuses by name, with status
# 125, when it cannot.
ISOLATE=$HERE/lib/isolate-cargo-ancestry.sh
if ! (cd "$work" && "$ISOLATE" "$work" -- true); then
    echo "test-cargo-proxy: refusing to run: the Cargo config files above $work cannot be hidden (see above)" >&2
    exit 2
fi
isolation_root=$work

# decide DIR ENV...: run cargo_proxy_default for DIR in a clean child started
# in DIR (when it exists) with only ENV (plus PATH and HOME=$work/homedir), as
# host_fetch runs it, recording its status, stderr and the CARGO_HTTP_PROXY it
# leaves ("unset" when it leaves none). The child runs with the Cargo config
# files above $isolation_root hidden; an empty isolation_root runs it as it is.
# A child that did not run (the isolation refused) leaves no result, and the
# case then fails as "no result", never on a previous case's answer.
decide() {
    local dir=$1
    local -a isolate=()
    shift
    [[ -z $isolation_root ]] || isolate=("$ISOLATE" "$isolation_root" --)
    rm -f -- "$work/result" "$work/stderr" "$work/isolate-stderr"
    # shellcheck disable=SC2016 # expanded by the child shell
    (cd "${isolation_root:-$work}" && "${isolate[@]}" env -i PATH="$PATH" HOME="$work/homedir" "$@" bash -c '
        source "$1"
        if [[ -d $2 ]]; then cd "$2" || exit 1; fi
        cargo_proxy_default "$2" 2>"$3/stderr"
        status=$?
        printf "%s\n%s\n" "$status" "${CARGO_HTTP_PROXY-unset}" >"$3/result"
    ' decide "$HERE/../cargo-proxy.sh" "$dir" "$work") 2>"$work/isolate-stderr"
    if [[ -f $work/result ]]; then
        { read -r d_status; read -r d_proxy; } <"$work/result"
        d_stderr=$(cat "$work/stderr")
    else
        d_status="no result"
        d_proxy="no result"
        d_stderr="the child did not run: $(cat "$work/isolate-stderr")"
    fi
}

# expect NAME STATUS PROXY STDERR-SUBSTRING
expect() {
    if [[ $d_status == "$2" && $d_proxy == "$3" && $d_stderr == *"$4"* ]]; then
        pass "$1"
    else
        fail "$1: status $d_status (want $2), CARGO_HTTP_PROXY '$d_proxy' (want '$3'), stderr: $d_stderr"
    fi
}

# fresh: a new query directory and an empty CARGO_HOME, with no config files.
fresh() {
    rm -rf -- "${work:?}/tree" "${work:?}/homedir"
    mkdir -p "$work/tree/repo/sub" "$work/tree/cargo-home" "$work/homedir"
    q=$work/tree/repo/sub
    ch=$work/tree/cargo-home
}

ENV_PROXY=http://environment.invalid:8080

# --- the environment ----------------------------------------------------------
fresh
decide "$q" CARGO_HOME="$ch" CARGO_HTTP_PROXY=http://explicit.invalid https_proxy=$ENV_PROXY
expect "an already-set CARGO_HTTP_PROXY wins" 0 http://explicit.invalid "already set"
decide "$q" CARGO_HOME="$ch" CARGO_HTTP_PROXY= https_proxy=$ENV_PROXY
expect "an already-set empty CARGO_HTTP_PROXY wins" 0 "" "already set"
decide "$q" CARGO_HOME="$ch"
expect "no https proxy in the environment: nothing applied" 0 unset "no https_proxy"
decide "$q" CARGO_HOME="$ch" http_proxy=$ENV_PROXY HTTP_PROXY=$ENV_PROXY
expect "an HTTP-only proxy stays HTTP-only" 0 unset "no https_proxy"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "cold tree, no Cargo setting: exported from https_proxy" 0 "$ENV_PROXY" "exported CARGO_HTTP_PROXY"
decide "$q" CARGO_HOME="$ch" HTTPS_PROXY=http://upper.invalid
expect "HTTPS_PROXY is used when https_proxy is unset" 0 http://upper.invalid "exported"
decide "$q" CARGO_HOME="$ch" https_proxy=http://lower.invalid HTTPS_PROXY=http://upper.invalid
expect "https_proxy wins over HTTPS_PROXY" 0 http://lower.invalid "exported"
decide "$q" CARGO_HOME="$ch" https_proxy= HTTPS_PROXY=http://upper.invalid
expect "an empty https_proxy falls through to HTTPS_PROXY" 0 http://upper.invalid "exported"

# --- Cargo config files that set http.proxy -----------------------------------
# where FILE-RELATIVE-TO-$work/tree, then the content.
setter_case() {
    local name=$1 where=$2 content=$3 file
    fresh
    file=$work/tree/$where
    mkdir -p "$(dirname -- "$file")"
    printf '%s\n' "$content" >"$file"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "$name" 0 unset "$file sets Cargo's http.proxy; applying nothing"
}
setter_case "[http] table, proxy key" repo/sub/.cargo/config.toml $'[build]\njobs = 2\n\n[http]\ntimeout = 30\nproxy = "http://configured.invalid"'
setter_case "[http] table with spaces, quotes and a comment" repo/sub/.cargo/config.toml $'[ "http" ] # proxy settings\n  "proxy"   =   \'http://configured.invalid\''
setter_case "dotted http.proxy key at the top level" repo/sub/.cargo/config.toml 'http.proxy = "http://configured.invalid"'
setter_case "dotted key with spaces and quotes" repo/sub/.cargo/config.toml '"http" . "proxy"="http://configured.invalid"'
setter_case "inline http table" repo/sub/.cargo/config.toml 'http = { timeout = 30, proxy = "http://configured.invalid" }'
setter_case "an empty proxy value is Cargo's own choice too" repo/sub/.cargo/config.toml $'[http]\nproxy = ""'
setter_case "legacy extensionless .cargo/config" repo/sub/.cargo/config $'[http]\nproxy = "http://configured.invalid"'
setter_case "a parent directory's .cargo/config.toml" repo/.cargo/config.toml 'http.proxy = "http://configured.invalid"'
setter_case "CARGO_HOME/config.toml" cargo-home/config.toml $'[http]\nproxy = "http://configured.invalid"'
setter_case "CARGO_HOME/config (extensionless)" cargo-home/config 'http.proxy = "http://configured.invalid"'

fresh
mkdir -p "$work/homedir/.cargo"
printf 'http.proxy = "http://configured.invalid"\n' >"$work/homedir/.cargo/config.toml"
decide "$q" https_proxy=$ENV_PROXY
expect "CARGO_HOME unset: ~/.cargo/config.toml is read" 0 unset "$work/homedir/.cargo/config.toml sets"

fresh
printf 'http.proxy = "http://configured.invalid"\n' >"$work/tree/cargo-home/config.toml"
decide "$q" CARGO_HOME=../../cargo-home https_proxy=$ENV_PROXY
expect "a relative CARGO_HOME is taken from the current directory" 0 unset "sets Cargo's http.proxy"

# --- forms a line-by-line scan would misread, each checked against Cargo 1.97.1
setter_case "a leading byte-order mark before [http]" repo/sub/.cargo/config.toml $'\xEF\xBB\xBF[http]\nproxy = "http://configured.invalid"'
setter_case "a multi-line inline http table" repo/sub/.cargo/config.toml $'http = {\n  timeout = 30,\n  proxy = "http://configured.invalid",\n}'
setter_case "a multi-line inline http table with a nested table" repo/sub/.cargo/config.toml $'http = {\n  ssl-version = { min = "tlsv1.2" },\n  proxy = "http://configured.invalid",\n}'
setter_case "a multi-line string holding a [header] line, then proxy" repo/sub/.cargo/config.toml $'[http]\nuser-agent = """\n[net]\n"""\nproxy = "http://configured.invalid"'
setter_case "a multi-line literal string holding a [header] line, then proxy" repo/sub/.cargo/config.toml $'[http]\nuser-agent = \'\'\'\n[net]\n\'\'\'\nproxy = \'http://configured.invalid\''
setter_case "a top-level multi-line string, then a dotted http.proxy" repo/sub/.cargo/config.toml $'http.user-agent = """\n[x]\n"""\nhttp.proxy = "http://configured.invalid"'
setter_case "a multi-line string with escaped quotes, then proxy" repo/sub/.cargo/config.toml $'[http]\nuser-agent = """a\\"""\n[net]\n"""\nproxy = "http://configured.invalid"'
setter_case "a multi-line array whose element line starts with [, then proxy" repo/sub/.cargo/config.toml $'[http]\nx = [\n  [1],\n]\nproxy = "http://configured.invalid"'
setter_case "CRLF line endings with a blank line" repo/sub/.cargo/config.toml $'[http]\r\n\r\nproxy = "http://configured.invalid"\r'
setter_case "a four-quote closer and a quote-bracket comment around [http] (seat A1)" repo/sub/.cargo/config.toml $'a = """x"""" # " [\n[http]\nproxy = "http://configured.invalid"\nb = """y"""" # " ]'
setter_case "a four-apostrophe closer and an apostrophe-bracket comment around [http] (seat A2)" repo/sub/.cargo/config.toml $'a = \'\'\'x\'\'\'\' # \' [\n[http]\nproxy = \'http://configured.invalid\'\nb = \'\'\'y\'\'\'\' # \' ]'
setter_case "a four-quote closer and a comment holding a triple quote (seat A3)" repo/sub/.cargo/config.toml $'a = """x"""" # " """\n[http]\nproxy = "http://configured.invalid"\nb = 1 # """'
setter_case "a four-quote closer, then proxy (seat A4)" repo/sub/.cargo/config.toml $'[http]\nuser-agent = """x""""\nproxy = "http://configured.invalid"'
setter_case "a five-quote closer, then proxy (seat A5)" repo/sub/.cargo/config.toml $'[http]\nuser-agent = """x"""""\nproxy = "http://configured.invalid"'
setter_case "a four-quote closer and a comment with one quote (seat A6)" repo/sub/.cargo/config.toml $'[http]\nuser-agent = """x"""" # say "\nproxy = "http://configured.invalid"'

# --- constructs the check does not interpret: name the file, apply nothing ----
# uncertain_case NAME CONTENT WHAT: the query directory's config.toml has CONTENT.
uncertain_case() {
    local name=$1 content=$2 what=$3
    fresh
    mkdir -p "$q/.cargo"
    printf '%s\n' "$content" >"$q/.cargo/config.toml"
    printf '[http]\nproxy = "http://configured.invalid"\n' >"$q/.cargo/proxy.toml"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "$name" 0 unset "$q/.cargo/config.toml may set Cargo's http.proxy: it has $what, which this check does not interpret; applying nothing"
}
uncertain_case "an include list (the included file sets proxy)" 'include = ["proxy.toml"]' "an include key"
uncertain_case "an include list of tables" 'include = [{ path = "proxy.toml" }]' "an include key"
uncertain_case "an [[include]] table" $'[[include]]\npath = "proxy.toml"' "an include table"
uncertain_case "an escape sequence in a quoted key" $'[http]\n"\\u0070roxy" = "http://configured.invalid"' "an escape sequence in a quoted key"
uncertain_case "an escape sequence in an inline http table" 'http = { "\u0070roxy" = "http://configured.invalid" }' "an escape sequence in an inline http table"
uncertain_case "a value that never closes" $'[build]\nrustflags = [' "a value that never closes"
uncertain_case "a line that is not TOML" $'[http]\nproxy' "a line it cannot parse"
uncertain_case "a stray closing bracket" $'[build]\njobs = ]' "a value it cannot parse"

# --- near misses, which must not stop the default -----------------------------
miss_case() {
    local name=$1 content=$2
    fresh
    mkdir -p "$q/.cargo"
    printf '%s\n' "$content" >"$q/.cargo/config.toml"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "$name" 0 "$ENV_PROXY" "exported"
}
miss_case "a commented-out proxy" $'[http]\n# proxy = "http://configured.invalid"'
miss_case "proxy under another table" $'[target.http]\nproxy = "x"\n[profile.http]\nproxy = "x"'
miss_case "a longer key" $'[http]\nproxy-user = "x"\nproxyx = "x"\nhttp.proxyx = "x"'
miss_case "http.proxy after the [http] table ended" $'[http]\ntimeout = 3\n[net]\nproxy = "x"'
miss_case "an [[array]] table named http2" $'[[http2]]\nproxy = "x"'
miss_case "a quoted key that only looks dotted" '"http.proxy" = "x"'
miss_case "a proxy line inside a multi-line string" $'[http]\nuser-agent = """\nproxy = "x"\n"""'
miss_case "a multi-line inline http table without proxy" $'http = {\n  timeout = 30,\n}'
miss_case "a multi-line array, then another table" $'[build]\nrustflags = [\n  "-C", "link-arg=-s",\n]\n[net]\nretry = 2'
miss_case "a byte-order mark before another table" $'\xEF\xBB\xBF[build]\njobs = 2'
miss_case "CRLF line endings with a blank line" $'[build]\r\njobs = 2\r\n\r\n[net]\r\nretry = 2\r'

fresh
mkdir -p "$q/deeper/.cargo"
printf 'http.proxy = "x"\n' >"$q/deeper/.cargo/config.toml"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "a config below the query directory is not Cargo's" 0 "$ENV_PROXY" "exported"

# --- Cargo's file choice in one directory: `config` when it opens ------------
fresh
mkdir -p "$q/.cargo"
printf '[build]\njobs = 2\n' >"$q/.cargo/config"
printf '[http]\nproxy = "x"\n' >"$q/.cargo/config.toml"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "config and config.toml: Cargo reads only config, so config.toml's proxy is not Cargo's" 0 "$ENV_PROXY" "exported"
fresh
printf '[build]\njobs = 2\n' >"$ch/config"
printf '[http]\nproxy = "x"\n' >"$ch/config.toml"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "the same choice in CARGO_HOME" 0 "$ENV_PROXY" "exported"
fresh
mkdir -p "$q/.cargo"
printf '[http]\nproxy = "x"\n' >"$q/.cargo/config"
printf '[build]\njobs = 2\n' >"$q/.cargo/config.toml"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "config and config.toml: config's proxy is named" 0 unset "$q/.cargo/config sets Cargo's http.proxy"
if ((EUID == 0)); then
    skip "unreadable-file cases (root reads mode-000 files)"
else
    fresh
    mkdir -p "$q/.cargo"
    printf '[build]\n' >"$q/.cargo/config"
    chmod 000 "$q/.cargo/config"
    printf '[http]\nproxy = "x"\n' >"$q/.cargo/config.toml"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "an unreadable config: Cargo reads config.toml, whose proxy is named" 0 unset "$q/.cargo/config.toml sets Cargo's http.proxy"
    fresh
    mkdir -p "$q/.cargo"
    printf '[http]\nproxy = "x"\n' >"$q/.cargo/config"
    chmod 000 "$q/.cargo/config"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "an unreadable config alone: Cargo skips it" 0 "$ENV_PROXY" "exported"
    fresh
    mkdir -p "$q/.cargo"
    printf '[build]\n' >"$q/.cargo/config"
    printf '[http]\n' >"$q/.cargo/config.toml"
    chmod 000 "$q/.cargo/config.toml"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "a readable config beside an unreadable config.toml: Cargo reads config" 0 "$ENV_PROXY" "exported"
fi

# --- unknown answers refuse ----------------------------------------------------
fresh
mkdir -p "$q/.cargo/config.toml"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "a config path that is a directory refuses" 2 unset "cannot read $q/.cargo/config.toml"
fresh
decide "$work/tree/no-such-dir" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "a query directory that cannot be entered refuses" 2 unset "cannot read $work/tree/no-such-dir"
fresh
mkdir -p "$q/.cargo/config"
decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
expect "a config path that is a directory refuses even beside config.toml" 2 unset "cannot read $q/.cargo/config,"
if ((EUID == 0)); then
    skip "an unreadable regular config.toml (root reads mode-000 files)"
else
    fresh
    mkdir -p "$q/.cargo"
    printf '[build]\n' >"$q/.cargo/config.toml"
    chmod 000 "$q/.cargo/config.toml"
    decide "$q" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "an unreadable regular config.toml refuses" 2 unset "cannot read $q/.cargo/config.toml"
fi

# A lexer that fails must refuse, never read as "no proxy": an awk that exits
# 2 (as on a fatal error), one that exits 1, one that exits 0 having printed no
# verdict, and one that prints "unset" but exits 2, each on a config that does
# set a proxy.
for stub in 'exit 2' 'exit 1' 'exit 0' 'echo unset; exit 2'; do
    fresh
    mkdir -p "$q/.cargo" "$work/tree/stub"
    printf '[http]\nproxy = "x"\n' >"$q/.cargo/config.toml"
    printf '#!/bin/sh\necho "stub awk: failing" >&2\n%s\n' "$stub" >"$work/tree/stub/awk"
    chmod +x "$work/tree/stub/awk"
    decide "$q" PATH="$work/tree/stub:$PATH" CARGO_HOME="$ch" https_proxy=$ENV_PROXY
    expect "a lexer that fails ($stub) refuses" 2 unset "cannot read $q/.cargo/config.toml"
done

# --- a Cargo config above the fixture root ------------------------------------
# A planted ancestor stands in for a host's ~/.cargo/config.toml. Unhidden, it
# decides for the fixture below it, as Cargo reads it (the red control); hidden
# by the harness's isolation, the fixture gets its clean-host answer.
anc=$work/planted-ancestor
mkdir -p "$anc/.cargo" "$anc/fixture/repo/sub" "$anc/fixture/cargo-home"
printf '[http]\nproxy = "http://planted-ancestor.invalid"\n' >"$anc/.cargo/config.toml"
isolation_root=
decide "$anc/fixture/repo/sub" CARGO_HOME="$anc/fixture/cargo-home" https_proxy=$ENV_PROXY
expect "control: an unhidden Cargo config above the fixture decides" 0 unset "$anc/.cargo/config.toml sets Cargo's http.proxy; applying nothing"
isolation_root=$anc/fixture
decide "$anc/fixture/repo/sub" CARGO_HOME="$anc/fixture/cargo-home" https_proxy=$ENV_PROXY
expect "a Cargo config above the fixture root is hidden: the clean-host answer" 0 "$ENV_PROXY" "exported CARGO_HTTP_PROXY"
isolation_root=$work

# isolated NAME ROOT CWD [TOOLS-PATH] -- COMMAND...: run COMMAND through the
# isolation for ROOT, started in CWD, recording its status and stderr in
# i_status and i_stderr.
isolated() {
    local name=$1 root=$2 cwd=$3 tools=$4
    shift 5
    i_stderr=$(cd "$cwd" && CARGO_ANCESTRY_TOOLS_PATH=$tools "$ISOLATE" "$root" -- "$@" 2>&1 >/dev/null)
    i_status=$?
    : "$name"
}
# refused NAME FILE-NAMED REASON: the last isolated run refused by name (125),
# naming FILE-NAMED and REASON, and did not run its command.
refused() {
    if ((i_status == 125)) && [[ ! -e $work/isolation/ran && $i_stderr == *"cannot hide the Cargo config files above"*"$2"*"$3"* ]]; then
        pass "$1"
    else
        fail "$1: status $i_status (want 125), command ran: $([[ -e $work/isolation/ran ]] && echo yes || echo no), message: $i_stderr"
    fi
    rm -f -- "$work/isolation/ran"
}
mkdir -p "$work/isolation/no-userns" "$work/isolation/no-mount"
# Unprivileged user namespaces unavailable: an unshare that always fails.
printf '#!/bin/sh\necho "unshare: stub: user namespaces unavailable" >&2\nexit 1\n' >"$work/isolation/no-userns/unshare"
chmod +x "$work/isolation/no-userns/unshare"
isolated "no user namespaces" "$anc/fixture" "$anc/fixture" "$work/isolation/no-userns:$PATH" -- touch "$work/isolation/ran"
refused "no user namespaces: the isolation refuses by name and runs nothing" "$anc/.cargo/config.toml" "user namespaces unavailable"
# A missing tool: a tools PATH with everything the isolation needs but mount.
for tool in bash unshare mktemp id dirname rm; do
    ln -s "$(command -v "$tool")" "$work/isolation/no-mount/$tool"
done
isolated "no mount" "$anc/fixture" "$anc/fixture" "$work/isolation/no-mount" -- touch "$work/isolation/ran"
refused "a missing tool (mount): the isolation refuses by name and runs nothing" "$anc/.cargo/config.toml" "mount is not on PATH"
# A config path above the root that cannot be masked: a directory named
# config.toml, which a bind of a regular file cannot cover.
dirconf=$work/dir-config
mkdir -p "$dirconf/.cargo/config.toml" "$dirconf/fixture"
isolated "directory config" "$dirconf/fixture" "$dirconf/fixture" "$PATH" -- touch "$work/isolation/ran"
refused "an ancestor config.toml that is a directory: refused by name, nothing run" "$dirconf/.cargo/config.toml" "mount: $dirconf/.cargo/config.toml"
# A command that would start outside the root, whose own ancestors the
# isolation does not cover.
isolated "outside the root" "$anc/fixture" "$work" "$PATH" -- touch "$work/isolation/ran"
refused "a command started outside the root: refused by name, nothing run" "$anc/.cargo/config.toml" "outside $anc/fixture"
# The map-back is honest: the command runs as the caller's own uid, without
# the namespace root's override of file permissions, so an unreadable file
# stays unreadable.
if ((EUID == 0)); then
    skip "the isolated command keeps the caller's uid and file permissions: running as root"
else
    : >"$anc/fixture/unreadable"
    chmod 000 "$anc/fixture/unreadable"
    # shellcheck disable=SC2016 # expanded by the isolated shell
    isolated "map-back" "$anc/fixture" "$anc/fixture" "$PATH" -- bash -c \
        'id -u >"$1/uid"; if cat "$2" >/dev/null 2>&1; then echo readable >"$1/read"; else echo unreadable >"$1/read"; fi' \
        map-back "$work/isolation" "$anc/fixture/unreadable"
    if ((i_status == 0)) && [[ $(cat "$work/isolation/uid" 2>/dev/null) == "$EUID" && $(cat "$work/isolation/read" 2>/dev/null) == unreadable ]]; then
        pass "the isolated command keeps the caller's uid and file permissions"
    else
        fail "the isolated command keeps the caller's uid and file permissions: status $i_status, uid $(cat "$work/isolation/uid" 2>/dev/null) (want $EUID), a mode-000 file was $(cat "$work/isolation/read" 2>/dev/null), message: $i_stderr"
    fi
    chmod 600 "$anc/fixture/unreadable"
fi
# A TERM that lands while the isolation is making its scratch directory must
# not leave the directory behind. Stub mktemp and mkdir (on its tools PATH)
# make it with the real tool, record its path, and send TERM to the isolation
# before they return. The isolation must then exit 143 (128 + TERM), with the
# directory gone and its command not run.
win=$work/isolation/window
mkdir -p "$win/tools" "$win/tmp"
for tool in bash unshare mount id dirname rm; do
    ln -s "$(command -v "$tool")" "$win/tools/$tool"
done
# shellcheck disable=SC2016 # written into the stubs, expanded when they run
{
    printf '#!%s\n' "$(command -v bash)"
    printf 'dir=$(%q "$@") || exit 1\n' "$(command -v mktemp)"
    printf 'printf "%%s\\n" "$dir" >%q\n' "$win/made"
    printf 'printf "%%s\\n" "$dir"\n'
    printf 'read -r pid <%q && kill -TERM "$pid"\n' "$win/pid"
} >"$win/tools/mktemp"
# shellcheck disable=SC2016 # written into the stubs, expanded when they run
{
    printf '#!%s\n' "$(command -v bash)"
    printf '%q "$@" || exit 1\n' "$(command -v mkdir)"
    printf 'printf "%%s\\n" "${!#}" >%q\n' "$win/made"
    printf 'read -r pid <%q && kill -TERM "$pid"\n' "$win/pid"
} >"$win/tools/mkdir"
chmod +x "$win/tools/mktemp" "$win/tools/mkdir"
# shellcheck disable=SC2016 # expanded by the starting shell, which becomes the isolation
(cd "$anc/fixture" && CARGO_ANCESTRY_TOOLS_PATH=$win/tools TMPDIR=$win/tmp exec bash -c \
    'printf "%s\n" "$$" >"$1"; shift; exec "$@"' window "$win/pid" \
    "$ISOLATE" "$anc/fixture" -- touch "$win/ran") 2>"$win/stderr"
w_status=$?
w_made=$(cat "$win/made" 2>/dev/null)
if [[ -n $w_made && ! -e $w_made && ! -e $win/ran ]] && ((w_status == 143)); then
    pass "a TERM while the scratch directory is made: directory removed, status 143, nothing run"
else
    fail "a TERM while the scratch directory is made: status $w_status (want 143), made: ${w_made:-nothing}, left behind: $([[ -n $w_made && -e $w_made ]] && echo yes || echo no), command ran: $([[ -e $win/ran ]] && echo yes || echo no), message: $(cat "$win/stderr")"
fi

# --- the networked red control -------------------------------------------------
if ((network)); then
    proxy=${https_proxy:-${HTTPS_PROXY:-}}
    if [[ -z $proxy ]]; then
        fail "--network needs an https proxy in the environment (with-proxy on Meta hosts)"
    else
        cargo_bin=$(command -v cargo)
        rustup_home=${RUSTUP_HOME:-}
        if [[ -z $rustup_home ]] && command -v rustup >/dev/null; then
            rustup_home=$(rustup show home)
        fi
        crate=$work/net/crate
        mkdir -p "$crate/src" "$work/net/homedir"
        printf '[package]\nname = "proxy-probe"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\ncfg-if = "=1.0.0"\n' >"$crate/Cargo.toml"
        : >"$crate/src/lib.rs"
        # Port 9 (discard) on loopback: nothing listens, so a fetch through it
        # fails fast and never leaves the host.
        printf '[http]\n\tproxy = http://127.0.0.1:9\n' >"$work/net/homedir/.gitconfig"
        # net_fetch LABEL CARGO-HOME [prelude]: the fetch's status, or 125 when
        # the isolation did not run it (no marker), never a stale answer.
        net_fetch() {
            local label=$1 home=$2 prelude=${3:-:} status=0
            rm -f -- "$work/net/$label.log" "$work/net/$label.ran"
            # shellcheck disable=SC2016 # expanded by the child shell
            (cd "$work" && "$ISOLATE" "$work" -- env -i PATH="$PATH" HOME="$work/net/homedir" RUSTUP_HOME="$rustup_home" \
                CARGO_HOME="$home" https_proxy="$proxy" \
                bash -c ': >"$4"; source "$1"; cd "$2" || exit 1; '"$prelude"'; exec "$3" fetch' \
                net "$HERE/../cargo-proxy.sh" "$crate" "$cargo_bin" "$work/net/$label.ran") \
                >"$work/net/$label.log" 2>&1 || status=$?
            [[ -e $work/net/$label.ran ]] || return 125
            return "$status"
        }
        rm -f "$crate/Cargo.lock"
        net_fetch before "$work/net/cold-before"
        net_status=$?
        if ((net_status == 125)); then
            fail "network control 1: the isolation did not run the fetch: $(tail -3 "$work/net/before.log")"
        elif ((net_status == 0)); then
            fail "network control 1: a plain fetch with Git's http.proxy unexpectedly passed, so this host does not reproduce the failure"
        else
            pass "network control 1: a plain fetch on a cold home fails through Git's http.proxy ($(grep -m1 -o -E 'proxy|Connection refused|SSL[^,]*' "$work/net/before.log" | head -1))"
        fi
        rm -f "$crate/Cargo.lock"
        if net_fetch after "$work/net/cold-after" 'cargo_proxy_default . || exit $?'; then
            pass "network control 2: after cargo_proxy_default the same cold fetch succeeds"
        else
            fail "network control 2: the fetch after cargo_proxy_default failed: $(tail -3 "$work/net/after.log")"
        fi
        rm -f "$crate/Cargo.lock"
        mkdir -p "$crate/.cargo"
        printf '[http]\nproxy = "http://127.0.0.1:9"\n' >"$crate/.cargo/config.toml"
        net_fetch respected "$work/net/cold-respected" 'cargo_proxy_default . || exit $?'
        net_status=$?
        if ((net_status == 125)); then
            fail "network control 3: the isolation did not run the fetch: $(tail -3 "$work/net/respected.log")"
        elif ((net_status == 0)); then
            fail "network control 3: a Cargo config proxy was overridden (the fetch passed)"
        elif grep -q "sets Cargo's http.proxy; applying nothing" "$work/net/respected.log"; then
            pass "network control 3: a Cargo config http.proxy is named and used, not overridden"
        else
            fail "network control 3: no 'applying nothing' line: $(tail -3 "$work/net/respected.log")"
        fi
    fi
fi

if ((failures)); then
    echo "test-cargo-proxy: $failures FAILED"
    exit 1
fi
echo "test-cargo-proxy: all checks passed"
