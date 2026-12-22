#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Red twins for check-linuxemu-graph.rs (Slice 1 of the LinuxEmu
# modularity restart): the gate is worth nothing unless it can be seen
# to refuse. Each case is a real run of the checker, which reads the
# resolved graph (cargo metadata + TOML-parsed lockfiles), so manifest
# formatting games cannot slip it.
#
#   1. today's graph passes with no debt in any scope, and a judged
#      Buck closure names a nonzero root and label count, so a silent
#      Buck leg can't pass as a clean one
#   2. a planted reverie-linuxemu-ext-* path dependency refuses
#   3. features on their own line (spread table) refuses [seat bypass a]
#   4. a multiline renamed key (package = "...") refuses [seat bypass b]
#   5. an expired planted allow-until refuses a planted
#      reverie-procfs, while the real graph passes with none flagged
#      at a date past every entry it used to carry
#   6. the same planted extension under a Sapling (sl) scope refuses
#   7. a directory under no VCS errors closed (rc 2), never guesses
#   8. an Eden-shaped Sapling checkout nested in an outer git repo is
#      audited at the inner root even though bare `sl root` escapes
#   9. with sl removed from PATH, git controls still refuse a planted
#      extension and Sapling controls are named, counted skips
#  10. buck2 closure labels are judged (fake buck2 over a Sapling
#      fbcode fixture): kind-derived roots incl. a NEW primary, a
#      denied label as Buck expands it from variables/concatenation/
#      select()/macros/.bzl data refuses; a clean closure (incl.
#      reverie-proc-grammar) passes; the excluded harness root
#      re-joins loudly once its closure evaluates
#  11. buck2 missing / failing / empty closure, a closure missing a
#      queried root, and one without the exact LinuxEmu core label
#      (a sibling or subpackage carrying its name included), each
#      fail closed (rc 2)
#  12. a default `dep:<name>` activation does not hide a distinct
#      same-named non-default feature
# Sapling twins are skipped only when sl is absent; every skip is
# named and counted in the final summary, never silent.
#
# Exit: 0 all twins behave, 1 a twin misbehaved, 2 environment error.
set -uo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)
readonly SCRIPT_DIR REPO_ROOT
readonly CHECKER="$SCRIPT_DIR/check-linuxemu-graph.rs"

failures=0
skips=0
note() { echo "  $*"; }
fail() { echo "check-linuxemu-graph-test.sh: FAIL — $*" >&2; failures=$((failures + 1)); }
skip() { skips=$((skips + 1)); echo "  SKIP (counted): $*"; }
RUST_SCRIPT_BIN=$(command -v rust-script || true)

[[ -f $CHECKER ]] || { echo "missing $CHECKER" >&2; exit 2; }
[[ -n $RUST_SCRIPT_BIN ]] || { echo "rust-script not on PATH" >&2; exit 2; }
command -v cargo >/dev/null 2>&1 || { echo "cargo not on PATH" >&2; exit 2; }
# Twins 9 and 11 run the checker under a PATH narrowed to a few tools. That
# PATH must narrow what the CHECKER finds, not what runs it: the validation
# graph's rust-script is ci/rust-script-bin/rust-script, a bash shim over a
# prepared binary that itself needs bash, realpath, dirname and awk, and under
# the narrowed PATH it died with "/usr/bin/env: 'bash': No such file or
# directory". Resolve the prepared binary once; a plain rust-script install
# has no --resolve-optional, keeps compiling the source (the narrowed PATH
# carries cargo and rustc for it), and is run as before.
CHECKER_CMD=("$RUST_SCRIPT_BIN" "$CHECKER")
if prepared=$("$RUST_SCRIPT_BIN" --resolve-optional "$CHECKER" 2>/dev/null) \
    && [[ -x $prepared ]]; then
    CHECKER_CMD=("$prepared")
fi

# A judged Buck closure, by the counts the checker itself reports:
# at least one kind-derived root and at least one label. The checker
# itself also requires every queried root and the exact core label
# in the closure (twins 10 and 11), so what the counts add here is
# only that the real run's PASS line names a Buck leg it took. No
# witness proves a buck2 that exits 0 returned every leaf, and
# these twins don't claim one does.
buck_closure_is_nonempty() { # output
    local counts roots labels
    counts=$(grep -oE 'Buck closure via buck2 uquery: [0-9]+ kind-derived roots, [0-9]+ labels;' <<<"$1" || true)
    [[ -n $counts ]] || return 1
    roots=${counts#*uquery: }; roots=${roots%% *}
    labels=${counts##*roots, }; labels=${labels%% *}
    ((roots > 0 && labels > 0))
}
# The PASS line's debt summary, delimited so 10 can't read as 0, and
# tied to the flagged lines actually printed.
debt_summary_matches() { # output expected-count
    local summary count
    summary=$(grep -oE '; [0-9]+ flagged allow-until debt\)\.$' <<<"$1" || true)
    [[ -n $summary ]] || return 1
    count=${summary#; }; count=${count%% *}
    [[ $count == "$(grep -c '^FLAGGED' <<<"$1" || true)" ]] || return 1
    [[ $count == "$2" ]]
}

echo "twin 1: today's graph passes with no debt, and a judged Buck closure is nonempty"
OUT=$("${CHECKER_CMD[@]}" --repo-root "$REPO_ROOT" 2>&1); RC=$?
# Scope comes from the checker's own Buck note. No scope may carry
# allowed debt any more: the pin advance removed the extension from
# the Cargo legs, and Detcore's KVM maps rendering removed the
# registration that put it in the Buck closure. Where Buck is judged,
# the closure must also be nonempty by its own counts.
if grep -q "; Buck closure via buck2 uquery: " <<<"$OUT"; then REAL_SCOPE=buck
elif grep -q "; git scope: Buck graph witnessed by Cargo legs; buck2 closure runs under Sapling;" <<<"$OUT"; then REAL_SCOPE=cargo
elif grep -q "; Sapling scope outside the fbcode cell: no Buck closure to query;" <<<"$OUT"; then REAL_SCOPE=cargo
else REAL_SCOPE=unrecognized; fi
if ((RC != 0)); then fail "real graph rc=$RC (want 0): $OUT";
elif [[ $REAL_SCOPE == unrecognized ]]; then fail "the checker named no recognized scope: $OUT";
elif ! debt_summary_matches "$OUT" 0 || grep -q "^FLAGGED" <<<"$OUT"; then
    fail "the real graph carries allowed debt again: $OUT";
elif [[ $REAL_SCOPE == buck ]] && ! buck_closure_is_nonempty "$OUT"; then
    fail "Buck closure judged without a nonzero root and label count: $OUT";
else note "ok (rc=0, $REAL_SCOPE scope carries no debt)"; fi

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir -p "$scratch/scripts"
cp "$SCRIPT_DIR/linuxemu-graph-deny.txt" "$scratch/scripts/"
# The twins below need expiring debt to judge, and the live list
# carries none, so the fixture plants its own in its copy. Every
# fixture run that depends on the date names one outright, which
# keeps the twins right after 2026-12-31 instead of expiring with
# the debt they plant.
cat >> "$scratch/scripts/linuxemu-graph-deny.txt" <<'PLANTED'
allow-until reverie-procfs 2026-12-31 planted twin debt
allow-until reverie-linuxemu-ext-procfs 2026-12-31 planted twin debt
PLANTED

# make_ws <consumer-dep-toml> <stub-name> <stub-extra-toml>
make_ws() {
    rm -rf "$scratch/repo"
    mkdir -p "$scratch/repo/consumer/src" "$scratch/repo/stub/src"
    printf '[workspace]\nmembers = ["consumer", "stub"]\nresolver = "2"\n' \
        > "$scratch/repo/Cargo.toml"
    printf '[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\n%s\n' "$1" \
        > "$scratch/repo/consumer/Cargo.toml"
    printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\n%s\n' "$2" "$3" \
        > "$scratch/repo/stub/Cargo.toml"
    : > "$scratch/repo/consumer/src/lib.rs"
    : > "$scratch/repo/stub/src/lib.rs"
    (cd "$scratch/repo" && cargo generate-lockfile --offline) >/dev/null 2>&1 \
        || { echo "fixture generate-lockfile failed" >&2; exit 2; }
    git -C "$scratch/repo" init -q && git -C "$scratch/repo" add -A
}

expect_refuse() { # label
    OUT=$(rust-script "$CHECKER" --repo-root "$scratch/repo" \
        --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
        --skip-negative-control 2>&1); RC=$?
    if ((RC == 1)) && grep -q "REFUSE" <<<"$OUT"; then note "ok ($1 refused)";
    else fail "$1: rc=$RC (want 1 REFUSE): $OUT"; fi
}

echo "twin 2: planted extension package refuses"
make_ws 'reverie-linuxemu-ext-demo = { path = "../stub" }' reverie-linuxemu-ext-demo ''
expect_refuse "ext path dep"

echo "twin 3: features on their own line refuses (seat bypass a)"
make_ws 'reverie-linuxemu = {
    path = "../stub",
    features = [
        "test-support",
    ],
}' reverie-linuxemu '[features]
default = []
test-support = []'
expect_refuse "features own line"

echo "twin 4: multiline renamed key refuses (seat bypass b)"
make_ws 'renamed = {
    package =
        "reverie-linuxemu-ext-demo",
    path = "../stub",
}' reverie-linuxemu-ext-demo ''
expect_refuse "renamed multiline"

echo "twin 5: expired allow-until refuses a planted reverie-procfs, naming it EXPIRED"
make_ws 'reverie-procfs = { path = "../stub" }' reverie-procfs ''
OUT=$(rust-script "$CHECKER" --repo-root "$scratch/repo" \
    --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
    --today 2027-06-01 --skip-negative-control 2>&1); RC=$?
if ((RC == 1)) && grep -q "reverie-procfs" <<<"$OUT" && grep -q "EXPIRED" <<<"$OUT";
then note "ok (expired allow refuses)";
else fail "expiry twin: rc=$RC (want 1, naming reverie-procfs EXPIRED): $OUT"; fi

# No --skip-negative-control here: the checker's own controls are
# part of what a future date mustn't break, since they once borrowed
# the live debt and failed closed the day it expired.
echo "twin 5b: today's real graph, controls included, passes past 2026-12-31"
OUT=$("${CHECKER_CMD[@]}" --repo-root "$REPO_ROOT" \
    --today 2027-06-01 2>&1); RC=$?
if ((RC != 0)) || ! debt_summary_matches "$OUT" 0 || grep -q "^FLAGGED" <<<"$OUT"; then
    fail "debt-free real graph past the old deadline: rc=$RC (want 0, none flagged): $OUT";
elif [[ $REAL_SCOPE == buck ]] && ! buck_closure_is_nonempty "$OUT"; then
    fail "Buck closure judged without a nonzero root and label count past the old deadline: $OUT";
else note "ok (no debt in $REAL_SCOPE scope, so the old deadline has nothing to expire)"; fi

echo "twin 6: planted extension under Sapling scope refuses"
make_ws 'reverie-linuxemu-ext-demo = { path = "../stub" }' reverie-linuxemu-ext-demo ''
if command -v sl >/dev/null 2>&1; then
    rm -rf "$scratch/repo/.git"
    (cd "$scratch/repo" && sl init >/dev/null 2>&1 && sl add >/dev/null 2>&1) \
        || { echo "sl fixture setup failed" >&2; exit 2; }
    expect_refuse "ext under sl"
else
    skip "twin 6 planted extension under Sapling scope requires sl, which is absent"
fi

echo "twin 7: no VCS at all errors closed (rc 2)"
rm -rf "$scratch/novcs"; mkdir -p "$scratch/novcs"
printf '[[package]]\nname = "reverie-procfs"\nversion = "0.5.7"\n' > "$scratch/novcs/Cargo.lock"
OUT=$(rust-script "$CHECKER" --repo-root "$scratch/novcs" \
    --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
    --skip-negative-control 2>&1); RC=$?
if ((RC == 2)) && grep -q "CHECKER ERROR" <<<"$OUT"; then note "ok (unknown VCS rc=2)";
else fail "no-VCS twin: rc=$RC (want 2 CHECKER ERROR): $OUT"; fi

echo "twin 8: nested Eden-shaped Sapling checkout selects the inner root"
if command -v sl >/dev/null 2>&1; then
    rm -rf "$scratch/nested"
    outer="$scratch/nested/outer"
    inner="$outer/inner"
    audit="$inner/audit"
    mkdir -p "$audit/consumer/src" "$audit/stub/src" "$scratch/nested/eden-marker"
    printf '[[package]]\nname = "reverie-linuxemu-ext-demo"\nversion = "0.0.0"\n' \
        > "$outer/Cargo.lock"
    printf '[workspace]\nmembers = ["consumer", "stub"]\nresolver = "2"\n' \
        > "$audit/Cargo.toml"
    printf '[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\nstub = { path = "../stub" }\n' \
        > "$audit/consumer/Cargo.toml"
    printf '[package]\nname = "stub"\nversion = "0.0.0"\nedition = "2021"\n' \
        > "$audit/stub/Cargo.toml"
    : > "$audit/consumer/src/lib.rs"
    : > "$audit/stub/src/lib.rs"
    ln -s "$scratch/nested/eden-marker" "$audit/.eden"
    if ! git -C "$outer" init -q || ! git -C "$outer" add Cargo.lock; then
        echo "nested fixture outer git setup failed" >&2; exit 2;
    fi
    (cd "$inner" && sl init . >/dev/null 2>&1) \
        || { echo "nested fixture inner sl setup failed" >&2; exit 2; }
    (cd "$audit" && cargo generate-lockfile --offline >/dev/null 2>&1) \
        || { echo "nested fixture generate-lockfile failed" >&2; exit 2; }
    (cd "$inner" && sl -R . add >/dev/null 2>&1) \
        || { echo "nested fixture inner sl add failed" >&2; exit 2; }
    bare_root=$(cd "$audit" && sl root 2>&1) || bare_root="sl-root-failed"
    outer_real=$(cd "$outer" && pwd -P)
    if [[ $bare_root != "$outer_real" ]]; then
        fail "nested fixture did not reproduce Eden escape: bare sl root=$bare_root, want outer $outer_real"
    else
        OUT=$(rust-script "$CHECKER" --repo-root "$audit" \
            --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
            --skip-negative-control 2>&1); RC=$?
        if ((RC == 0)) && grep -q "^PASS" <<<"$OUT"; then
            note "ok (bare sl root escaped to outer; checker audited inner clean workspace)"
        else
            fail "nested Eden escape: rc=$RC (want 0 PASS from inner scope): $OUT"
        fi
    fi
else
    skip "twin 8 nested Eden-shaped Sapling checkout requires sl, which is absent"
fi

echo "twin 9: git-only PATH still runs git controls and counts Sapling skips"
make_ws 'reverie-linuxemu-ext-demo = { path = "../stub" }' reverie-linuxemu-ext-demo ''
fakebin="$scratch/fakebin"
mkdir -p "$fakebin"
for tool in git cargo rustc rustup cc gcc ld ar ranlib sh env; do
    tool_path=$(command -v "$tool" || true)
    [[ -n $tool_path ]] && ln -s "$tool_path" "$fakebin/$tool"
done
if [[ -x $fakebin/sl ]]; then
    fail "git-only PATH fixture unexpectedly contains sl"
else
    OUT=$(env PATH="$fakebin" "${CHECKER_CMD[@]}" --repo-root "$scratch/repo" \
        --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" 2>&1); RC=$?
    if ((RC == 1)) && grep -q "REFUSE" <<<"$OUT" \
        && grep -q "SKIP SUMMARY (counted): 2 Sapling negative control(s)" <<<"$OUT"; then
        note "ok (git controls refused ext; Sapling controls counted as skipped)"
    else
        fail "git-only PATH: rc=$RC (want 1 REFUSE with counted Sapling skips): $OUT"
    fi
fi

echo "twin 10: buck2 closure labels judged (fake buck2, Sapling fbcode fixture)"
if command -v sl >/dev/null 2>&1; then
    buckroot="$scratch/buckrepo"
    buckaudit="$buckroot/fbcode/hermetic_infra/hermit"
    rm -rf "$buckroot"
    mkdir -p "$buckaudit/consumer/src" "$buckaudit/stub/src" "$scratch/buckbin"
    printf '[workspace]\nmembers = ["consumer", "stub"]\nresolver = "2"\n' \
        > "$buckaudit/Cargo.toml"
    printf '[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\nstub = { path = "../stub" }\n' \
        > "$buckaudit/consumer/Cargo.toml"
    printf '[package]\nname = "stub"\nversion = "0.0.0"\nedition = "2021"\n' \
        > "$buckaudit/stub/Cargo.toml"
    : > "$buckaudit/consumer/src/lib.rs"
    : > "$buckaudit/stub/src/lib.rs"
    (cd "$buckaudit" && cargo generate-lockfile --offline >/dev/null 2>&1) \
        || { echo "buck fixture generate-lockfile failed" >&2; exit 2; }
    (cd "$buckroot" && sl init . >/dev/null 2>&1 && sl -R . add >/dev/null 2>&1) \
        || { echo "buck fixture sl setup failed" >&2; exit 2; }
    cat > "$scratch/buckbin/buck2" <<'FAKEBUCK'
#!/usr/bin/env bash
# Recorded-output buck2 stand-in. Modes via env:
#   BUCK_FIXTURE_KIND     file printed for the kind() root query
#   BUCK_FIXTURE_LABELS   file printed for deps(set(...))
#   BUCK_FIXTURE_EXCLUDED ok|fail for the excluded-root probe
#   BUCK_FIXTURE_MODE     ok|fail|empty (overall deps behaviour)
expr="${@: -1}"
case "$expr" in
    deps\(set\(*)
        # First, because a re-joined excluded root is one of the set's
        # roots, and matching its name first would answer the whole
        # closure query with the probe's one label.
        case "${BUCK_FIXTURE_MODE:-ok}" in
            fail) exit 3 ;;
            empty) ;;
            *) cat "$BUCK_FIXTURE_LABELS" ;;
        esac ;;
    *validate-test-hermit-integration*)
        [[ ${BUCK_FIXTURE_EXCLUDED:-fail} == ok ]]             && echo 'fbcode//hermetic_infra/hermit/hermit-cli:validate'             || exit 3 ;;
    kind\(*)
        [[ ${BUCK_FIXTURE_MODE:-ok} == fail ]] && exit 3
        cat "$BUCK_FIXTURE_KIND" ;;
    *) exit 3 ;;
esac
FAKEBUCK
    chmod +x "$scratch/buckbin/buck2"
    # Kind-derived roots, including a primary that did not exist when
    # the checker was written (hermit-newtool): derivation must pick
    # it up without a checker edit.
    printf '%s\n' \
        'fbcode//hermetic_infra/hermit/hermit-cli:hermit' \
        'fbcode//hermetic_infra/hermit/hermit-cli:libhermit' \
        'fbcode//hermetic_infra/hermit/hermit-cli:hermit-newtool' \
        'fbcode//hermetic_infra/hermit/hermit-cli:integration-cli' \
        > "$scratch/kind-roots.txt"
    # A clean closure in the shape deps(set(...)) actually returns:
    # its own roots, plus what they reach. The fixture used to list
    # Reverie labels disjoint from the roots, a closure Buck can't
    # produce, which is why no twin could see a missing root.
    cat "$scratch/kind-roots.txt" > "$scratch/labels-clean.txt"
    printf '%s\n' \
        'fbcode//hermetic_infra/reverie:reverie-linuxemu' \
        'fbcode//hermetic_infra/reverie:reverie-procfs' \
        'fbcode//hermetic_infra/reverie:reverie-ptrace' \
        'fbcode//hermetic_infra/reverie:reverie-proc-grammar' \
        >> "$scratch/labels-clean.txt"
    run_buck_fixture() { # labels-file excluded-mode buck-mode [checker args...]
        OUT=$(BUCK_FIXTURE_KIND="$scratch/kind-roots.txt" \
            BUCK_FIXTURE_LABELS="$1" BUCK_FIXTURE_EXCLUDED="$2" \
            BUCK_FIXTURE_MODE="$3" \
            env PATH="$scratch/buckbin:$PATH" \
            rust-script "$CHECKER" --repo-root "$buckaudit" \
            --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
            --skip-negative-control --today 2026-12-31 "${@:4}" 2>&1); RC=$?
    }
    run_buck_fixture "$scratch/labels-clean.txt" fail ok
    if ((RC == 0)) && grep -q "Buck closure via buck2 uquery" <<<"$OUT" \
        && grep -q "excluded (closure not evaluatable" <<<"$OUT"; then
        note "ok (clean buck closure passes, procfs flagged, proc-grammar accepted)"
    else
        fail "buck clean closure: rc=$RC (want 0 PASS with buck note): $OUT"
    fi
    for form in variable concatenation select macro bzl-data new-primary; do
        cp "$scratch/labels-clean.txt" "$scratch/labels-denied.txt"
        echo 'fbcode//hermetic_infra/reverie:reverie-linuxemu-ext-demo' \
            >> "$scratch/labels-denied.txt"
        run_buck_fixture "$scratch/labels-denied.txt" fail ok
        if ((RC == 1)) && grep -q "REFUSE" <<<"$OUT"; then
            note "ok (buck closure refuses $form-expanded denied edge)"
        else
            fail "buck closure $form: rc=$RC (want 1 REFUSE): $OUT"
        fi
    done
    # The extension under its current name, independently of the older
    # procfs closure above: flagged on the planted expiry date,
    # refused past it.
    sed 's/:reverie-procfs$/:reverie-linuxemu-ext-procfs/' \
        "$scratch/labels-clean.txt" > "$scratch/labels-extension.txt"
    run_buck_fixture "$scratch/labels-extension.txt" fail ok
    if ((RC == 0)) && grep -q "^FLAGGED.*reverie-linuxemu-ext-procfs at buck2" <<<"$OUT"; then
        note "ok (buck closure flags the extension by its current name)"
    else
        fail "buck extension closure: rc=$RC (want 0 flagging the extension): $OUT"
    fi
    run_buck_fixture "$scratch/labels-extension.txt" fail ok --today 2027-06-01
    if ((RC == 1)) && grep -q "reverie-linuxemu-ext-procfs at buck2 .*EXPIRED" <<<"$OUT"; then
        note "ok (buck closure extension refuses past 2026-12-31)"
    else
        fail "buck expiry: rc=$RC (want 1 naming the extension EXPIRED): $OUT"
    fi
    # The umbrella by name, so deleting its one deny line turns a
    # twin red rather than passing unnoticed.
    cp "$scratch/labels-clean.txt" "$scratch/labels-umbrella.txt"
    echo 'fbcode//hermetic_infra/reverie:reverie-linuxemu-full' \
        >> "$scratch/labels-umbrella.txt"
    run_buck_fixture "$scratch/labels-umbrella.txt" fail ok
    if ((RC == 1)) && grep -q "reverie-linuxemu-full" <<<"$OUT"; then
        note "ok (buck closure refuses the umbrella)"
    else
        fail "buck umbrella closure: rc=$RC (want 1 naming the umbrella): $OUT"
    fi
    # A re-joined harness is a queried root like any other, so its
    # closure carries it too.
    cp "$scratch/labels-clean.txt" "$scratch/labels-rejoined.txt"
    echo 'fbcode//hermetic_infra/hermit/hermit-cli:validate-test-hermit-integration' \
        >> "$scratch/labels-rejoined.txt"
    run_buck_fixture "$scratch/labels-rejoined.txt" ok ok
    if ((RC == 0)) && grep -q "RE-JOINED" <<<"$OUT"; then
        note "ok (excluded harness root re-joins loudly once evaluatable)"
    else
        fail "buck rejoin: rc=$RC (want 0 PASS with RE-JOINED): $OUT"
    fi
else
    skip "twin 10 buck2 closure judging requires sl, which is absent"
fi

echo "twin 11: buck2 missing / failing / empty / rootless / coreless closure fail closed (rc 2)"
if command -v sl >/dev/null 2>&1; then
    fakebin="$scratch/fakebin"
    OUT=$(BUCK_FIXTURE_KIND="$scratch/kind-roots.txt" \
        BUCK_FIXTURE_LABELS="$scratch/labels-clean.txt" \
        env PATH="$fakebin" "${CHECKER_CMD[@]}" \
        --repo-root "$buckaudit" \
        --deny-file "$scratch/scripts/linuxemu-graph-deny.txt" \
        --skip-negative-control 2>&1); RC=$?
    if ((RC == 2)) && grep -q "CHECKER ERROR" <<<"$OUT"; then
        note "ok (buck2 missing rc=2)"
    else
        fail "buck2 missing: rc=$RC (want 2 CHECKER ERROR): $OUT"
    fi
    run_buck_fixture "$scratch/labels-clean.txt" fail fail
    if ((RC == 2)) && grep -q "CHECKER ERROR" <<<"$OUT"; then
        note "ok (buck2 failing rc=2)"
    else
        fail "buck2 failing: rc=$RC (want 2 CHECKER ERROR): $OUT"
    fi
    run_buck_fixture "$scratch/labels-clean.txt" fail empty
    if ((RC == 2)) && grep -q "CHECKER ERROR" <<<"$OUT"; then
        note "ok (buck2 empty closure rc=2)"
    else
        fail "buck2 empty closure: rc=$RC (want 2 CHECKER ERROR): $OUT"
    fi
    # The core present and a queried root missing: the one-label
    # closure that used to pass, in its smallest honest form. The
    # error names the root it didn't get back.
    grep -v ':hermit-newtool$' "$scratch/labels-clean.txt" \
        > "$scratch/labels-rootless.txt"
    run_buck_fixture "$scratch/labels-rootless.txt" fail ok
    if ((RC == 2)) && grep -q "missing 1 queried root(s): fbcode//hermetic_infra/hermit/hermit-cli:hermit-newtool" <<<"$OUT"; then
        note "ok (buck2 closure missing a queried root rc=2, by name)"
    else
        fail "buck2 rootless closure: rc=$RC (want 2 naming the missing root): $OUT"
    fi
    run_buck_fixture "$scratch/labels-clean.txt" ok ok
    if ((RC == 2)) && grep -q "validate-test-hermit-integration" <<<"$OUT"; then
        note "ok (re-joined harness missing from its closure rc=2)"
    else
        fail "buck2 rejoin without the harness: rc=$RC (want 2 naming it): $OUT"
    fi
    grep -v ':reverie-linuxemu$' "$scratch/labels-clean.txt" \
        > "$scratch/labels-coreless.txt"
    run_buck_fixture "$scratch/labels-coreless.txt" fail ok
    if ((RC == 2)) && grep -q "doesn't contain fbcode//hermetic_infra/reverie:reverie-linuxemu" <<<"$OUT"; then
        note "ok (buck2 closure without the core rc=2)"
    else
        fail "buck2 coreless closure: rc=$RC (want 2 naming the missing core): $OUT"
    fi
    # The witness is the exact package and target, not the broad
    # reading the deny judge uses: neither a sibling package nor a
    # Reverie subpackage carrying the core's name satisfies it.
    for impostor in \
        'fbcode//hermetic_infra/reverie-evil:reverie-linuxemu' \
        'fbcode//hermetic_infra/reverie/some-test:reverie-linuxemu'; do
        cp "$scratch/labels-coreless.txt" "$scratch/labels-impostor.txt"
        echo "$impostor" >> "$scratch/labels-impostor.txt"
        run_buck_fixture "$scratch/labels-impostor.txt" fail ok
        if ((RC == 2)) && grep -q "doesn't contain fbcode//hermetic_infra/reverie:reverie-linuxemu" <<<"$OUT"; then
            note "ok (buck2 closure with only $impostor rc=2)"
        else
            fail "buck2 impostor core $impostor: rc=$RC (want 2): $OUT"
        fi
    done
else
    skip "twin 11 buck2 fail-closed paths require sl, which is absent"
fi

echo "twin 12: default dep: activation does not hide same-named feature"
rm -rf "$scratch/repo"
mkdir -p "$scratch/repo/consumer/src" "$scratch/repo/stub/src" "$scratch/repo/procfsdep/src"
printf '[workspace]\nmembers = ["consumer", "stub", "procfsdep"]\nresolver = "2"\n' \
    > "$scratch/repo/Cargo.toml"
printf '[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\nreverie-linuxemu = { path = "../stub", features = ["procfs"] }\n' \
    > "$scratch/repo/consumer/Cargo.toml"
printf '[package]\nname = "reverie-linuxemu"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\nprocfs = { path = "../procfsdep", optional = true }\n[features]\ndefault = ["dep:procfs"]\nprocfs = []\n' \
    > "$scratch/repo/stub/Cargo.toml"
printf '[package]\nname = "procfs"\nversion = "0.0.0"\nedition = "2021"\n' \
    > "$scratch/repo/procfsdep/Cargo.toml"
: > "$scratch/repo/consumer/src/lib.rs"
: > "$scratch/repo/stub/src/lib.rs"
: > "$scratch/repo/procfsdep/src/lib.rs"
(cd "$scratch/repo" && cargo generate-lockfile --offline >/dev/null 2>&1) \
    || { echo "feature-collision fixture generate-lockfile failed" >&2; exit 2; }
git -C "$scratch/repo" init -q && git -C "$scratch/repo" add -A
expect_refuse "dep: collision feature"

if ((failures > 0)); then
    echo "check-linuxemu-graph-test.sh: $failures twin(s) misbehaved, $skips named Sapling skip(s)" >&2
    exit 1
fi
echo "check-linuxemu-graph-test.sh: all twins pass ($skips named Sapling skip(s))"
