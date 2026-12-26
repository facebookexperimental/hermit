- A recording made through the library, where the guest doesn't get a fresh
  PID namespace for each run, now replays a guest that read its own
  `/proc/self/fdinfo` or `/proc/self/stat`, `/proc/thread-self/stat` or
  `/proc/thread-self/status`. Hermit was comparing the recording's
  descriptor link, which spells the recording's pid, against the replay's
  pid, so replay treated the guest's own file as another task's and diverged
  from the recording. It now reads `/proc/thread-self` through the recording
  and confirms the link in the recording's numbers, which also covers an
  inherited outer `/proc` whose mount numbers tasks otherwise than Detcore
  does. The selector check covers `timerslack_ns` too, but that file sits at
  the standard proc level, so it isn't admitted at the minimal level at all,
  and its nested read binding is a separate shape besides; this doesn't make
  it readable everywhere. A sibling thread's fdinfo, opened by a thread that
  isn't that sibling, has no recording numbers to confirm against, so both
  runs leave it unbound and refuse its lock lines by name.
  - The recording format moves to 0x1be, because such an open records one
    more read. Older recordings are refused by their version, as usual.
