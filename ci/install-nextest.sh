#!/usr/bin/env bash
# install-nextest.sh — make a cargo-nextest that meets .config/nextest.toml
# available, for setup.nextest and its quick-super copy.
#
# The node used to compile cargo-nextest from source when its probe failed,
# inside an 80 CPU-second budget that a cold source build cannot meet
# (ci-portable.yml records run 42565076328 killed at 80.5s CPU, still mid
# dependency tree, and that was the smaller 0.9.100). While the repository
# minimum was 0.9.100 the probe passed everywhere, so nobody ran that path.
# The 0.9.151 minimum makes it routine on an old host, so this script stages
# upstream's prebuilt binary instead, the way the workflows do, and checks it
# against the pinned release checksum before anything is installed.
#
# The probe's own diagnostic stays in the log, an untracked binary that
# `cargo install` would refuse to overwrite gets replaced, and the probe runs
# again afterwards: an install that lands somewhere Cargo doesn't search
# first must turn the node red rather than leave it green over the old runner.
set -uo pipefail

readonly VERSION=0.9.154
readonly TARBALL="cargo-nextest-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
readonly TARBALL_SHA256=4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31
readonly DEFAULT_URL="https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${VERSION}/${TARBALL}"

probe() {
    cargo nextest show-config version
}

if probe; then
    exit 0
fi
printf 'install-nextest: the probe above failed; staging cargo-nextest %s\n' "$VERSION" >&2

if [[ $(uname -m) != x86_64 ]]; then
    printf 'install-nextest: no pinned prebuilt binary for %s; run: cargo install cargo-nextest --locked --force --version %s\n' \
        "$(uname -m)" "$VERSION" >&2
    exit 1
fi
command -v curl >/dev/null 2>&1 || {
    printf 'install-nextest: curl is required to fetch %s\n' "$TARBALL" >&2
    exit 1
}

tmp=
rc=
for sig in 1 2 3 13 15; do eval "trap 'exit $((sig + 128))' $sig"; done
trap 'rc=$?; set +e; [[ -n $tmp ]] && rm -rf -- "$tmp"; exit $rc' EXIT
tmp=$(mktemp -d) || exit 1
# The checksum below is the pin, so a mirror or a local file is as good as
# the release URL; tests and offline hosts use that.
url=${HERMIT_NEXTEST_TARBALL_URL:-$DEFAULT_URL}
runner=()
if [[ $url != file://* ]] && command -v with-proxy >/dev/null 2>&1; then
    runner=(with-proxy)
fi
"${runner[@]}" curl -fsSL --max-time 300 -o "$tmp/$TARBALL" "$url" || {
    printf 'install-nextest: cannot fetch %s\n' "$url" >&2
    exit 1
}
actual=$(sha256sum "$tmp/$TARBALL" | cut -d' ' -f1)
if [[ $actual != "$TARBALL_SHA256" ]]; then
    printf 'install-nextest: %s has SHA-256 %s, expected %s; nothing installed\n' \
        "$TARBALL" "$actual" "$TARBALL_SHA256" >&2
    exit 1
fi
tar -xzf "$tmp/$TARBALL" -C "$tmp" || exit 1
[[ -x $tmp/cargo-nextest ]] || {
    printf 'install-nextest: %s holds no executable cargo-nextest\n' "$TARBALL" >&2
    exit 1
}
dest="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p -- "$dest" || exit 1
install -m 0755 -- "$tmp/cargo-nextest" "$dest/cargo-nextest" || exit 1
printf 'install-nextest: installed %s to %s\n' "$VERSION" "$dest/cargo-nextest"

if ! probe; then
    printf 'install-nextest: cargo still does not resolve a nextest that meets the repository minimum after installing %s to %s; check PATH and any install.root in Cargo configuration\n' \
        "$VERSION" "$dest/cargo-nextest" >&2
    exit 1
fi
