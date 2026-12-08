#!/usr/bin/env bash
# unshare-mutants.sh: the mutants that the tests of Detcore's descriptor-table
# unshare must catch: unshare(CLONE_FILES), close_range with
# CLOSE_RANGE_UNSHARE, the holders an exit leaves, the address space a vfork
# shares, and the unshare checks. These are the review seat's findings F3, F8,
# N1, N2 and N3 on the nested-containers lane (seat-nested-2593e59a.md,
# seat-nested-fixes-17ec73d6.md).
#
# For each mutant, the script:
# - applies it to the tree (one exact text replacement, which must match once);
# - runs the one test that must catch it;
# - reports KILLED if that test fails, or SURVIVED if it passes;
# - puts the file back.
#
# It exits 1 if any mutant survives, does not apply, or the file cannot be put
# back.
#
# Usage, from anywhere in the Hermit repository:
#   tests/nested-containers/scripts/unshare-mutants.sh [--list] [NAME...]
# With no NAME, every mutant runs. JOBS (default 8) caps cargo's parallelism.
# Each mutant rebuilds Detcore, and a CLI mutant also rebuilds hermit, so a
# full run takes several minutes per mutant. The CLI tests run Hermit through
# their own bounded harness (hermit-cli/tests/cli.rs).
set -u
cd "$(git rev-parse --show-toplevel)" || exit 1
JOBS=${JOBS:-8}
backup_dir=$(mktemp -d)
current=""

restore() {
  if [ -n "$current" ]; then
    cp "$backup_dir/file" "$current" && current=""
  fi
}
trap 'restore; rm -rf "$backup_dir"' EXIT
trap 'restore; exit 130' INT TERM

# Each mutant: NAME, KIND (lib: a hermit-detcore unit test; cli: a hermit-cli
# test), FILE, TEST, then the text to replace and its replacement, as the next
# two arguments.
mutants=()
add() { mutants+=("$1" "$2" "$3" "$4" "$5" "$6"); }

# F3: unshare(CLONE_FILES) performed, but Detcore's record not copied.
add files-record cli detcore/src/syscalls/unshare_namespaces.rs \
  run_ptrace_unshare_of_task_sharing_flags_follows_linux \
'        if result.is_ok() && plan.unshares_files {
            self.unshare_descriptor_table(guest).await;
        }' \
'        if result.is_ok() && plan.unshares_files {}'

# F3: close_range(CLOSE_RANGE_UNSHARE) splits the kernel's table, but not
# Detcore's record.
add close-range-record cli detcore/src/syscalls/files.rs \
  run_ptrace_close_range_unshare_acts_on_the_callers_copy \
'                Ok(_) => copied = self.unshare_descriptor_table(guest).await,' \
'                Ok(_) => {}'

# F11: the copy close_range makes keeps the shared table's capacity.
add copy-size cli detcore/src/syscalls/files.rs \
  run_ptrace_close_range_unshare_acts_on_the_callers_copy \
'            if copied {
                guest
                    .thread_state()
                    .file_metadata
                    .lock()
                    .unwrap()
                    .size_as_unshared_copy();
            }' \
''

# F8: the UTS namespace reaches the kernel's mask.
add uts-in-kernel-mask lib detcore/src/syscalls/unshare_namespaces.rs \
  unshare_of_a_uts_namespace_and_the_descriptor_table_in_one_call \
'            performed: flags & !(VIRTUAL_NAMESPACE_FLAGS | MODELED_TASK_FLAGS),' \
'            performed: flags & !MODELED_TASK_FLAGS,'

# F8: no CAP_SYS_ADMIN check for the namespace Detcore makes itself.
add no-cap-check lib detcore/src/syscalls/unshare_namespaces.rs \
  unshare_of_a_uts_namespace_and_the_descriptor_table_in_one_call \
'            self.require_cap_sys_admin(guest, Sysno::unshare).await?;
        }
        // The kernel makes its own' \
'        }
        // The kernel makes its own'

# N1: an exit leaves the holders only where the run releases tables.
add holders-exit-gate cli detcore/src/syscalls/scm_rights.rs \
  run_ptrace_close_range_unshare_after_a_joined_thread_keeps_the_table \
'        let release = !self.keeps_recorded_decisions() && self.pairs_unix_sockets(guest);
        if guest' \
'        let release = !self.keeps_recorded_decisions() && self.pairs_unix_sockets(guest);
        if !release {
            return;
        }
        if guest'

# N2: an unreadable thread count is taken for a lone caller.
add thread-count-fail-open lib detcore/src/syscalls/unshare_namespaces.rs \
  unshare_newuser_refuses_by_name_where_the_kernels_thread_count_cannot_be_read \
'                Err(why) => {
                    let reason = format!(' \
'                Err(_) if true => return Ok(()),
                Err(why) => {
                    let reason = format!('

# N3: a vfork child's exec does not end the sharing of the address space.
add vfork-exec-shares cli detcore/src/scheduler.rs \
  run_ptrace_unshare_of_task_sharing_flags_follows_linux \
'        // one (`de_thread`'"'"'s `unshare_sighand`).
        self.mm_shares.remove(&process);
        self.sighand_shares.remove(&process);' \
'        // one (`de_thread`'"'"'s `unshare_sighand`).'

if [ "${1:-}" = "--list" ]; then
  for ((i = 0; i < ${#mutants[@]}; i += 6)); do
    echo "${mutants[i]} (${mutants[i + 1]}): ${mutants[i + 3]}"
  done
  exit 0
fi

selected=" $* "
failures=0
for ((i = 0; i < ${#mutants[@]}; i += 6)); do
  name=${mutants[i]} kind=${mutants[i + 1]} file=${mutants[i + 2]} test=${mutants[i + 3]}
  if [ $# -gt 0 ] && [[ $selected != *" $name "* ]]; then
    continue
  fi
  cp "$file" "$backup_dir/file" || exit 1
  current=$file
  if ! python3 -I - "$file" "${mutants[i + 4]}" "${mutants[i + 5]}" <<'PY'; then
import sys
path, old, new = sys.argv[1], sys.argv[2], sys.argv[3]
text = open(path).read()
if text.count(old) != 1:
    sys.exit(f"{path}: the mutated text occurs {text.count(old)} times, not once")
open(path, "w").write(text.replace(old, new))
PY
    echo "NOT APPLIED $name: its text no longer matches $file once"
    failures=$((failures + 1))
    restore
    continue
  fi
  log="$backup_dir/$name.log"
  if [ "$kind" = lib ]; then
    # Unit tests live in nested modules; each name here is unique.
    cargo test -p hermit-detcore --lib -j "$JOBS" -- "$test" > "$log" 2>&1
  else
    cargo test -p hermit-run --test cli -j "$JOBS" -- --exact "$test" > "$log" 2>&1
  fi
  status=$?
  restore
  if ! cmp -s "$backup_dir/file" "$file"; then
    echo "RESTORE FAILED for $file"
    exit 1
  fi
  if grep -q "^test .* \.\.\. FAILED" "$log"; then
    echo "KILLED   $name: $test fails"
  elif [ $status -eq 0 ] && grep -q "^test .* \.\.\. ok" "$log"; then
    echo "SURVIVED $name: $test passes"
    failures=$((failures + 1))
  else
    echo "ERROR    $name: no test result (exit $status); the tail of its log:"
    tail -5 "$log"
    failures=$((failures + 1))
  fi
done
[ $failures -eq 0 ]
