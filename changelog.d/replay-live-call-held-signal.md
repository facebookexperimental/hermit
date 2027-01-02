- Replay no longer retries a live guest call that a signal stopped
  before it ran. The tracer holds that signal rather than leaving it
  pending, so a retried wait such as `rt_sigsuspend` slept for a
  wakeup nothing could still send, until Hermit refused it by name
  after 30 seconds. Replay now injects those calls once, as recording
  already did, which lets Detcore apply Linux's restart rules.
