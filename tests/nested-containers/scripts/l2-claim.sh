#!/bin/bash
# l2-claim.sh VERIFY_JSON
# Decides whether one `run --strict --verify --verify-strict --verify-json`
# report supports an L2 claim, and prints one line saying so:
#   L2: claimed: bitwise_parity=true compared=L/R host_mounts_followed=0/0 relaxations=none
#   L2: not claimed: <each reason>
# L2 needs bitwise_parity true with nonzero compared INFO-message counts, and
# no host mount followed as host input in either run
# (runtime.runN.host_mounts_followed, named on Hermit's stderr by
# HERMIT_HOST_MOUNT_FOLLOWED). A run with follows is reported with the counts as
# the named relaxation host-mounts-followed: its determinism holds only
# relative to an unchanging host filesystem (docs/DIVERGENCE_CLASSES.md). A run
# whose runtime is absent has an unknown count, which claims nothing either.
# Exits 0 whatever it decides: the decision is the line.
set -u
python3 - "$1" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
compared = d.get('compared_log_messages') or {}
runtime = d.get('runtime') or {}
# A run's runtime leaves host_mounts_followed out when it followed none.
followed = {}
for run in ('run1', 'run2'):
    stats = runtime.get(run)
    followed[run] = None if stats is None else len(stats.get('host_mounts_followed') or [])
shown = '/'.join('unknown' if followed[run] is None else str(followed[run]) for run in ('run1', 'run2'))
why = []
if d.get('bitwise_parity') is not True:
    why.append('bitwise_parity=%s' % d.get('bitwise_parity'))
if not (compared.get('left') and compared.get('right')):
    why.append('compared=%s/%s' % (compared.get('left'), compared.get('right')))
if any(count is None for count in followed.values()):
    why.append('host_mounts_followed=%s' % shown)
elif any(followed.values()):
    why.append('relaxations=host-mounts-followed(run1=%d,run2=%d)' % (followed['run1'], followed['run2']))
if why:
    print('L2: not claimed: %s' % ' '.join(why))
else:
    print('L2: claimed: bitwise_parity=true compared=%s/%s host_mounts_followed=%s relaxations=none'
          % (compared['left'], compared['right'], shown))
PY
