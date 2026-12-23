#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Build and load every composed mini-family image from the committed
# lock, then verify each loaded manifest digest against its receipt.
# This is the provisioning path for hosts that run switched buckets:
# a host without a mapped image must fail here (or at validate
# admission when run), never silently use another image.
#
# Usage: build-composed-images.sh [--check]
#   --check  verify every receipted image is already present by exact
#            digest; build and load nothing.
# Requires: nix (flakes), podman, python3 3.11+ (tomllib
# inspects storage.conf). Network via with-proxy when present.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)

# Which Podman store this runs against, and why the session can't
# choose it. Images loaded here have to land in the store the pinned
# validation root reads, and a session -- a per-session sandbox in
# particular -- can point Podman somewhere else entirely: another
# storage.conf, a different driver or imagestore under an identical
# graph root, even a remote Podman.
#
# An earlier version of this check parsed storage.conf itself and
# compared `podman info` against the result. Review probes showed
# that second model of containers/storage disagreeing with the real
# one on ordinary inputs in both directions -- it refused Podman's
# own `$UID` substitution and case-variant keys, and it couldn't see
# `STORAGE_DRIVER`/`STORAGE_OPTS` at all. So Podman answers for
# itself now. Every Podman call below runs under an environment this
# script constructs from the password entry, which makes a session
# diversion unrepresentable rather than something a refusal list has
# to enumerate completely; case, encoding, substitution and path
# spelling are whatever the installed Podman does, by construction.
#
# The constructed environment is deliberately no richer than the
# consumer's. run-in-pinned-root.sh reads the store under whatever
# its caller inherited, and a systemd user session sets HOME, USER
# and LOGNAME -- it doesn't export UID or the XDG base directories.
# Exporting those here let a configuration referencing ${UID} or
# $XDG_DATA_HOME resolve to one store while provisioning and another
# while validating, which is the false green this guard exists to
# prevent. A canonical HOME already gives Podman its own XDG
# defaults, $UID substitution doesn't need the variable, and no
# XDG_RUNTIME_DIR means a host without a logind session still works,
# since the run root doesn't name the image store. The remaining
# assumption is exactly HOME, USER and LOGNAME: a consumer missing
# USER or LOGNAME would resolve a store referencing them elsewhere,
# and both systemd and login shells set them.
#
# Three refusals remain, because constructing the environment alone
# would silently override a session that meant something:
# Root refuses outright before any of them, since sudo would
# provision the rootful store the rootless pinned root never reads.
#
#   1. A session that sets any CONTAINER*, STORAGE_* or PODMAN_*
#      variable, or whose HOME, XDG_CONFIG_HOME or XDG_DATA_HOME
#      doesn't name the canonical directory, refuses by name. A
#      sandbox that isolates Podman shouldn't have its isolation
#      quietly stripped by a provisioning script. The namespace
#      match is deliberate: a hand-enumerated list was already two
#      entries short on arrival, and the constructed environment is
#      the actual guarantee if Podman grows a variable outside it.
#   2. A storage.conf that references a variable outside the
#      canonical set refuses, since only the session could supply
#      that value and Podman would otherwise expand it to nothing.
#      This scan walks every string in the file -- imagestore and
#      driver options included, which `podman info` doesn't reliably
#      report -- without modelling what any of them mean.
#   3. A relative store path refuses, because Podman resolves it
#      against the working directory and the store would move with
#      the caller.
#
# PATH and TMPDIR pass through: PATH finds Podman and its helpers,
# and TMPDIR holds load temporaries that can be large. Neither names
# a store, and a storage.conf referencing either refuses under (2).
if ((EUID == 0)); then
    echo "build-composed-images: run rootless, not as root; the pinned root reads the user's podman store, and sudo would provision the rootful one it never reads" >&2
    exit 2
fi
passwd_entry=$(getent passwd "$EUID") || {
    echo "build-composed-images: no password entry for uid $EUID, so there's no canonical home for the podman store" >&2
    exit 2
}
IFS=: read -r canonical_user _ _ _ _ canonical_home _ <<<"$passwd_entry"
if [[ -z $canonical_user || -z $canonical_home ]]; then
    echo "build-composed-images: password entry for uid $EUID doesn't name a user and home: $passwd_entry" >&2
    exit 2
fi

# Go's filepath.Clean, which is what Podman applies: normpath, except
# a leading // doesn't survive. A path that exists also resolves its
# symlinks, since the login home and the password home can be two
# spellings of one directory and that isn't another store.
clean_path() {
    python3 -c 'import os,sys; p=sys.argv[1]; p=os.path.realpath(p) if os.path.exists(p) else os.path.normpath(p); print("/"+p.lstrip("/") if p.startswith("//") else p)' "$1"
}
refuse_diverted() { # <name> <value> <canonical>
    if [[ -n $2 && $(clean_path "$2") != "$(clean_path "$3")" ]]; then
        echo "build-composed-images: $1=$2 doesn't name $3, so this session would use another podman store than the pinned root; unset it or point it there" >&2
        exit 2
    fi
}
while IFS= read -r override; do
    echo "build-composed-images: unset $override (podman storage and connection overrides can point at another store than the pinned root uses)" >&2
    exit 2
done < <(compgen -e | LC_ALL=C sort | grep -E '^(CONTAINERS?_|CONTAINERS$|STORAGE_|PODMAN_)' || true)
refuse_diverted HOME "${HOME:-}" "$canonical_home"
refuse_diverted XDG_CONFIG_HOME "${XDG_CONFIG_HOME:-}" "$canonical_home/.config"
refuse_diverted XDG_DATA_HOME "${XDG_DATA_HOME:-}" "$canonical_home/.local/share"
command -v podman >/dev/null || {
    echo "build-composed-images: podman is required" >&2
    exit 2
}

canonical_env=(
    HOME="$canonical_home"
    USER="$canonical_user"
    LOGNAME="$canonical_user"
    PATH="$PATH"
)
[[ -n ${TMPDIR:-} ]] && canonical_env+=(TMPDIR="$TMPDIR")

# Refusals (2) and (3) above. The effective file is the user's when
# it exists, else the first system file; that precedence and the
# literals below were probed against podman 5.8.5, including that a
# dangling user symlink falls through and that `$UID` is a substring
# replacement with no word boundaries (`$UIDX` becomes `<uid>X`).
python3 - "$canonical_home" "$canonical_user" "$EUID" <<'PY' || exit 2
import os, re, sys

home, user, uid = sys.argv[1:4]
# Only what the consumer also sets. UID and the XDG names are absent
# on purpose, so a configuration referencing them refuses below.
canonical = {"HOME": home, "USER": user, "LOGNAME": user}

def refuse(message):
    print(f"build-composed-images: {message}", file=sys.stderr)
    sys.exit(2)

path = next((p for p in (f"{home}/.config/containers/storage.conf",
                         "/etc/containers/storage.conf",
                         "/usr/share/containers/storage.conf")
             if os.path.exists(p)), None)
if path is None:
    sys.exit(0)
try:
    import tomllib
except ModuleNotFoundError:
    refuse("python3 with tomllib (3.11+) is required to inspect storage.conf")
try:
    # Podman's decoder accepts a byte-order mark; utf-8-sig matches it.
    parsed = tomllib.loads(open(path, encoding="utf-8-sig").read())
except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
    refuse(f"cannot read {path}: {error}")

def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)

def table(parent, name):
    found = [v for k, v in parent.items() if k.lower() == name]
    if len(found) > 1:
        refuse(f"{path}: [{name}] appears under more than one spelling")
    if found and not isinstance(found[0], dict):
        refuse(f"{path}: [{name}] is not a table")
    return found[0] if found else {}

storage = table(parsed, "storage")
options = table(storage, "options")
# Go's expansion: ${NAME}, $NAME, or a single other character after
# the $ (so $1HOME is $1 plus literal HOME, and $1 is empty on both
# sides). Podman replaces the literal $UID before any of it.
reference = re.compile(r"\$\{([^}]+)\}|\$([A-Za-z_][A-Za-z0-9_]*)|\$(.)")
known = ("driver", "driver_priority", "graphroot", "runroot",
         "rootless_storage_path", "imagestore", "transient_store")
scanned = [v for k, v in storage.items() if k.lower() in known]
scanned.append(options)
for value in strings(scanned):
    for match in reference.finditer(value.replace("$UID", uid)):
        name = match.group(1) or match.group(2)
        if name is not None and name not in canonical:
            refuse(f"{path} references ${name}, which only the session "
                   "could supply; the consumer doesn't set it, so the "
                   "store wouldn't be the same while validating")

def expand(value):
    return reference.sub(
        lambda m: canonical.get(m.group(1) or m.group(2), ""),
        value.replace("$UID", uid))
paths = {}
for key, value in storage.items():
    if key.lower() in ("graphroot", "rootless_storage_path",
                       "imagestore", "runroot"):
        if key.lower() in paths:
            refuse(f"{path}: storage.{key.lower()} appears under "
                   "more than one spelling")
        paths[key.lower()] = [value]
for key, value in options.items():
    if key.lower() == "additionalimagestores":
        paths["additionalimagestores"] = (
            value if isinstance(value, list) else [value])
# Only keys that can apply rootless, probed against podman 5.8.5: a
# user graphroot beats rootless_storage_path, and a system graphroot
# and runroot describe the rootful store a rootless host never reads.
if path == f"{home}/.config/containers/storage.conf":
    if paths.get("graphroot", [""])[0]:
        paths.pop("rootless_storage_path", None)
else:
    paths.pop("graphroot", None)
    paths.pop("runroot", None)
for key, values in paths.items():
    for value in values:
        if not isinstance(value, str):
            refuse(f"{path}: storage.{key} is not a string")
        if value and not os.path.isabs(expand(value)):
            refuse(f"{path}: storage.{key} is {value!r}, which is not "
                   "absolute; podman would resolve it against the "
                   "working directory")
PY

run_podman() {
    env -i "${canonical_env[@]}" podman "$@"
}
read -r graph_root < <(run_podman info --format '{{.Store.GraphRoot}}') || {
    echo "build-composed-images: podman is unavailable" >&2
    exit 2
}
echo "build-composed-images: podman store $graph_root"

runner=()
if command -v with-proxy >/dev/null 2>&1; then
    runner=(with-proxy)
fi
NIX=(nix --extra-experimental-features "nix-command flakes")

# image short name -> receipt file. The loaded digest must equal the
# receipt or the host is not provisioned for that family.
names=(mini mini-python mini-runner mini-crypto mini-suite)

receipt_field() {
    # $1 receipt file, $2 dotted field without leading dot (jq-style,
    # only image.manifest_digest / image.reference are used).
    python3 - "$1" "$2" <<'PY'
import json, sys
value = json.load(open(sys.argv[1]))
for part in sys.argv[2].split("."):
    value = value[part]
print(value)
PY
}

check_only=0
if [[ ${1:-} == --check ]]; then
    check_only=1
elif [[ $# -ne 0 ]]; then
    echo "usage: build-composed-images.sh [--check]" >&2
    exit 2
fi

for short in "${names[@]}"; do
    receipt="$HERE/images/$short.json"
    if [[ ! -f "$receipt" ]]; then
        echo "build-composed-images: missing receipt $receipt" >&2
        exit 1
    fi
    reference=$(receipt_field "$receipt" image.reference)
    if ((check_only == 0)); then
        out=(
            "${runner[@]}"
            "${NIX[@]}" build --no-link --print-out-paths
            --option sandbox true
            ".#hermeticImages.x86_64-linux.$short"
        )
        echo "build-composed-images: building $short"
        out_path=$(cd "$HERE" && "${out[@]}")
        echo "build-composed-images: loading $reference from $out_path (RepoTags verified by digest check below; never over hermit-hermetic-validate)"
        run_podman load -i "$out_path" >/dev/null
    fi
    if ! run_podman image exists "$reference"; then
        echo "build-composed-images: image $reference is not present locally" >&2
        exit 1
    fi
    loaded=$(run_podman image inspect "$reference" --format '{{.Digest}}')
    recorded=$(receipt_field "$receipt" image.manifest_digest)
    if [[ "$loaded" != "$recorded" ]]; then
        echo "build-composed-images: loaded digest $loaded != receipt $recorded for $short" >&2
        exit 1
    fi
    echo "build-composed-images: OK $short $loaded"
done
echo "build-composed-images: all ${#names[@]} composed images present by exact digest"
