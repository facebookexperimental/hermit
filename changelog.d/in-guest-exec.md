- A program under `--backend=liteinst` or `--backend=in-guest-trap` can now
  execute another program, which then runs under the same backend with the
  clock, random state, descriptors and thread ids its process had. Before, any
  `execve` ended the run with a policy refusal, so a shell could run only its
  builtins.
  - Hermit still refuses, by name, the exec of a statically linked program.
    A program whose own loader skips the in-guest runtime runs to its end
    outside Hermit's control, and then the run fails by name.
  - These runs still need `--max-timeslice=disabled`.
