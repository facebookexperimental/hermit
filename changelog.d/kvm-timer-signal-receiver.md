- On the KVM backend, a timer's process-directed signal now reaches the
  thread Linux chooses. A thread waiting in `poll` no longer runs the
  handler for a copy the running leader would take, the polling caller
  is counted in the receiver walk explicitly rather than by its queue
  representation, and a leader woken from `pause` by a signal of its own
  keeps the next alarm instead of giving it to a sleeping sibling. Tests
  that pinned older gaps now require Linux's behaviour: a POSIX timer's
  other signals, and a caught signal another process sends to a child in
  `poll`.
