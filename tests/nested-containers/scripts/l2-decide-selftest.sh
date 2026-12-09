#!/bin/bash
# l2-decide-selftest.sh: planted cases for l2-decide.sh. Each case writes a folder, runs the decider,
# and checks its exit status and that the printed line names the planted term.
# - Two clean cases must be claimed: a receipt and a guest folder.
# - Every planted violation must be blocked by name: each typed term, each invocation and provenance
#   term, the unobserved warning (quoted, unreadable and reworded spellings), each host-input marker,
#   RESULT agreement, two failures at once, and usage.
# - The no_result case copies the shape of a real receipt (s2-overlay at 8014c187: verify rc 122,
#   verdict no_result, run2 refused by policy), which the old guard let through.
# Prints one line per case and a count; exits 1 if any case is unexpected or none ran.
set -u
exec python3 -I - "$(dirname "$0")/l2-decide.sh" <<'PY'
import copy, json, os, shutil, subprocess, sys, tempfile

DECIDE = sys.argv[1]
GOOD_JSON = {
    'verified': True, 'bitwise_parity': True, 'verdict': 'matched',
    'no_result_reason': None, 'infrastructure_error': None,
    'comparison': {'strictness': 'canonical', 'display_name': 'BitwiseInfoV1', 'virtualize_time': True},
    'compared_log_messages': {'left': 1000, 'right': 1000},
    'guest_exit_code': 0, 'guest_signal': None, 'startup_unmonitored': False,
    'runtime': {'run1': {'dispatch': {'backend': 'ptrace'}}, 'run2': {'dispatch': {'backend': 'ptrace'}}},
}
NO_RESULT_JSON = {
    'verified': False, 'bitwise_parity': False, 'verdict': 'no_result',
    'no_result_reason': {'kind': 'run_failed', 'run': 'run2', 'failure': 'policy_refusal'},
    'infrastructure_error': None, 'compared_log_messages': None, 'compared_outputs': None,
    'guest_exit_code': None, 'guest_signal': None, 'startup_unmonitored': False, 'runtime': {},
}
META = ('backend=ptrace\nprovenance=ok\nfresh-a rc=0 wall_s=1\nfresh-b rc=0 wall_s=1\nverify rc=0 wall_s=1\n')
RESULT = 's1: RESULT image_id=0123abcd\n'
WARN = (":: recvmsg calls whose buffers were unobservable after the call "
        "(compared as 'unobserved' buffer-digest entries): run1=%s, run2=%s\n")


def receipt(**change):
    files = {'meta.txt': META, 'verify.json': json.dumps(GOOD_JSON),
             'verify.out': RESULT, 'fresh-a.out': RESULT, 'fresh-b.out': RESULT}
    files.update(change)
    return files


def with_json(edit):
    v = copy.deepcopy(GOOD_JSON)
    edit(v)
    return json.dumps(v)


def guest(**change):
    files = {'verify.json': json.dumps(GOOD_JSON), 'verify.out': 'guest output\n', 'rc-verify.txt': 'verify rc=0\n'}
    files.update(change)
    return files


def setkey(path, value):
    def edit(v):
        node = v
        for key in path[:-1]:
            node = node[key]
        if value is DELETE:
            del node[path[-1]]
        else:
            node[path[-1]] = value
    return edit


DELETE = object()
CASES = [
    # (name, mode, files, expected exit, substrings the line must contain)
    ('clean receipt', 'receipt', receipt(), 0, ['L2: claimed:', 'compared=1000/1000', 'backend=ptrace']),
    ('clean guest folder', 'guest', guest(), 0, ['L2: claimed:', 'verify rc=0']),
    ('no_result receipt (s2-overlay shape)', 'receipt',
     receipt(**{'meta.txt': META.replace('verify rc=0', 'verify rc=122'),
                'verify.json': json.dumps(NO_RESULT_JSON), 'verify.out': 'policy refusal\n'}),
     1, ['verify rc=122', 'verdict=no_result (run_failed run2 policy_refusal)', 'verify: no RESULT line']),
    ('diverged verdict', 'receipt', receipt(**{'verify.json': with_json(lambda v: v.update(verdict='diverged', verified=False, bitwise_parity=False))}), 1, ['verdict=diverged']),
    ('verdict missing', 'receipt', receipt(**{'verify.json': with_json(setkey(['verdict'], DELETE))}), 1, ['verdict=missing']),
    ('verified false', 'receipt', receipt(**{'verify.json': with_json(setkey(['verified'], False))}), 1, ['verified=False']),
    ('parity false', 'receipt', receipt(**{'verify.json': with_json(setkey(['bitwise_parity'], False))}), 1, ['bitwise_parity=False']),
    ('infrastructure error', 'receipt', receipt(**{'verify.json': with_json(setkey(['infrastructure_error'], 'tmpfs full'))}), 1, ['infrastructure_error: tmpfs full']),
    ('no verify.json', 'receipt', receipt(**{'verify.json': None}), 1, ['no verify.json']),
    ('unreadable verify.json', 'receipt', receipt(**{'verify.json': '{"verdict": "matched"'}), 1, ['verify.json unreadable']),
    ('verify.json not an object', 'receipt', receipt(**{'verify.json': '[1, 2]'}), 1, ['verify.json is not a report object']),
    ('unequal counts', 'receipt', receipt(**{'verify.json': with_json(setkey(['compared_log_messages', 'right'], 1001))}), 1, ['compared=1000/1001 unequal']),
    ('zero counts', 'receipt', receipt(**{'verify.json': with_json(setkey(['compared_log_messages'], {'left': 0, 'right': 0}))}), 1, ['compared=0/0']),
    ('boolean counts', 'receipt', receipt(**{'verify.json': with_json(setkey(['compared_log_messages'], {'left': True, 'right': True}))}), 1, ['compared=True/True']),
    ('real time', 'receipt', receipt(**{'verify.json': with_json(setkey(['comparison', 'virtualize_time'], False))}), 1, ['virtualize_time=False']),
    ('unmonitored startup', 'receipt', receipt(**{'verify.json': with_json(setkey(['startup_unmonitored'], True))}), 1, ['startup_unmonitored=True']),
    ('startup claim missing', 'receipt', receipt(**{'verify.json': with_json(setkey(['startup_unmonitored'], DELETE))}), 1, ['startup_unmonitored=None']),
    ('guest failed', 'receipt', receipt(**{'verify.json': with_json(setkey(['guest_exit_code'], 1))}), 1, ['guest exit_code=1']),
    ('run2 runtime missing', 'receipt', receipt(**{'verify.json': with_json(setkey(['runtime', 'run2'], DELETE))}), 1, ['run2 runtime missing']),
    ('host mount followed', 'receipt', receipt(**{'verify.json': with_json(setkey(['runtime', 'run1', 'host_mounts_followed'], ['/home']))}), 1, ['run1 host_mounts_followed=1']),
    ('exit reconcile not taken', 'receipt', receipt(**{'verify.json': with_json(setkey(['runtime', 'run2', 'exit_reconcile_not_taken'], 'killed by a signal'))}), 1, ['run2 exit_reconcile_not_taken: killed by a signal']),
    ('one run without a dispatch backend', 'receipt', receipt(**{'verify.json': with_json(setkey(['runtime', 'run1', 'dispatch'], {}))}), 1, ['one run recorded dispatch backend ptrace and the other none']),
    ('no dispatch record on either run (KVM)', 'receipt',
     receipt(**{'meta.txt': META.replace('backend=ptrace', 'backend=kvm'),
                'verify.json': with_json(lambda v: v.update(runtime={'run1': {'scheduler_turns': 1}, 'run2': {'scheduler_turns': 1}}))}),
     0, ['L2: claimed:', 'backend=kvm (from the invocation; the report records no dispatch backend)']),
    ('runs on two backends', 'receipt', receipt(**{'verify.json': with_json(setkey(['runtime', 'run2', 'dispatch', 'backend'], 'kvm'))}), 1, ['runs dispatched on kvm/ptrace']),
    ('asked kvm, ran ptrace', 'receipt', receipt(**{'meta.txt': META.replace('backend=ptrace', 'backend=kvm')}), 1, ['meta.txt backend=kvm but the runs dispatched on ptrace']),
    ('unobserved warning (quoted spelling)', 'receipt', receipt(**{'verify.out': RESULT + WARN % ('2', '2')}), 1, ['verify: unobserved receive buffers run1=2 run2=2']),
    ('unobserved count unreadable', 'receipt', receipt(**{'verify.out': RESULT + WARN % ('unreadable', '0')}), 1, ['run1=unreadable run2=0']),
    ('reworded unobserved line', 'receipt', receipt(**{'fresh-b.out': RESULT + 'WARN 3 Unobserved receive buffers\n'}), 1, ['fresh-b: 1 other line(s) naming unobserved buffers']),
    ('host-timed signal line', 'receipt', receipt(**{'fresh-a.out': RESULT + 'HERMIT_HOST_TIMED_SIGNAL_REFUSED signum=29\n'}), 1, ['fresh-a: 1 host-input line(s) (HERMIT_HOST_TIMED_SIGNAL_REFUSED)']),
    ('mount followed line', 'receipt', receipt(**{'verify.out': RESULT + 'WARN HERMIT_HOST_MOUNT_FOLLOWED /run/user\n'}), 1, ['verify: 1 host-input line(s) (HERMIT_HOST_MOUNT_FOLLOWED)']),
    ('exit reconcile line', 'receipt', receipt(**{'fresh-b.out': RESULT + 'HERMIT_EXIT_RECONCILE_NOT_TAKEN: exit reconcile not taken: x\n'}), 1, ['HERMIT_EXIT_RECONCILE_NOT_TAKEN']),
    ('digests disagree', 'receipt', receipt(**{'fresh-b.out': 's1: RESULT image_id=feed\n'}), 1, ['RESULT lines disagree across verify, fresh-a, fresh-b']),
    ('a run without RESULT', 'receipt', receipt(**{'fresh-a.out': 'nothing\n'}), 1, ['fresh-a: no RESULT line']),
    ('no fresh-b output', 'receipt', receipt(**{'fresh-b.out': None}), 1, ['no fresh-b.out']),
    ('fresh run failed', 'receipt', receipt(**{'meta.txt': META.replace('fresh-b rc=0', 'fresh-b rc=1')}), 1, ['fresh-b rc=1']),
    ('fresh rc unrecorded', 'receipt', receipt(**{'meta.txt': META.replace('fresh-a rc=0 wall_s=1\n', '')}), 1, ['fresh-a: no rc recorded']),
    ('provenance mismatch', 'receipt', receipt(**{'meta.txt': META.replace('provenance=ok', 'provenance=binary stamp unresolved')}), 1, ['provenance: binary stamp unresolved']),
    ('provenance unrecorded', 'receipt', receipt(**{'meta.txt': META.replace('provenance=ok\n', '')}), 1, ['provenance unrecorded']),
    ('experiment run', 'receipt', receipt(**{'meta.txt': META + 'NC_ONE_RUN=1: one fresh run only, an experiment; no L2 claim\n'}), 1, ['an experiment run']),
    ('no meta.txt', 'receipt', receipt(**{'meta.txt': None}), 1, ['no meta.txt', 'verify: no rc recorded']),
    ('two failures at once', 'receipt',
     receipt(**{'meta.txt': META.replace('verify rc=0', 'verify rc=1'), 'fresh-a.out': 's1: RESULT image_id=feed\n'}),
     1, ['verify rc=1', 'RESULT lines disagree']),
    ('guest run failed', 'guest', guest(**{'rc-verify.txt': 'verify rc=1\n'}), 1, ['verify rc=1']),
    ('guest rc unrecorded', 'guest', guest(**{'rc-verify.txt': None}), 1, ['verify: no rc recorded']),
    ('guest unobserved warning', 'guest', guest(**{'verify.out': WARN % ('1', '0')}), 1, ['verify: unobserved receive buffers run1=1 run2=0']),
    ('guest parity false', 'guest', guest(**{'verify.json': with_json(setkey(['bitwise_parity'], False))}), 1, ['bitwise_parity=False']),
    ('guest zero counts', 'guest', guest(**{'verify.json': with_json(setkey(['compared_log_messages'], {'left': 0, 'right': 0}))}), 1, ['compared=0/0']),
    ('guest host mount followed', 'guest', guest(**{'verify.json': with_json(setkey(['runtime', 'run2', 'host_mounts_followed'], ['/p/d/c']))}), 1, ['run2 host_mounts_followed=1']),
]

base = tempfile.mkdtemp(prefix='l2-decide-selftest-', dir=os.environ.get('TMPDIR'))
bad = 0
ran = 0
try:
    for index, (name, mode, files, want_rc, want) in enumerate(CASES):
        folder = os.path.join(base, str(index))
        os.mkdir(folder)
        for fname, content in files.items():
            if content is not None:
                with open(os.path.join(folder, fname), 'w') as f:
                    f.write(content)
        argv = [DECIDE, folder] if mode == 'receipt' else [DECIDE, '--guest', folder]
        p = subprocess.run(argv, capture_output=True, text=True)
        line = p.stdout.strip()
        missing = [s for s in want if s not in line]
        ok = p.returncode == want_rc and not missing and len(p.stdout.splitlines()) == 1
        ran += 1
        if not ok:
            bad += 1
        print('%s: %s (exit %d, want %d%s)%s' % ('ok' if ok else 'UNEXPECTED', name, p.returncode, want_rc,
              '; missing ' + repr(missing) if missing else '', '' if ok else '\n    ' + line + p.stderr.strip()))
    p = subprocess.run([DECIDE], capture_output=True, text=True)
    ran += 1
    if p.returncode != 2:
        bad += 1
    print('%s: usage error exits 2 (exit %d)' % ('ok' if p.returncode == 2 else 'UNEXPECTED', p.returncode))
finally:
    shutil.rmtree(base)
print('l2-decide selftest: %d of %d cases as expected' % (ran - bad, ran))
sys.exit(1 if bad or ran == 0 else 0)
PY
