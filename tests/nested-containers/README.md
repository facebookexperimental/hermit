# Nested containers under Hermit: prototype acceptance harness

The harness for the 2026-12-08 overnight prototype (branch
`hermit-bot3/nested-containers-r1`): Hermit (ptrace backend, `--strict`) as the
root process of `podman build` (stage S1) and `podman run` through conmon and
crun (stage S2), in the rootful-inside-the-guest form of the 2026-12-04
isolation report. It is prototype evidence, not a CI suite.

## Layout

- `scripts/s0-make-base.sh`: builds the offline base image inputs from host
  binaries (bash, a few coreutils, their libraries; all 0:0, fixed mtime) into
  `inputs/base-rootfs.tar` and `inputs/base.oci.tar`. Re-running it on a host
  with the same RPM versions reproduces bit-identical files; `inputs/base.sha256`
  records the digests and RPM versions measured on devbig449.
- `scripts/h1-podman-build.sh WORKDIR`: S1. Imports the pinned base image into
  empty private storage and runs `podman build` of a one-step Containerfile
  (`FROM` + `RUN echo hermit-nested-build > /built.txt`) with vfs storage,
  `--isolation chroot`, `--network host`, `--security-opt seccomp=unconfined`,
  the cgroupfs manager and file locks. Prints `s1: RESULT image_id=...`,
  `manifest_digest=...` and the sha256 of a `podman save` oci-archive.
- `scripts/h2-podman-run.sh WORKDIR [IMAGE.oci.tar]`: S2. `podman run --rm`
  through conmon and crun (`--network host --cgroups=disabled`, a devpts mount
  without gid=5, an output bind), of the given image (the image S1 built) or
  the base image. It runs inside one guest `unshare --cgroup` and mounts
  cgroup2 at /sys/fs/cgroup itself (crun requires a cgroup2 there). Storage
  driver from `NC_STORAGE_DRIVER` (overlay or vfs). Prints
  `s2: RESULT output_sha256=...`.
- `scripts/h12-pipeline.sh WORKDIR`: S1, then S2 of the image S1 just built,
  in one guest (the same-head pipeline). Prints both scripts' RESULT lines.
- `scripts/accept.sh BIN s1|s2|pipeline OUTDIR [BACKEND]`: one
  `run --strict --verify --verify-strict --verify-json` run plus two fresh
  `run --strict` runs, each with a fresh private `/run` and a fresh work tmpfs
  under the guest's `/tmp`, `--base-env=minimal`, `--workdir` from
  `NC_WORKDIR` (default `/`), and NSS pinned by a files-only
  `inputs/nss/nsswitch.conf` bound into Hermit's private `/etc`. `S2_IMAGE`
  passes an image archive to `h2`; `NC_HOST_COVERS` names a host-covers file
  for the receipt. The receipt's `meta.txt` records the binary's own stamped
  commit (`hermit version --json`; build with `HERMIT_STAMP_GIT_SHA=1`),
  resolved in the repository (`NC_REPO`, default this checkout), as
  `provenance=ok` or the reason it is not; `OUTDIR/harness` archives the
  exact scripts the run used. It ends with `l2-decide.sh OUTDIR`, whose line
  and exit status are its own.
- `scripts/fresh-tally.sh BIN s1|s2 OUTDIR N`: N more fresh runs, tallied.
- `probes/probe-ns.sh`, `probes/run-probe.sh BIN ptrace|kvm OUTDIR`: one
  namespace/mount operation per Hermit run (so one named refusal does not hide
  the rest); `probes/native-all.txt` is the native oracle from a rootless
  fixture.
- `repro/sigchld_epoll.c`: the minimal reproduction of
  https://github.com/facebookexperimental/hermit/issues/579.
- `repro/sigchld_signalfd.c`: a parent waiting on a blocking SIGCHLD signalfd
  (by `read` in its main thread or a second thread, `poll` or `epoll_wait`)
  while its children exit and record their exit times, as conmon reads one;
  before the signalfd was made physically nonblocking the read rejoined the
  schedule at a host-timed turn.
- `scripts/guest-l2.sh BIN OUTDIR GUEST [ARGS...]`: one guest, as one
  `run --strict --verify --verify-strict --verify-json` run and one
  `--log info` run, each with a fresh work tmpfs at the guest's `/tmp/w`. It
  ends with `l2-decide.sh --guest OUTDIR`.
- `scripts/l2-decide.sh RUN_DIR` or `--guest DIR`: the one L2 decision for an
  `accept.sh` receipt or a `guest-l2.sh` folder. It prints one line,
  `L2: claimed: ...` (exit 0) or `L2 CLAIM BLOCKED: ...` naming every failed
  term (exit 1). A claim needs every term of one conjunction:
  - Hermit's typed verification report: verdict `matched` (any other verdict,
    or none, blocks by name), `verified`, `bitwise_parity`, nonzero and equal
    compared counts, virtual time, startup observed from the first
    instruction, and guest exit 0. Both runs' runtime must be on one recorded
    backend, with no host mount followed and no exit reconcile left untaken.
  - The invocations: rc 0. A receipt also needs `provenance=ok` and must not
    be an experiment run.
  - Each run's output: no unobserved-receive warning (Hermit's warning is
    parsed for its counts, and any other line naming unobserved buffers also
    blocks), and no `HERMIT_HOST_TIMED_*`, `HERMIT_HOST_MOUNT_FOLLOWED` or
    `HERMIT_EXIT_RECONCILE_NOT_TAKEN` line.
  - For a receipt, the same nonempty set of RESULT lines (the digests) in all
    three runs.
  A missing or unreadable fact blocks by name.
- `scripts/l2-decide-selftest.sh`: planted cases for `l2-decide.sh`. A clean
  receipt and a clean guest folder must be claimed. Every planted violation
  must be blocked, naming its term; the planted cases include a copy of a
  `no_result` receipt's shape (verify rc 122, run2 refused by policy).
  It prints a count, and exits 1 if any case is unexpected.
- `scripts/unshare-mutants.sh [--list] [NAME...]`: the mutants of Detcore's
  descriptor-table unshare, close_range(CLOSE_RANGE_UNSHARE), the holders an
  exit leaves, a vfork's shared address space and the unshare checks, each
  applied in turn and run against the one test that must catch it (KILLED or
  SURVIVED), then reverted; it exits 1 if any survives. These are the review
  seat's findings F3, F8 and N1 to N3. It rebuilds Detcore for each mutant;
  `JOBS` caps cargo's parallelism (default 8).
- `guests/overlay-temp-names.py /tmp/w`: three overlays in turn, each
  mounted, a lower file removed through it (a whiteout), unmounted with
  umount2, and its `<workdir>/work` listed; the second overlay's work
  directory is named `w,x y`, which the kernel shows octal-escaped in the
  mount's options. Under Hermit the listings show `#80000000`, `#80000001`
  and `#80000002` (the run's one sequence of overlay temporary names);
  natively they show the host counter's names.

Every Hermit run goes through `$SAFEHERMIT` (default `safehermit` on PATH).

## Declared input pins

- The guest's environment: `--base-env=minimal` (the scripts also re-exec
  under `env -i`).
- NSS: the host's `nsswitch.conf` names nss_altfiles, whose
  `/usr/lib/passwd` and `/usr/lib/group` the host rewrites in place, by
  rename, about every 15 minutes. That changes an input mid-run, and a rename
  over a bind target detaches the bind in every namespace, so the harness pins
  NSS by binding a files-only `nsswitch.conf` into Hermit's private `/etc`.
  This holds an input fixed; it relaxes nothing in Hermit.
- The base image and, for S2, the S1-built image are files pinned by sha256.
- The guest's stdout and stderr: a pipe, never a host file. Hermit hands the
  guest the inherited descriptors, and `fstat` of a regular file shows its
  size. When the output file also held safehermit's own preamble (run ids and
  CPU probe values, whose length varies per run), that size reached the guest:
  podman read 2595 bytes in one run and 2596 in another. The scripts therefore
  pipe the guest's output through `cat` into the result file, and take the exit
  status from `PIPESTATUS[0]`. This pin AVOIDS a real Hermit defect rather
  than declaring a legitimate input: the host size of an inherited
  regular-file stdio reaching the guest through `fstat` is against Hermit's
  own stdio contract. Filed as bead dh-1g4sn8; the pin stays only until
  that is fixed.
- safehermit's resource options: `fresh-tally.sh` uses the same ones as
  `accept.sh` (`--sh-cpu-cores 8` and the memory, task and CPU-time bounds). A
  cgroup2 filesystem the guest mounts shows the launcher's cgroup limits, and
  every Go runtime start in S2 reads `/sys/fs/cgroup/cpu.max`: `max 100000`
  under a plain launch against `800000 100000` under `--sh-cpu-cores 8`, which
  moved S2's output times. Equal options hold that input fixed across the
  scripts. Hermit itself should not show the launcher's cgroup to the guest;
  that is an open defect, filed as bead dh-h8nceo, not a pin it can rely on.
- The working directory: every run starts from `/` (the scripts make their
  paths absolute and `cd /` before safehermit). The guest inherits Hermit's
  working directory, and its length changes how much work the guest's shell
  does at start-up. Measured on S1: started from one directory, 32 of 32
  runs gave image `13dd1920...`; started from another, 9 of 9 gave
  `2a242230...`, with the first step already 930 ns later.
- Signal dispositions: as safehermit's transient unit leaves them. The guest
  starts with `SigIgn: 0000000180300000`: SIGTTIN and SIGTTOU, which Hermit
  sets, and signals 32 and 33, which the unit leaves ignored. The value was
  identical whether the script ran plain, under `env --default-signal`, or
  under `nohup`, so the scripts' own dispositions do not reach the guest
  through safehermit. Hermit passes inherited dispositions through on
  purpose (`nohup hermit run prog` keeps SIGHUP ignored), so they are a
  launch input and must be declared, not reset.

## Results measured at hermit 7224039f, reverie d2010d5 (devbig449)

ptrace backend, default log level, no relaxations:

- S1: verify run `bitwise_parity: true`, 504123/504123 INFO records; 15 of 15
  invocations give image `c0741cbdb7f92964da33fcab142875a22c4ab33b62d254b15571fe08ffe53694`,
  manifest `sha256:ae6db6af77e934bca1c330ebbe0005f86a91305165282f49ee6468770c24eb24`.
- S2 of the S1-built image (an S1 run that also exports its archive,
  sha256 `b160ea52dfda8e6e23b045ac3b616192ce1cb9d400d0b98a9e55a3767a332f81`),
  overlay storage: verify `bitwise_parity: true`, 205927/205927; 15 of 15 give
  output sha256 `be1fbd86ae55cd63300e3b8beeca96205d6134ae3f282581a521b8deb6c132d3`,
  the native fixture's value.

At hermit 1679601f (same host, ptrace backend, default log level, no
relaxations), `scripts/guest-l2.sh BIN OUT guests/overlay-temp-names.py /tmp/w`
gives verify `bitwise_parity: true`, 2374/2374 INFO records, and the listings
above.

The digests depend on the host's binaries in the base image and on its RPM
versions; on another host, compare runs with each other, not with these.
