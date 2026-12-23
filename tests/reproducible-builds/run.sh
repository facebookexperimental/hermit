#!/usr/bin/env bash
set -euo pipefail
command -v python3 >/dev/null 2>&1 || { printf 'python3 is required to read Cargo artifact report\n' >&2; exit 1; }

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/../.." && pwd)
fixture="$script_dir/build-time-0.1.3"
hermit_bin=${HERMIT_BIN:-"$repo_root/target/release/hermit"}
artifact_dir="$fixture/target/reproducible-builds"

if [[ ! -x "$hermit_bin" ]]; then
    printf 'Hermit binary not found: %s\n' "$hermit_bin" >&2
    printf 'Build it with: cargo build --release -p hermit-run --bin hermit\n' >&2
    exit 1
fi

pinned_channel=$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' "$repo_root/rust-toolchain.toml" | head -n 1)
if [[ $(rustc --version) != *"$pinned_channel"* ]]; then
    printf "The fixture requires Hermit's pinned rustc (%s).\n" "$pinned_channel" >&2
    exit 1
fi

# Build the immutable proc-macro dependency once. The measured leaf crate is
# compiled separately below so each run expands build_time_utc! afresh.
# The proc macro's path comes from Cargo's own artifact report, and exactly
# one is required. Searching release/deps/ stopped working with Cargo 1.100,
# which has no deps/ directory and puts each unit in
# build/<package>/<hash>/out; taking the first match of a search would also
# accept a stale variant sitting beside the one just built.
messages=$(cargo build --manifest-path "$fixture/Cargo.toml" --release --locked \
    --message-format=json-render-diagnostics)
# shellcheck disable=SC2016  # Python source, not shell expansions.
report='
import json, sys
found = set()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    target = message.get("target") or {}
    if message.get("reason") == "compiler-artifact" and target.get("name") == "build_time" and "proc-macro" in (target.get("kind") or []):
        found.update(name for name in message.get("filenames") or [] if name.endswith(".so"))
print("\n".join(sorted(found)))
'
reported=$(python3 -I -c "$report" <<<"$messages") || {
    echo "cannot read Cargo's artifact report" >&2
    exit 1
}
mapfile -t macros < <(printf '%s' "$reported" | sed '/^$/d')
if ((${#macros[@]} != 1)); then
    printf 'Expected one build-time proc-macro artifact, Cargo reported %d.\n' "${#macros[@]}" >&2
    exit 1
fi
macro=${macros[0]}

mkdir -p "$artifact_dir"
# -Z threads=1 is unstable; the pinned stable compiler accepts it only
# with bootstrap permission, as the E2E fixture already does.
export RUSTC_BOOTSTRAP=1
compile=(
    rustc
    -Z threads=1
    --edition=2021
    --crate-name hermit_repro_build_time
    --crate-type lib
    --emit=obj
    -C opt-level=3
    -L "dependency=$(dirname -- "$macro")"
    --extern "build_time=$macro"
    "$fixture/src/lib.rs"
)

"${compile[@]}" -o "$artifact_dir/native-one.o"
sleep 1
"${compile[@]}" -o "$artifact_dir/native-two.o"

native_one=$(sha256sum "$artifact_dir/native-one.o" | cut -d ' ' -f1)
native_two=$(sha256sum "$artifact_dir/native-two.o" | cut -d ' ' -f1)
if cmp -s "$artifact_dir/native-one.o" "$artifact_dir/native-two.o"; then
    printf 'Native builds unexpectedly matched: %s\n' "$native_one" >&2
    exit 1
fi

"$hermit_bin" run --strict --workdir "$fixture" -- \
    "${compile[@]}" -o "$artifact_dir/hermit-one.o"
"$hermit_bin" run --strict --workdir "$fixture" -- \
    "${compile[@]}" -o "$artifact_dir/hermit-two.o"

hermit_one=$(sha256sum "$artifact_dir/hermit-one.o" | cut -d ' ' -f1)
hermit_two=$(sha256sum "$artifact_dir/hermit-two.o" | cut -d ' ' -f1)
if ! cmp -s "$artifact_dir/hermit-one.o" "$artifact_dir/hermit-two.o"; then
    printf 'Hermit builds differed: %s != %s\n' "$hermit_one" "$hermit_two" >&2
    exit 1
fi

# Pre-create the output so both verification runs observe the same unlink.
: > "$artifact_dir/verified.o"
# The single-quoted variables expand in the guest bash process.
# shellcheck disable=SC2016
"$hermit_bin" run --strict --verify --workdir "$fixture" -- \
    bash -c 'output=$1; shift; rm -f "$output"; "$@" -o "$output"' \
    _ "$artifact_dir/verified.o" "${compile[@]}"

printf 'native-one  %s\n' "$native_one"
printf 'native-two  %s\n' "$native_two"
printf 'hermit-one  %s\n' "$hermit_one"
printf 'hermit-two  %s\n' "$hermit_two"
printf 'PASS: native artifacts differ; strict ptrace Hermit artifacts match.\n'
