- On the ordered KVM backend, `waitid` now accepts `WSTOPPED` and `WCONTINUED`
  instead of answering `EINVAL` for options Linux names as valid. No KVM
  child can stop, because Hermit refuses a stop signal's send by name, so
  these waits never have an event to report: a poll returns zero with the
  `siginfo` fields zeroed while a matching child lives, and a selector
  holding only zombies returns `ECHILD`, polled or blocking, since Linux
  makes a zombie eligible only through `WEXITED`. `WEXITED` beside either
  bit keeps reporting and reaping the exit. The one case Hermit still can't
  serve is a blocking wait for stop or continue events alone over a broad
  selector (`P_ALL` or `P_PGID`) with a live child to wait on, which it now
  refuses by name (exit 122, or `EOPNOTSUPP` with
  `--allow-unsupported-syscalls`) rather than polling. A blocking wait on
  one child, by pid or pidfd, parks as Linux's does and ends in `ECHILD`
  when that child exits. Linux would have ended some of the refused broad
  waits too, with `EINTR` when a caught signal arrived or `ECHILD` once the
  last matching child exited, so the refusal does turn away programs that
  would otherwise have finished.
