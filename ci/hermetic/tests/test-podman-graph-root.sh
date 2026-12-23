#!/usr/bin/env bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# Both-ways proof for the composed-image store guard.
#
# The guard has to do two things that pull against each other, so this
# asserts both: a host that relocated its Podman store in storage.conf
# provisions normally, in every spelling Podman itself accepts, and a
# session pointed at another store still refuses by name. Hardcoding
# the default passed the second for months while failing the first.
# The first replacement parsed storage.conf itself, and review probes
# against real podman 5.8.5 found that model refusing `$UID`,
# case-variant keys and a byte-order mark while `STORAGE_DRIVER` and
# `STORAGE_OPTS=overlay.imagestore=...` sailed through -- so Podman
# runs under an environment the script constructs now, and most of
# what follows is a planted case for one of those probes.
#
# A fake podman records the environment it was given, which is the
# guarantee itself rather than a proxy for it, and a fake getent
# supplies the password entry the canonical home comes from. The real
# build-composed-images.sh does all the deciding. What the fake can't
# show -- that the installed Podman really resolves these spellings to
# one store -- was probed live and belongs in the test plan, since a
# lint check shouldn't need a Podman store.
set -uo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

# The whole namespace, not known names: a runner carrying some other
# PODMAN_* variable shouldn't turn this red.
while IFS= read -r var; do unset "$var"; done \
    < <(compgen -e | grep -E '^(CONTAINERS?_|CONTAINERS$|STORAGE_|PODMAN_)' || true)
unset XDG_CONFIG_HOME XDG_DATA_HOME MYSTORE TMPDIR

failures=${GRAPH_ROOT_TEST_FAILURES:-0}
check() { # check <description> <condition-result>
    if [[ $2 -eq 0 ]]; then echo "ok   - $1"; else echo "FAIL - $1"; failures=$((failures+1)); fi
}
passes() { [[ $1 -eq 0 ]] && grep -q 'all 5 composed images present' <<<"$2" && echo 0 || { echo "       rc=$1 out: $2" >&2; echo 1; }; }
refuses() { # refuses <rc> <out> <pattern>
    [[ $1 -eq 2 ]] && grep -q "$3" <<<"$2" && echo 0 || { echo "       rc=$1 out: $2" >&2; echo 1; }
}

# Root refuses, and lint itself runs as root inside the pinned
# container -- so check that refusal first, then drop privileges and
# run every other case as an ordinary user rather than skipping them.
if ((EUID == 0)); then
    out=$("$HERE/../build-composed-images.sh" --check 2>&1); rc=$?
    check "root refuses, since sudo would provision the rootful store" \
        "$(refuses "$rc" "$out" 'run rootless, not as root')"
    export GRAPH_ROOT_TEST_FAILURES=$failures GRAPH_ROOT_TEST_WAS_ROOT=1
    exec python3 -c '
import os, sys
for uid in (65534, 1000, 1):
    try:
        os.setgroups([])
    except OSError:
        pass
    try:
        os.setgid(uid); os.setuid(uid); break
    except OSError:
        continue
else:
    sys.exit("test-podman-graph-root: running as root with no non-root uid to drop to, so the other cases cannot run here")
os.execv("/usr/bin/env", ["env", "bash", sys.argv[1]])' "$0"
elif [[ -z ${GRAPH_ROOT_TEST_WAS_ROOT:-} ]] && unshare -Ur true 2>/dev/null; then
    out=$(unshare -Ur "$HERE/../build-composed-images.sh" --check 2>&1); rc=$?
    check "root refuses, since sudo would provision the rootful store" \
        "$(refuses "$rc" "$out" 'run rootless, not as root')"
else
    [[ -n ${GRAPH_ROOT_TEST_WAS_ROOT:-} ]] ||
        echo "skip - root refusal (no user namespace here, and not root)"
fi

work=
rc=
for sig in 1 2 3 13 15; do eval "trap 'exit $((sig + 128))' $sig"; done
trap 'rc=$?; set +e; rm -rf "$work"; exit $rc' EXIT
work=$(mktemp -d) || exit 1
mkdir -p "$work/bin"

cat > "$work/bin/getent" <<'EOF'
#!/usr/bin/env bash
echo "someone:x:$2:100:someone:$FAKE_CANONICAL_HOME:/bin/bash"
EOF
cat > "$work/bin/podman" <<'EOF'
#!/usr/bin/env bash
case "$1 $2" in
    "info --format")
        env > "$HOME/podman-env.txt"
        cat "$HOME/.fake-graph-root" 2>/dev/null ||
            echo "$HOME/.local/share/containers/storage" ;;
    "image exists") exit 0 ;;
    "image inspect") ref=$3; echo "${ref##*@}" ;;
    *) echo "fake podman: unexpected $*" >&2; exit 125 ;;
esac
EOF
chmod +x "$work/bin/getent" "$work/bin/podman"

case_no=0
new_case() { # a fresh canonical home, with a user storage.conf to fill in
    case_no=$((case_no+1))
    home="$work/case$case_no/home"
    mkdir -p "$home/.config/containers"
    user_conf="$home/.config/containers/storage.conf"
}
run_check() { # run_check [env assignments...]
    # HOME is set first so a case can divert it by assigning it again.
    env HOME="$home" FAKE_CANONICAL_HOME="$home" PATH="$work/bin:$PATH" "$@" \
        "$HERE/../build-composed-images.sh" --check 2>&1
}

# ------------------------------------- spellings Podman accepts, allowed --
new_case
printf '[storage]\ndriver = "overlay"\ngraphroot = "%s/elsewhere/storage"\n' "$home" > "$user_conf"
echo "$home/elsewhere/storage" > "$home/.fake-graph-root"
out=$(run_check); rc=$?
check "the relocated host passes --check with all five images" "$(passes "$rc" "$out")"
check "  and the script names the store it used" \
    "$(grep -q "podman store $home/elsewhere/storage" <<<"$out" && echo 0 || echo 1)"

# One file carrying every shape the review probes caught the old
# parser refusing: a BOM, [Storage], GraphRoot, a doubled leading
# slash, $UID with no word boundary, and an imagestore beside it.
# (The imagestore is literal because podman doesn't expand variables
# there at all; it fails closed on ${HOME} in that key, probed live.)
new_case
printf '\xef\xbb\xbf[Storage]\nDriver = "overlay"\nGraphRoot = "//%s/$UIDX/storage"\nImageStore = "%s/img"\n' "$home" "$home" > "$user_conf"
out=$(run_check); rc=$?
check "BOM, case variants, // and \$UIDX all pass, as podman accepts them" "$(passes "$rc" "$out")"

new_case
printf '[storage]\nrootless_storage_path = "/data/$USER/storage"\n' > "$user_conf"
out=$(run_check USER=someone-else); rc=$?
check "\$USER is canonical, even when the session USER lies" "$(passes "$rc" "$out")"
check "  because podman saw the password entry's user, not the session's" \
    "$(grep -qx 'USER=someone' "$home/podman-env.txt" && echo 0 || echo 1)"
check "  and it saw no UID or XDG names the consumer wouldn't set" \
    "$(! grep -qE '^(UID|XDG_CONFIG_HOME|XDG_DATA_HOME|XDG_RUNTIME_DIR)=' "$home/podman-env.txt" && echo 0 || echo 1)"

# The mirror-image hole: exporting more than the consumer sets makes
# provisioning and validation name different stores from one file.
for ref in '${UID}' '$XDG_DATA_HOME' '$XDG_CONFIG_HOME' '$XDG_RUNTIME_DIR'; do
    printf '[storage]\ngraphroot = "%s/%s/storage"\n' "$home" "$ref" > "$user_conf"
    out=$(run_check); rc=$?
    check "a store referencing $ref refuses, since the consumer doesn't set it" \
        "$(refuses "$rc" "$out" "only the session could supply")"
done

new_case
printf '[storage]\ndriver = "overlay"\n' > "$user_conf"
out=$(run_check); rc=$?
check "the ordinary default-store host still passes" "$(passes "$rc" "$out")"

out=$(run_check XDG_CONFIG_HOME="$home/.config//"); rc=$?
check "XDG_CONFIG_HOME with a doubled slash names the same directory" "$(passes "$rc" "$out")"
out=$(run_check XDG_CONFIG_HOME="$home/.config/."); rc=$?
check "  and so does a trailing /." "$(passes "$rc" "$out")"

# ------------------------------------- the constructed environment itself --
new_case
printf '[storage]\ndriver = "overlay"\n' > "$user_conf"
out=$(run_check MYSTORE="$work/session-store" BUILDAH_ISOLATION=chroot \
    TMPDIR="$work/tmp"); rc=$?
check "unrelated session variables don't refuse" "$(passes "$rc" "$out")"
check "  but they don't reach podman either" \
    "$(! grep -qE '^(MYSTORE|BUILDAH_ISOLATION|FAKE_CANONICAL_HOME)=' "$home/podman-env.txt" && echo 0 || echo 1)"
check "  while TMPDIR passes through for load temporaries" \
    "$(grep -qx "TMPDIR=$work/tmp" "$home/podman-env.txt" && echo 0 || echo 1)"
check "  and HOME and LOGNAME are the canonical ones" \
    "$(grep -qx "HOME=$home" "$home/podman-env.txt" &&
       grep -qx 'LOGNAME=someone' "$home/podman-env.txt" && echo 0 || echo 1)"

# ------------------------------------------------- session diversions --
# STORAGE_DRIVER and STORAGE_OPTS are the review's blockers: both move
# the image store under an identical graph root, so no path comparison
# can see them. PODMAN_FUTURE stands in for a variable that doesn't
# exist yet, which a hand-enumerated list couldn't have covered.
for override in STORAGE_DRIVER=vfs \
        "STORAGE_OPTS=overlay.imagestore=$work/img" \
        "CONTAINERS_STORAGE_CONF=$work/session.conf" \
        "CONTAINERS_CONF_OVERRIDE=$work/session.conf" \
        "CONTAINERS_CONF=$work/session.conf" \
        CONTAINER_HOST=ssh://elsewhere \
        CONTAINER_CONNECTION=elsewhere \
        PODMAN_FUTURE_OVERRIDE=1; do
    out=$(run_check "$override"); rc=$?
    check "${override%%=*} refuses by name" \
        "$(refuses "$rc" "$out" "unset ${override%%=*}")"
done

out=$(run_check HOME="$work/diverted"); rc=$?
check "a diverted HOME refuses instead of choosing the store" \
    "$(refuses "$rc" "$out" "HOME=$work/diverted doesn't name $home")"
out=$(run_check XDG_CONFIG_HOME="$work/session-config"); rc=$?
check "a diverted XDG_CONFIG_HOME refuses by name" \
    "$(refuses "$rc" "$out" 'XDG_CONFIG_HOME=.*another podman store')"
out=$(run_check XDG_DATA_HOME="$work/session-data"); rc=$?
check "a diverted XDG_DATA_HOME refuses by name" \
    "$(refuses "$rc" "$out" 'XDG_DATA_HOME=.*another podman store')"

# ------------------------------------------- session-dependent config --
new_case
printf '[storage]\ngraphroot = "$MYSTORE/storage"\n' > "$user_conf"
out=$(run_check MYSTORE="$work/chosen"); rc=$?
check "a store only the session can name refuses, even when it's set" \
    "$(refuses "$rc" "$out" 'references $MYSTORE, which only the session')"

new_case
printf '[storage]\ngraphroot = "%s/storage"\nimagestore = "$HOME/$MYSTORE/img"\n' "$home" > "$user_conf"
out=$(run_check MYSTORE=mine); rc=$?
check "  including in imagestore, which podman info doesn't report" \
    "$(refuses "$rc" "$out" 'references $MYSTORE')"

new_case
printf '[storage.options.overlay]\nmountopt = "$MYSTORE"\n' > "$user_conf"
out=$(run_check MYSTORE=mine); rc=$?
check "  and in driver options, since the scan walks every string" \
    "$(refuses "$rc" "$out" 'references $MYSTORE')"

new_case
printf '[storage]\ngraphroot = "$TMPDIR/storage"\n' > "$user_conf"
out=$(run_check TMPDIR="$work/tmp"); rc=$?
check "TMPDIR doesn't get to name a store, though it passes through" \
    "$(refuses "$rc" "$out" 'references $TMPDIR')"

new_case
printf '[storage]\ngraphroot = "~/tilde/storage"\n' > "$user_conf"
out=$(run_check); rc=$?
check "a relative store refuses, since podman would move it with the caller" \
    "$(refuses "$rc" "$out" 'storage.graphroot is.*not absolute')"

new_case
printf '[storage]\ngraphroot = "%s/storage"\n[storage.options]\nadditionalimagestores = ["relative/img"]\n' "$home" > "$user_conf"
out=$(run_check); rc=$?
check "  and so does a relative additional image store" \
    "$(refuses "$rc" "$out" 'storage.additionalimagestores is.*not absolute')"

new_case
printf '[storage]\ngraphroot = "%s/a"\nGraphRoot = "%s/b"\n' "$home" "$home" > "$user_conf"
out=$(run_check); rc=$?
check "one key under two spellings refuses rather than picking one" \
    "$(refuses "$rc" "$out" 'storage.graphroot appears under more than one spelling')"

new_case
printf '[storage\ngraphroot =\n' > "$user_conf"
out=$(run_check); rc=$?
check "malformed TOML refuses naming the file" \
    "$(refuses "$rc" "$out" "cannot read $user_conf")"

new_case
printf '[unknown]\nthing = "$MYSTORE"\n[storage]\ndriver = "overlay"\nunknown_key = "$MYSTORE"\ngraphroot = "%s/storage"\nrootless_storage_path = "stale/relative"\n' "$home" > "$user_conf"
out=$(run_check); rc=$?
check "unknown tables and keys don't refuse, nor a stale relative entry" \
    "$(passes "$rc" "$out")"

printf '[storage]\ngraphroot = "$HOME/$1HOME/storage"\n' > "$user_conf"
out=$(run_check CONTAINERIZED=1); rc=$?
check "\$1HOME is \$1 plus literal HOME, and CONTAINERIZED isn't an override" \
    "$(passes "$rc" "$out")"

ln -s "$home" "$work/home-link"
printf '[storage]\ndriver = "overlay"\n' > "$user_conf"
out=$(run_check HOME="$work/home-link"); rc=$?
check "a HOME reaching the canonical directory through a symlink passes" \
    "$(passes "$rc" "$out")"

echo
if ((failures)); then echo "test-podman-graph-root: $failures FAILED"; exit 1; fi
echo "test-podman-graph-root: all checks passed"
