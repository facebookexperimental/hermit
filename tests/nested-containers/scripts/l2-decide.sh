#!/bin/bash
# l2-decide.sh: the one L2 acceptance predicate for the nested-container harness.
#
#   l2-decide.sh RUN_DIR        an accept.sh receipt folder: meta.txt, verify.json, verify.out,
#                               fresh-a.out, fresh-b.out
#   l2-decide.sh --guest DIR    a guest-l2.sh folder: verify.json, verify.out, rc-verify.txt
#
# Prints exactly one line, and exits with the decision:
#   L2: claimed: <the facts that held>        exit 0
#   L2 CLAIM BLOCKED: <every failed term>     exit 1 (exit 2: usage)
#
# Invariant: a folder supports an L2 claim only when every term of one conjunction holds. The terms
# are the product's typed facts, plus the invocations that produced them. A missing or unreadable
# fact fails its own term by name, and every failed term is named: one failure never hides another.
# Domain: any folder, including partial, failed and foreign ones.
#
# Terms:
#   Invocations (receipt mode): meta.txt records rc=0 for verify, fresh-a and fresh-b. It also records
#     provenance=ok (the binary's own stamped commit, resolved in the repository), and the folder is
#     not an experiment (NC_ONE_RUN=1). Guest mode: rc-verify.txt records rc=0.
#   Typed verification (verify.json, Hermit's verification report):
#     - verdict is "matched". Any other verdict, or none, blocks by name, with its no_result reason.
#     - verified is true.
#     - bitwise_parity is true. This is Hermit's own parity rule: matched, under the exact BitwiseInfoV1
#       comparison, with nonzero compared counts (hermit-cli verify.rs, is_bitwise_parity and the
#       report's bitwise_parity).
#     - No infrastructure_error.
#     - The compared INFO-message counts are nonzero and equal.
#     - comparison.virtualize_time is true. A match with real time says only that a replay
#       reproduced its recording; it is not a determinism result.
#     - startup_unmonitored is false: observed from the first instruction.
#     - The guest exited 0 with no signal.
#     - run1 and run2 runtime are present, with no host mount followed and no exit reconcile left
#       untaken. Where the runs record a dispatch backend, they record one, and in receipt mode the
#       one meta.txt names. reverie-kvm records none by design, and there the backend rests on the
#       invocation.
#   Observation (each run's output):
#     - No unobserved-receive warning. Hermit prints ":: recvmsg calls whose buffers were
#       unobservable after the call (compared as 'unobserved' buffer-digest entries): run1=N,
#       run2=M" whenever either count is nonzero or unreadable; it is parsed for its counts.
#     - No other line naming unobserved buffers in any spelling, so a reworded warning blocks too.
#     - No HERMIT_HOST_TIMED_*, HERMIT_HOST_MOUNT_FOLLOWED or HERMIT_EXIT_RECONCILE_NOT_TAKEN line.
#   Results (receipt mode): each of the three runs prints a nonempty set of RESULT lines (the
#     digests), and the three sets are equal.
set -u
exec python3 -I - "$@" <<'PY'
import json, os, re, sys

args = sys.argv[1:]
if len(args) == 1 and not args[0].startswith('-'):
    mode, d = 'receipt', args[0]
elif len(args) == 2 and args[0] == '--guest':
    mode, d = 'guest', args[1]
else:
    print('usage: l2-decide.sh RUN_DIR | l2-decide.sh --guest DIR', file=sys.stderr)
    sys.exit(2)

why = []
shown = {}
runs = ('verify', 'fresh-a', 'fresh-b') if mode == 'receipt' else ('verify',)


def read(name):
    try:
        with open(os.path.join(d, name), errors='replace') as f:
            return f.read()
    except OSError:
        return None


def is_count(n):
    return isinstance(n, int) and not isinstance(n, bool) and n > 0


# Invocations.
meta = ''
if mode == 'receipt':
    meta = read('meta.txt')
    if meta is None:
        why.append('no meta.txt')
        meta = ''
    rcs = {}
    for run, rc in re.findall(r'^(verify|fresh-a|fresh-b) rc=(\S+)', meta, re.M):
        rcs.setdefault(run, []).append(rc)
    for run in runs:
        got = rcs.get(run)
        if not got:
            why.append('%s: no rc recorded' % run)
        elif got != ['0']:
            why.append('%s rc=%s' % (run, ','.join(got)))
    prov = sorted(set(re.findall(r'^provenance=(.*)$', meta, re.M)))
    if not prov:
        why.append('provenance unrecorded')
    elif prov != ['ok']:
        why.append('provenance: %s' % ', '.join(prov))
    if re.search(r'^NC_ONE_RUN=1', meta, re.M):
        why.append('an experiment run (NC_ONE_RUN=1: one fresh run only)')
else:
    m = re.search(r'^verify rc=(\S+)', read('rc-verify.txt') or '', re.M)
    if not m:
        why.append('verify: no rc recorded')
    elif m.group(1) != '0':
        why.append('verify rc=%s' % m.group(1))

# Typed verification.
v = None
text = read('verify.json')
if text is None:
    why.append('no verify.json')
else:
    try:
        v = json.loads(text)
    except ValueError:
        why.append('verify.json unreadable')
    if v is not None and not isinstance(v, dict):
        why.append('verify.json is not a report object')
        v = None
if v is not None:
    verdict = v.get('verdict')
    if verdict != 'matched':
        reason = v.get('no_result_reason')
        detail = ''
        if isinstance(reason, dict):
            detail = ' (%s)' % ' '.join(str(reason[k]) for k in ('kind', 'run', 'failure') if reason.get(k) is not None)
        why.append('verdict=%s%s' % ('missing' if verdict is None else verdict, detail))
    if v.get('verified') is not True:
        why.append('verified=%s' % v.get('verified'))
    if v.get('bitwise_parity') is not True:
        why.append('bitwise_parity=%s' % v.get('bitwise_parity'))
    if v.get('infrastructure_error') is not None:
        why.append('infrastructure_error: %s' % str(v['infrastructure_error'])[:160])
    counts = v.get('compared_log_messages')
    left = counts.get('left') if isinstance(counts, dict) else None
    right = counts.get('right') if isinstance(counts, dict) else None
    if not (is_count(left) and is_count(right)):
        why.append('compared=%s/%s' % (left, right))
    elif left != right:
        why.append('compared=%d/%d unequal' % (left, right))
    else:
        shown['compared'] = '%d/%d' % (left, right)
    comparison = v.get('comparison') if isinstance(v.get('comparison'), dict) else {}
    shown['comparison'] = comparison.get('display_name')
    if comparison.get('virtualize_time') is not True:
        why.append('virtualize_time=%s' % comparison.get('virtualize_time'))
    if v.get('startup_unmonitored') is not False:
        why.append('startup_unmonitored=%s' % v.get('startup_unmonitored'))
    if v.get('guest_exit_code') != 0 or v.get('guest_signal') is not None:
        why.append('guest exit_code=%s signal=%s' % (v.get('guest_exit_code'), v.get('guest_signal')))
    runtime = v.get('runtime') if isinstance(v.get('runtime'), dict) else {}
    backends = set()
    for run in ('run1', 'run2'):
        stats = runtime.get(run)
        if not isinstance(stats, dict):
            why.append('%s runtime missing' % run)
            continue
        dispatch = stats.get('dispatch') if isinstance(stats.get('dispatch'), dict) else {}
        backends.add(dispatch.get('backend') or None)
        if stats.get('host_mounts_followed'):
            why.append('%s host_mounts_followed=%d' % (run, len(stats['host_mounts_followed'])))
        if stats.get('exit_reconcile_not_taken'):
            why.append('%s exit_reconcile_not_taken: %s' % (run, str(stats['exit_reconcile_not_taken'])[:160]))
    # The report names a run's backend only in its dispatch statistics. reverie-kvm records none
    # (KvmBackendStats::dispatch_stats returns None by design: every syscall leaves the guest as a
    # VM exit), so on KVM the report holds no backend at all. This term checks what the report does
    # record: both runs on one backend, and in receipt mode the backend meta.txt asked for. Where
    # neither run records one, the backend rests on the invocation (meta.txt's backend, which is the
    # hermit command's --backend); the claim line says so.
    known = sorted(b for b in backends if b)
    asked = sorted(set(re.findall(r'^backend=(.*)$', meta, re.M))) if mode == 'receipt' else []
    if len(known) > 1:
        why.append('runs dispatched on %s' % '/'.join(known))
    elif known and None in backends:
        why.append('one run recorded dispatch backend %s and the other none' % known[0])
    elif known:
        shown['backend'] = known[0]
        if mode == 'receipt' and asked != known:
            why.append('meta.txt backend=%s but the runs dispatched on %s' % ('/'.join(asked) or 'unrecorded', known[0]))
    elif backends:
        shown['backend'] = '%s (from the invocation; the report records no dispatch backend)' % ('/'.join(asked) or 'unrecorded')

# Observation, in each run's output.
WARNING = re.compile(r"recvmsg calls whose buffers were unobservable after the call "
                     r"\(compared as 'unobserved' buffer-digest entries\): run1=(\S+), run2=(\S+)")
UNOBSERVED = re.compile(r'unobserv', re.IGNORECASE)
MARKER = re.compile(r'HERMIT_HOST_TIMED_\w*|HERMIT_HOST_MOUNT_FOLLOWED|HERMIT_EXIT_RECONCILE_NOT_TAKEN')
outputs = {}
for run in runs:
    text = read(run + '.out')
    if text is None:
        why.append('no %s.out' % run)
        continue
    outputs[run] = text
    lines = text.splitlines()
    warned = [m.groups() for m in map(WARNING.search, lines) if m]
    if warned:
        why.append('%s: unobserved receive buffers %s' % (run, ', '.join('run1=%s run2=%s' % w for w in warned)))
    other = sum(1 for line in lines if UNOBSERVED.search(line) and not WARNING.search(line))
    if other:
        why.append('%s: %d other line(s) naming unobserved buffers' % (run, other))
    hits = [m.group(0) for m in map(MARKER.search, lines) if m]
    if hits:
        why.append('%s: %d host-input line(s) (%s)' % (run, len(hits), ', '.join(sorted(set(hits)))))

# Results.
if mode == 'receipt':
    results = {}
    for run, text in outputs.items():
        results[run] = tuple(sorted({line.strip() for line in text.splitlines() if re.search(r'\bRESULT\b', line)}))
        if not results[run]:
            why.append('%s: no RESULT line' % run)
    if len({r for r in results.values() if r}) > 1:
        why.append('RESULT lines disagree across %s' % ', '.join(run for run in runs if results.get(run)))
    elif len(results) == len(runs) and all(results.values()):
        shown['results'] = '%d RESULT line(s) agree in %d of %d runs' % (len(results['verify']), len(runs), len(runs))

if why:
    print('L2 CLAIM BLOCKED: ' + '; '.join(why))
    sys.exit(1)
facts = ['verdict=matched', 'bitwise_parity=true', 'comparison=%s' % shown.get('comparison'),
         'compared=%s' % shown['compared'], 'virtualize_time=true', 'startup monitored',
         'backend=%s' % shown['backend']]
if mode == 'receipt':
    facts += ['provenance=ok', 'verify/fresh-a/fresh-b rc=0,', shown['results'] + ',']
else:
    facts += ['verify rc=0,']
facts.append('no unobserved or host-input line')
print('L2: claimed: ' + ' '.join(facts))
PY
