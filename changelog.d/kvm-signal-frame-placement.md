- KVM signal frames now stand where the reference Linux kernel puts them.
  Hermit reserves that kernel's 2,444-byte XSAVE width when it places a
  frame, while the image inside stays the fixed KVM machine's truthful
  832-byte x87/SSE/YMM state, so stack addresses below a handler match the
  ptrace reference on that host class without claiming host-only state the
  vCPU doesn't have. A marginal alternate stack that only held the smaller
  frame now gets Linux's frame-failure outcome.
