- A `--cpu-profile x86-64-v3` run writes nothing under the cache home any
  more. The probe's calibration now lives beside its lock and the decided
  verdict in the runtime directory, which is where the rest of that per-boot
  state already was, and its key bound the boot either way.
