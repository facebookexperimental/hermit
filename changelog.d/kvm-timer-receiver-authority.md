- On KVM, a POSIX timer signal now reaches the thread Linux chooses for it:
  a sibling asleep in `poll` no longer takes the copy at its next probe, a
  sibling poller leaves a SIGALRM whose taker is another thread, and a
  leader that an earlier signal of its own woke no longer loses the alarm
  beside it. A backend-served suspend wake records no time, so its
  same-signal case goes to a sibling; a same-process send is bounded by its
  wake's commit point, so one committed at or after the copy's instant does
  too, and another signal is subtracted in both. SIGALRM is chosen at the
  selection pass, so two SIGALRM timers due together can still differ.
  Real-time
  timer signals aren't covered by the selection pass.
