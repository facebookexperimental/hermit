# Checked-in recordings

`7a1b8833fde348c785270b61161d3a17/` is a genuine pre-split
(RECORD_VERSION 0x1a0) recording, made 2026-11-16 with a hermit
binary built from the last source before the x86-64-v2 psABI
split — the last whose x86-64-v2 was the Broadwell capture
(binary sha256
e72de9252ac617f822b380f29e9f976a53789d68b2037297bde98aa21a70fec7) —
running a static build of that source's leak-reporting CPUID
probe variant, `cpuid_v2_probe_leak.c` (the name the guest
binary itself embeds; today's
`tests/fixtures/isa/cpuid_v2_probe.c` is the same probe with
the seven checks as ordinary hidden assertions), under
`hermit record start
--cpu-profile=x86-64-v2 --base-env=minimal`, from a neutral
scratch directory, with the recording store and the guest
program also under that directory and the guest's stdout through
a pipe (the recorded stream kind is part of replay: recording
onto a seekable file makes replay seek a pipe). No
home-directory path, host
name, or inherited environment reaches any recorded field: the
guest environment is the synthetic minimal set, and the
recorded program path and working directory are the scratch
paths.

Its guest output depends on the seven CPUID bits of
https://github.com/facebookexperimental/hermit/issues/124, so it
was the bit-for-bit replay oracle for the legacy-table
migration: replayed on the legacy table it prints the seven
LEAK lines in
`7a1b8833fde348c785270b61161d3a17-expected-stdout.txt` byte for
byte; on the psABI table the same guest prints FIXED lines and
exits nonzero, so a broken migration cannot pass.

Since RECORD_VERSION 0x1aa, which changed the priority of a vfork
child under every older recording, replay refuses this recording
by its version, and the 0x1a1 replayer was the last to replay it
(`a_genuine_pre_psabi_recording_is_refused_by_its_version`).
It stays, unedited, as the fixture for that refusal and for the
psABI era's table-digest gate, which its copies edited to the
current version exercise, and its expected stdout as the legacy
table's output of its guest.

Nothing was normalized after recording: editing the recorded
program path breaks the recording's bootstrap exec request
(measured), so the scrub is in how it was recorded, not in an
edit after the fact. Each checked-in copy omits only the
recording's top-level `exe` file, a convenience copy of the
guest program for interactive debugging: replay materializes
the guest from the content-addressed snapshot under
`exec_files/` (the same bytes), which is what is checked in —
point gdb at that snapshot for symbols. The test
`the_checked_in_pre_psabi_recording_carries_no_host_environment`
scans every file here for host paths, host names, and internal
names, and fails if a future re-record leaks them.

`8c7a2e4565e34dd8af7eaf087de353bc/` is the same guest recorded
again at RECORD_VERSION 0x1aa, on 2026-11-22, with a hermit binary
built from the change that introduced 0x1aa (binary sha256
aaed04cf796f181448a21948504c4dfc18427eddc655a251d251b526bbb1500b).
It was the current-version fixture until 0x1ba; since then replay
refuses it by its version
(`a_genuine_0x1aa_recording_is_refused_by_its_version`), and it
stays as the fixture for that refusal. The recipe it was recorded
with, made exact:
`7f9a2f7324714fe988a7ea8102b67715/` is the same guest recorded
again at RECORD_VERSION 0x1ab, on 2026-11-30, with a hermit binary
built from the integration copy at 8dd58b20ffbf (a debug build; binary sha256
f94d6844e376b6fbfb714ba8131f9019704b327245db6ac7b78165439b578a3d),
so that a genuine recording at that placeholder version is kept beside the others below.

`2f82140aed9746d7b9e9fe59eb6f58b9/` is the same guest recorded
again at RECORD_VERSION 0x1ab, on 2026-12-10, with a hermit binary
built from the change that introduced 0x1ab (binary sha256
ebe631476a32ae907f58ea84a07b5ac5842622d7de712239de9babd27834b63b),
so that a genuine recording at that placeholder version is kept too; replay refuses it by version now.
It was recorded in a private mount namespace whose `/tmp` was a fresh
directory, so its recorded paths read `/tmp/v2record/...` as the recipe
says without writing to the host's `/tmp`.
The recipe is the one above, made exact:

1. Copy the guest out of the pre-split fixture's `exec_files/`
   snapshot (sha256 4587db6d...2479c, the static leak-reporting
   probe) to `/tmp/v2record/work/cpuid-v2-probe`, mode 755.
2. From `/tmp/v2record/work`, with `HERMIT_DATA_DIR=/tmp/v2record/store`,
   run `hermit record start --cpu-profile=x86-64-v2 --base-env=minimal
   -- /tmp/v2record/work/cpuid-v2-probe`, with the guest's stdout
   through a pipe into `<ID>-expected-stdout.txt`.
3. Check in the recording without its top-level `exe` file.
   The current recordings were made in a private /tmp: a user and
   mount namespace mapped to the recording user's own uid and gid,
   with a tmpfs over /tmp, so the recipe's paths existed only there.

On the psABI table it records, the guest prints a FIXED line for
each of the seven bits and exits 1; replay reproduces both, and it
binds the table by the recorded `cpu_table_digest`.

The two recordings above were made on a host, so the mount table in
their `metadata.json` is that host's: its device nodes, a subvolume and
temporary backing directories under the host's tmp volume. Replay
refuses both by version, so they cannot be made again, and
`the_checked_in_recordings_made_from_a_neutral_root_name_no_host_storage`
exempts these and the placeholder-version recordings below by name. The exemption has an owner: the
trunk's clean-up of its recording fixtures, whose scope includes the
genuine pre-psABI recording, retires or replaces these and then
deletes the exemption. Every later recording is made as follows.

`5bbf9196adcb434f91a6a9f27e50d8a7/` is the same guest recorded again at
RECORD_VERSION 0x1ba, on 2026-12-16, with a hermit binary built from the
change that introduced 0x1ba (binary sha256
f34fa0a5039361fd21c383abec79358d0e9ac4fcee356463f2f3ed0f6a92406c). The
combined chain took 0x1bb, because its open events carry a file identity
this stream doesn't have, so replay now refuses this recording by its
version (`a_genuine_0x1ba_recording_is_refused_by_its_version`) and it
stays exactly as it was made. The current-version tests run on the
0x1be recording below instead. It was
recorded from a neutral container root by `record-neutral-root.sh` in
this directory. A recording made on a host keeps that host's mount table;
the script runs `hermit record start` in a throwaway user, mount and pid
namespace whose root is a fresh ramfs holding only the hermit binary, the
libraries it links, `umount` and the guest, so the table the recording
keeps is that root's: a ramfs, proc and sysfs, and Hermit's own tmpfs for
`/dev/shm`, with every root `/` or inside `/tmp/v2record`. The file
system is a ramfs and not a tmpfs because a tmpfs mounted in a user
namespace prints the numeric uid and gid of its owner in its options,
which the recording would keep. The script needs `unshare`, `mount`,
`pivot_root`, `readelf` and `umount` and user namespaces. The recipe:

    set -o pipefail
    HERMIT=<the hermit binary> PROBE=<the guest> OUT=<an empty directory> \
      ./record-neutral-root.sh record start --cpu-profile=x86-64-v2 \
      --base-env=minimal --workdir=/tmp/v2record/work \
      --data-dir /tmp/v2record/store \
      -- /tmp/v2record/work/cpuid-v2-probe | cat > <ID>-expected-stdout.txt
    echo "script ${PIPESTATUS[0]}, cat ${PIPESTATUS[1]}"

The guest is the static leak-reporting probe of the first recording
(its `exec_files/` snapshot, sha256 4587db6d...2479c). Its stdout goes
through a pipe, because the kind of stream the guest writes to is part of
a recording; a pipeline's status is the last program's, so run it with
`pipefail` as above, or read `PIPESTATUS`. The script copies the store to
`$OUT/store`, writes the status of that copy to `$OUT/copy-status` and
hermit's own exit status to `$OUT/status`, and exits with hermit's status
when the copy is whole: 1 for this guest, which prints the seven FIXED lines
and exits 1, with 1 in `$OUT/status` and 0 in `$OUT/copy-status`. It exits
with 70 instead when the copy failed or holds no recording, and with 71
when the namespace ended before it had a recording to copy, so that a
failed copy cannot be taken for the guest's own exit. It exits with 72
instead when a binary doesn't resolve inside the root the libraries it
resolved on the host, which nothing else would notice; once a recording
exists, 72 is hermit's own status again. Check in the
recording without its top-level `exe` file. The recorded paths are the
0x1aa recording's, and the guest prints the same seven FIXED lines and
exits 1, byte for byte as in the 0x1aa recording's
`<ID>-expected-stdout.txt`.

The test
`the_checked_in_recordings_made_from_a_neutral_root_name_no_host_storage`
holds every other recording to this: it decodes the byte arrays a mount
table is stored in and refuses a row whose root is neither `/` nor
inside `/tmp/v2record`, whose mountpoint is outside the container's own
directories (`/proc`, `/sys`, `/dev`, `/etc`, `/run`, `/tmp`), whose
source is a path, or whose options name a subvolume, an account id or an
absolute path elsewhere (a relative value of an option other than an
overlay layer option is not read). The paths of an overlay option are read
as the kernel's overlay file system reads an option string given to
`mount(2)`, one layer at a time, and an option the scan cannot read is
refused by name; the kernel's rules on the order of the layer options are
not applied, and whether a recording stores the options in that form or in
the form a kernel writes back is not established here. The root rewrites
that a recording keeps beside its table are held to the same: Hermit's own
synthetic roots, and
host prefixes only inside `/tmp/v2record`. The cases of the rule are data,
`../mount-table-rows.json`, which any other checker of the rule can read.
`64209a07d9d04c1985f2eaa3bdfe9ec4/` is that same pre-split guest recorded
again at RECORD_VERSION 0x1bb on 2026-12-21, with the neutral-root script
and this recipe, from the clean combined tree at `b8f580f2cfdb` (binary
sha256 `24f9dd38a8e9cb5031caaaa8fa9444aa8fe1188a94ecebbbf1a4c01e6223edb0`).
Only its top-level `exe` is omitted; nothing else here has been edited,
relabeled or trimmed. The probe exited 1 as expected and the copy exited 0,
its 608 bytes of stdout match the 0x1ba recording's exactly, and a fresh-copy
autopilot replay exited 1 with identical output. It was the current-version fixture until 0x1bc repaired the event tags
the passthrough variants had renumbered by being inserted, so replay now
refuses it by its version
(`a_genuine_0x1bb_recording_is_refused_by_its_version`) and it stays
exactly as it was made.

`399b739532674821b8ca26dedb39ce89/` is that same guest recorded again at
RECORD_VERSION 0x1bc on 2026-12-21, with the neutral-root script and
this recipe through the bounded wrapper, from the clean tree at
`31e157383cfd` with Reverie at `0a6f77ec8e63` (binary sha256
`b7ccab22367fb29a44e9c4e32f48002e229b3d1ba8b7ddd6b0a30c8ac754f41d`).
Only its top-level `exe` is omitted; nothing else here has been edited,
relabeled or trimmed. The probe printed the seven FIXED lines and exited
1, the copy exited 0, its 608 bytes of stdout match the 0x1bb
recording's exactly, and a fresh copy's autopilot replay also exited 1
with byte-identical output. It was the current-version fixture until 0x1bd below. All four neutral recordings then were required by name in the host-environment and
neutral-root checks.

`1f300d73334a4be093482789696778f5/` is that same guest recorded again at
RECORD_VERSION 0x1bd on 2026-12-22, with this recipe through the bounded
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
RECORD_VERSION 0x1be on 2026-12-23, with this recipe through the bounded
wrapper, from master `85f6aadd9e1c` with the 0x1be change itself (binary
sha256
`141cf1a982dd62a8e4d72ed26014e0b290fea9cb59db20a335cfda97fa8a4511`). Only its
top-level `exe` is omitted; nothing else here has been edited, relabeled or
trimmed. The probe printed the seven FIXED lines and exited 1, the copy
exited 0, and its 608 bytes of stdout match the 0x1bd recording's exactly.
That recording now stays as a genuine refusal
(`a_genuine_0x1bd_recording_is_refused_by_its_version`), because an open that
confirms a fdinfo table, or a task a `self` or `thread-self` selector
named, now records one more read, of `/proc/thread-self`.
All five neutral recordings are required by name in the host-environment and
neutral-root checks.

When RECORD_VERSION moves, replay refuses the current recording by its
version: record it again with the script in that change, and update its ID in
the replay tests and in the host-environment scan.
binds the table by the recorded `cpu_table_digest`. When
RECORD_VERSION moves, replay refuses this recording by its version:
record it again the same way in that change, and update its ID in
that test and in the host-environment scan.

`d63cc2c14d654430880806126c1fb9bf/` is a recording of that same
guest at RECORD_VERSION 0x1ab, recorded separately: the
pre-split recording's `exec_files/` snapshot, byte for byte, was
saved as `/tmp/v2rec1a8/work/cpuid-v2-probe` and recorded on
2026-11-30 by a debug hermit binary built from this tree (binary
sha256
f94d6844e376b6fbfb714ba8131f9019704b327245db6ac7b78165439b578a3d)
under `hermit record start --cpu-profile=x86-64-v2
--base-env=minimal --data-dir=/tmp/v2rec1a8/store --
/tmp/v2rec1a8/work/cpuid-v2-probe`, run from `/tmp/v2rec1a8/work`
with the guest's stdout through a pipe, as above. Recorded on
the psABI table, the guest prints the seven FIXED lines in
`d63cc2c14d654430880806126c1fb9bf-expected-stdout.txt` and exits
1. The test
`a_current_recording_of_the_cpuid_probe_replays_on_the_table_its_digest_binds`
ran the psABI era's digest-gate
controls on it: a copy without its digest, one carrying the
legacy table's digest, and one renamed to the legacy table are
each refused by name before any guest runs. At 0x1ba the
digest-gate test runs on the current recording above instead, and
this one stays unedited as a genuine placeholder-version recording.
