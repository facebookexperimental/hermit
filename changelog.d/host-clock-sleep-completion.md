- A host-clock sleep under record now ends by the host clock
  alone. A computing sibling that carries virtual time past
  the sleep's twin and then sends a caught signal gets EINTR
  with the real time left, where the sleep used to return
  success seconds early, and a signal sent after the deadline
  can't turn the expiry into EINTR either. Replay repeats both
  answers from the recording, whose version moves to 0x1bd
  because a fixed recording gains a clock read older ones
  don't have. An explicit `--sleep-registration=when-chosen`
  is refused by name under record or replay with real time,
  since the scheduler files every queued host sleep before it
  reads the clock.
