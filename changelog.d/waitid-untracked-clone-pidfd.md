- A blocking `waitid(P_PIDFD)` now reaps the child when the pidfd came
  from a clone Hermit doesn't track, which is the vfork pidfd Go's
  `os/exec` waits on; that wait briefly refused the whole run instead.
  The wait resolves the descriptor at its own entry and keeps the process
  while it parks, so another thread closing or reusing the number can't
  change what's waited for.
  - A pidfd naming a process Hermit doesn't know answers `EOPNOTSUPP`,
    so a guest with a `wait4` fallback can take it, while a regular file
    and a reaped pidfd get Linux's `EBADF` and `ECHILD`.
