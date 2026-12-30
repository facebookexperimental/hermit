- Full validation now runs all seven seeded chaos cells on `--backend=kvm`,
  where the catalogue used to say chaos scheduling was unsupported there.
  Chaos itself already worked on KVM, so what changed is the evidence and
  the selection: each cell passed a census beside its ptrace control and
  then ten of ten fresh first attempts, seed for seed as on ptrace. The
  choice tape and the access trace still refuse KVM by name, and `analyze`
  still localizes a KVM decision without guest stacks.
