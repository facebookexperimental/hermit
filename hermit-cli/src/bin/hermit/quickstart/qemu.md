# Boot Linux in QEMU under Hermit

QEMU is a Linux program, so Hermit can run it and control the machine QEMU
emulates. Use QEMU's TCG software emulator with one emulated CPU. Hardware
virtualization through KVM isn't deterministic under Hermit, and
instruction-count timing can't be combined with multi-threaded TCG, because
QEMU refuses that combination itself.

## Start with the demo

From a Hermit checkout, `demos/09-qemu-busybox/run.sh` boots a pinned kernel
with a BusyBox userland, runs a fixed workload and powers off. It's the
smallest whole-machine check that your host can do this at all. A boot takes
minutes, not seconds, and strict mode needs usable performance counters.

For your own kernel, `docs/QEMU_BOOT.md` has the full command and the
initramfs build. The parts that carry the determinism are these:

```bash
timeout --kill-after=10s --signal=TERM 180s \
  hermit --log error run --strict --epoch=2026-01-01T00:00:00Z -- \
  qemu-system-x86_64 -nodefaults -nic none -m 256M \
  -accel tcg,thread=single -smp 1 -icount shift=0,sleep=off \
  -rtc base=utc,clock=vm -kernel ./bzImage -initrd ./initramfs.cpio.gz \
  -display none -serial stdio -monitor none -no-reboot \
  -append 'console=ttyS0 panic=-1 rdinit=/init'
```

`-icount shift=0,sleep=off` derives QEMU's virtual time from guest
instructions instead of host wall time. Without it the guest kernel can see
clocks that disagree with each other and panic during timer setup. Turning off
Hermit's time virtualization isn't a fix, and `--strict` refuses it.

## Decide what success means

QEMU can exit successfully after a guest panic, so an exit status alone proves
little. Require a marker your init program prints when the workload finishes,
and treat a panic or a timeout as a failed boot. Keep `--log error` for an
interactive boot, because the verbose trace of a whole kernel boot is large.

A successful boot also isn't proof that two boots match. To compare them, add
`--verify --verify-strict --verify-json=report.json` and read the report, as
the demo's `VERIFY=1` mode does. Expect it to take several times as long as
one boot, with nothing from the guest until both runs and the comparison are
done.

## Where this stops today

One emulated CPU, TCG speed, and a long wait are the practical envelope.
Booting, snapshots and reading guest memory are covered by demos 5 to 7 and 9.
Searching a whole operating system for a race with chaos seeds is a different
matter: it hasn't been shown to find kernel bugs at a useful rate, and each
attempt costs a boot. If you already have a kernel crash that reproduces in
QEMU, a strict run plus a snapshot is the supported path. Don't budget a
weekend for a four-CPU campaign on the strength of this page.
