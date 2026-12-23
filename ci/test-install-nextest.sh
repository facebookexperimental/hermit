#!/usr/bin/env bash
# Tests for ci/install-nextest.sh that ordinary runs won't reach: a passing
# probe installs nothing, a bad checksum installs nothing and says so, an
# unsupported architecture refuses by name, and a re-probe that still fails
# turns the script red. The real download path needs the pinned release, so
# it runs only when HERMIT_NEXTEST_TEST_TARBALL names a local copy of it.
set -uo pipefail
HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
failures=0
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; failures=$((failures + 1)); }
work=
rc=
for sig in 1 2 3 13 15; do eval "trap 'exit $((sig + 128))' $sig"; done
trap 'rc=$?; set +e; [[ -n $work ]] && rm -rf -- "$work"; exit $rc' EXIT
work=$(mktemp -d) || exit 1
mkdir -p "$work/bin" "$work/cargo/bin"

fake_cargo() { # $1: probe exit code, or "after" to pass once a marker exists
    cat > "$work/bin/cargo" <<EOS
#!/usr/bin/env bash
echo "fake probe diagnostic"
if [[ $1 == after ]]; then [[ -x \$CARGO_HOME/bin/cargo-nextest ]]; exit \$?; fi
exit $1
EOS
    chmod +x "$work/bin/cargo"
}
run_script() {
    env -i PATH="$work/bin:/usr/bin:/bin" HOME="$work/home" CARGO_HOME="$work/cargo" \
        HERMIT_NEXTEST_TARBALL_URL="file://$1" "$HERE/install-nextest.sh" > "$work/out" 2>&1
    echo $?
}
echo not-a-release > "$work/bad.tgz"

fake_cargo 0
rc=$(run_script "$work/bad.tgz")
if [[ $rc == 0 && ! -e $work/cargo/bin/cargo-nextest ]]; then
    pass "a passing probe installs nothing"
else fail "passing probe: rc=$rc"; cat "$work/out"; fi

fake_cargo 92
rc=$(run_script "$work/bad.tgz")
if [[ $rc != 0 && ! -e $work/cargo/bin/cargo-nextest ]] &&
    grep -q "fake probe diagnostic" "$work/out" && grep -q "nothing installed" "$work/out"; then
    pass "a bad checksum installs nothing and keeps the diagnostic"
else fail "bad checksum: rc=$rc"; cat "$work/out"; fi

cat > "$work/bin/uname" <<'EOS'
#!/usr/bin/env bash
echo aarch64
EOS
chmod +x "$work/bin/uname"
rc=$(run_script "$work/bad.tgz")
rm -f "$work/bin/uname"
if [[ $rc != 0 ]] && grep -q "no pinned prebuilt binary for aarch64" "$work/out"; then
    pass "an unsupported architecture refuses by name"
else fail "arch refusal: rc=$rc"; cat "$work/out"; fi

if [[ -n ${HERMIT_NEXTEST_TEST_TARBALL:-} ]]; then
    fake_cargo after
    echo old > "$work/cargo/bin/cargo-nextest"
    chmod +x "$work/cargo/bin/cargo-nextest"
    # The fake probe passes when any binary exists, so remove it first and
    # let the install be what makes the re-probe pass.
    rm -f "$work/cargo/bin/cargo-nextest"
    rc=$(run_script "$HERMIT_NEXTEST_TEST_TARBALL")
    if [[ $rc == 0 && -x $work/cargo/bin/cargo-nextest ]]; then
        pass "the pinned release installs and the re-probe passes"
    else fail "real install: rc=$rc"; cat "$work/out"; fi
    fake_cargo 92
    rc=$(run_script "$HERMIT_NEXTEST_TEST_TARBALL")
    if [[ $rc != 0 ]] && grep -q "still does not resolve" "$work/out"; then
        pass "a re-probe that still fails turns the script red"
    else fail "re-probe refusal: rc=$rc"; cat "$work/out"; fi
else
    echo "skip - real release cases (set HERMIT_NEXTEST_TEST_TARBALL)"
fi
((failures == 0))
