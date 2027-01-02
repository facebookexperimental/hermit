- Under `--backend=in-guest-trap` and `--backend=liteinst`, a call that reads,
  writes or sets the flags of an eventfd or signalfd received from another
  process (`SCM_RIGHTS`) now ends the run with a refusal that names the call
  and the descriptor. Before, the call failed with `EBADF`, as if the
  descriptor were closed, and the program went on from that wrong answer.
  - Closing, duplicating, polling and passing on such a descriptor work as
    before. `--backend=ptrace` and `--backend=kvm` serve all of these calls.
  - With `--allow-unsupported-syscalls`, and under `hermit record`, the call
    still fails with `EBADF`.
