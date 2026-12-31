- `hermit run --backend=in-guest-trap` and `--backend=liteinst` now build
  their shared in-guest runtime with fixed syscall gates, so the runtime's
  gates and signal restorers sit at the same address in every program
  image, and a syscall the runtime itself makes that another seccomp filter
  traps is named instead of ending the run unnamed. Hermit's launcher
  still refuses an inherited filter unless the run asks it not to. This
  changes every in-guest run without adding a flag, and it doesn't by
  itself let a guest exec another program.
