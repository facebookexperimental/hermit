- On the KVM backend, a guest that calls `mprotect` across a hole in its
  stack now keeps the pages Linux applied before the hole, and
  `/proc/self/maps` lists the result. LinuxEmu used to refuse the call
  whole, lose track of the stack window, and leave Detcore nothing to
  render, so the read stopped the run by name. Another process's `auxv`,
  `environ` and `io` also answer as Linux's `ptrace_may_access` decides
  them there: a caller without `CAP_SYS_PTRACE` can read a dumpable target
  whose permitted capabilities its effective set covers, where Detcore
  once refused it because the kernel beneath serves no `/proc` to ask. A
  setuid exec still isn't modeled as nondumpable.
