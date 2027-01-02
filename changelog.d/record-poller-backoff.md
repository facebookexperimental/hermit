- `hermit record` no longer retries a blocked call as fast as the host
  allows. The scheduler backs off in real time while every queued thread is
  waiting on something another must do, which keeps a pipe read that waits
  out a child's sleep from burning a core and writing megabytes of
  `--log=info` output, and recordings of such programs get smaller.
  - Replay, `hermit run` and `--verify` are unchanged. A timeout that runs
    on virtual time alone keeps its retries, since only they can bring it
    nearer, and data that arrives with no filed deadline can be noticed up
    to about 11 ms later than a busy spin would notice it.
