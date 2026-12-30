# Checked-in recordings

Every recording here was made from a neutral container root, and every one
runs the same guest: a static build of the leak-reporting CPUID probe,
`cpuid_v2_probe_leak.c` as the binary itself embeds the name (today's
`tests/fixtures/isa/cpuid_v2_probe.c` is the same probe with the seven checks
as ordinary hidden assertions). Its output depends on the seven CPUID bits of
https://github.com/facebookexperimental/hermit/issues/124, so a replay on
another table, or one that loses or reorders a recorded event, changes its
output or its exit status.

`cpuid-v2-probe-legacy-table-stdout.txt` is that probe's output on the legacy
table, byte for byte. It came from a genuine pre-split (RECORD_VERSION 0x1a0)
recording made 2026-11-16 with a hermit binary built from the last source
before the x86-64-v2 psABI split, which was the last whose x86-64-v2 was the
Broadwell capture (binary sha256
e72de9252ac617f822b380f29e9f976a53789d68b2037297bde98aa21a70fec7). The guest
prints a LEAK line there for each of the seven bits, where on the psABI table
the same bytes print FIXED lines and exit 1. The digest-gate test pins the
current recording's guest snapshot to the probe's hash and checks that the
two tables' outputs depart at the first leak line, so the fixtures can't
drift apart.

Nothing was normalized after recording, because editing the recorded program
path breaks the recording's bootstrap exec request (measured). The scrub is
in how each recording was made, not in an edit after the fact. Each
checked-in copy omits only the recording's top-level `exe` file, a convenience
copy of the guest program for interactive debugging: replay materializes the
guest from the content-addressed snapshot under `exec_files/` (the same
bytes), which is what is checked in, so point gdb at that snapshot for
symbols.

## The six recordings

`5bbf9196adcb434f91a6a9f27e50d8a7/` is the probe at RECORD_VERSION 0x1ba, on
2026-12-16, with a hermit binary built from the change that introduced 0x1ba
(binary sha256
f34fa0a5039361fd21c383abec79358d0e9ac4fcee356463f2f3ed0f6a92406c). The combined
chain took 0x1bb, because its open events carry a file identity this stream
doesn't have, so replay refuses this recording by its version
(`a_genuine_0x1ba_recording_is_refused_by_its_version`) and it stays exactly
as it was made.

`64209a07d9d04c1985f2eaa3bdfe9ec4/` is the same guest at RECORD_VERSION 0x1bb
on 2026-12-21, from the clean combined tree at `b8f580f2cfdb` (binary sha256
`24f9dd38a8e9cb5031caaaa8fa9444aa8fe1188a94ecebbbf1a4c01e6223edb0`). Only its
top-level `exe` is omitted; nothing else here has been edited, relabeled or
trimmed. The probe exited 1 as expected and the copy exited 0, its 608 bytes
of stdout match the 0x1ba recording's exactly, and a fresh-copy autopilot
replay exited 1 with identical output. It was the current-version fixture
until 0x1bc repaired the event tags the passthrough variants had renumbered
by being inserted, so replay refuses it by its version
(`a_genuine_0x1bb_recording_is_refused_by_its_version`) and it stays exactly
as it was made.

`399b739532674821b8ca26dedb39ce89/` is the same guest at RECORD_VERSION 0x1bc
on 2026-12-21, through the bounded wrapper, from the clean tree at
`31e157383cfd` with Reverie at `0a6f77ec8e63` (binary sha256
`b7ccab22367fb29a44e9c4e32f48002e229b3d1ba8b7ddd6b0a30c8ac754f41d`). Only its
top-level `exe` is omitted. The probe printed the seven FIXED lines and exited
1, the copy exited 0, its 608 bytes of stdout match the 0x1bb recording's
exactly, and a fresh copy's autopilot replay also exited 1 with
byte-identical output. It was the current-version fixture until 0x1bd
below.

`1f300d73334a4be093482789696778f5/` is that same guest recorded again at
RECORD_VERSION 0x1bd on 2026-12-22, with the recipe below through the bounded
wrapper. The script came from the approved head `2c17effedc46`, which copies
a binary's own loader into the root, because the script in this tree's base
couldn't run a Buck binary there; the hermit binary was built from the 0x1bd
change itself (binary sha256
`23257608670010d8d221deaf2e72d6bdb9aff6312727ca08e731794e41bed0a0`). Only its
top-level `exe` is omitted. The probe printed the seven FIXED lines and exited
1, the copy exited 0, and its 608 bytes of stdout match the 0x1bc recording's
exactly. The 0x1bc recording above now stays as a genuine refusal
(`a_genuine_0x1bc_recording_is_refused_by_its_version`), because a sleep its
virtual twin completed holds no clock read for the remainder this replayer
reads.

`abeeb234c5914010924faee9a835f99c/` is that same guest recorded again at
RECORD_VERSION 0x1be on 2026-12-23, with the recipe below through the bounded
wrapper, from master `85f6aadd9e1c` with the 0x1be change itself (binary
sha256
`141cf1a982dd62a8e4d72ed26014e0b290fea9cb59db20a335cfda97fa8a4511`). Only its
top-level `exe` is omitted; nothing else here has been edited, relabeled or
trimmed. The probe printed the seven FIXED lines and exited 1, the copy
exited 0, and its 608 bytes of stdout match the 0x1bd recording's exactly.
That recording now stays as a genuine refusal
(`a_genuine_0x1bd_recording_is_refused_by_its_version`), because an open that
confirms a fdinfo table, or a task a `self` or `thread-self` selector
named, now records one more read, of `/proc/thread-self`. This
recording now stays as a genuine refusal
(`a_genuine_0x1be_recording_is_refused_by_its_version`), because a
host-clock expiry woke its thread ahead of work that queued first there.

`5e235d1c97e64a94b398ed53b36840f2/` is that same guest recorded again at
RECORD_VERSION 0x1bf on 2026-12-30, with the recipe below through the
bounded wrapper, from master `e18e73d8dd61` with the 0x1bf change itself
(binary sha256
`258bf0ea619cab87926b7d3734eb244d47c3cf87ec61e5bd7b342b72dd067533`). Only its
top-level `exe` is omitted; nothing else here has been edited, relabeled or
trimmed. The probe printed the seven FIXED lines and exited 1, the copy
exited 0, its 608 bytes of stdout match the 0x1be recording's exactly, and
a fresh copy's autopilot replay also exited 1 with byte-identical output.
The current-version replay test and the digest-gate test, with all of its
negative controls, run on this recording. All six neutral recordings are
required by name in the host-environment and neutral-root checks.

## How a recording is made

A recording made on a host keeps that host's mount table, so
`record-neutral-root.sh` in this directory runs `hermit record start` in a
throwaway user, mount and pid namespace whose root is a fresh ramfs holding
only the hermit binary, the libraries it links, `umount` and the guest. The
table the recording keeps is that root's: a ramfs, proc and sysfs, and
Hermit's own tmpfs for `/dev/shm`, with every root `/` or inside
`/tmp/v2record`. The file system is a ramfs and not a tmpfs because a tmpfs
mounted in a user namespace prints the numeric uid and gid of its owner in
its options, which the recording would keep. The script needs `unshare`,
`mount`, `pivot_root`, `readelf` and `umount` and user namespaces. The recipe:

    set -o pipefail
    HERMIT=<the hermit binary> PROBE=<the guest> OUT=<an empty directory> \
      ./record-neutral-root.sh record start --cpu-profile=x86-64-v2 \
      --base-env=minimal --workdir=/tmp/v2record/work \
      --data-dir /tmp/v2record/store \
      -- /tmp/v2record/work/cpuid-v2-probe | cat > <ID>-expected-stdout.txt
    echo "script ${PIPESTATUS[0]}, cat ${PIPESTATUS[1]}"

The guest is the current recording's `exec_files/` snapshot, sha256
4587db6d...2479c. Its stdout goes through a pipe, because the kind of stream
the guest writes to is part of a recording; a pipeline's status is the last
program's, so run it with `pipefail` as above, or read `PIPESTATUS`. The
script copies the store to `$OUT/store`, writes the status of that copy to
`$OUT/copy-status` and hermit's own exit status to `$OUT/status`, and exits
with hermit's status when the copy is whole: 1 for this guest, which prints
the seven FIXED lines and exits 1, with 1 in `$OUT/status` and 0 in
`$OUT/copy-status`. It exits with 70 instead when the copy failed or holds no
recording, and with 71 when the namespace ended before it had a recording to
copy, so that a failed copy cannot be taken for the guest's own exit. It
exits with 72 instead when a binary doesn't resolve inside the root the
libraries it resolved on the host, which nothing else would notice; once a
recording exists, 72 is hermit's own status again. Check
in the recording without its top-level `exe` file. On the psABI table the
guest prints the seven FIXED lines and exits 1, and the recording binds the
table by the recorded `cpu_table_digest`.

When RECORD_VERSION moves, replay refuses the current recording by its
version: record it again with the script in that change, update its ID in the
replay tests and in the scans below, and keep the recording it replaces as
the genuine refusal for its own version.

## What holds them honest

`the_checked_in_recordings_carry_no_host_environment` scans every file here
for host paths, host names, and internal names, and requires each recording's
guest environment to be exactly the synthetic minimal set.

`the_checked_in_recordings_made_from_a_neutral_root_name_no_host_storage`
holds every recording to the neutral root, with no exemptions. It decodes the
byte arrays a mount table is stored in and refuses a row whose root is
neither `/` nor inside `/tmp/v2record`, whose mountpoint is outside the
container's own directories (`/proc`, `/sys`, `/dev`, `/etc`, `/run`,
`/tmp`), whose source is a path, or whose options name a subvolume, an
account id or an absolute path elsewhere (a relative value of an option other
than an overlay layer option is not read). The paths of an overlay option are
read as the kernel's overlay file system reads an option string given to
`mount(2)`, one layer at a time, and an option the scan cannot read is
refused by name; the kernel's rules on the order of the layer options are not
applied, and whether a recording stores the options in that form or in the
form a kernel writes back is not established here. The root rewrites that a
recording keeps beside its table are held to the same: Hermit's own synthetic
roots, and host prefixes only inside `/tmp/v2record`. The cases of the rule
are data, `../mount-table-rows.json`, which any other checker of the rule can
read.

## The recordings this replaced

Five host-made recordings used to sit here on an exemption list, because
their mount tables named their hosts' storage. Three of them claimed
placeholder RECORD_VERSION 0x1ab for different stream shapes, which several
concurrent changes had each taken for their own shape before integration
renumbered them; they ran the same probe, no test named them beyond the scans,
and the digest controls one of them once carried run on the current recording
now. The other two were genuine, the pre-split recording above and the same
guest at 0x1aa, and each carried a named version refusal.

Replay's version gate reads the metadata and refuses before it opens any
stream, so those two refusals didn't need a stream to stay honest. They run
as metadata-only cases through the real CLI now, with the pre-split era
migration at load still in their path, and the legacy table's output stays
above as text. What went away is only the host-made bytes, along with the
exemption list they kept alive. History lives in the repository, not in a
fixture nobody can replay.
