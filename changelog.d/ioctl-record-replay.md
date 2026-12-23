- Record and replay no longer panic on ioctl requests Hermit's decoder did not
  model (https://github.com/facebookexperimental/hermit/issues/546). Recording
  a successful call to one of 40 common terminal or socket requests, such as
  `FIOASYNC`, `TCGETA` or `FIOGETOWN`, crashed the recorder, and replaying a
  failed one crashed the replayer; they now record and replay as Linux
  answered them.
  - Under `hermit record` and `hermit replay`, `ioctl(TIOCGPTPEER)`, which
    glibc's `openpty()` issues, stops the run by name with exit 122 and
    `HERMIT_POLICY_REFUSAL class=policy-refusal`
    (https://github.com/facebookexperimental/hermit/issues/555). `hermit run`
    is unchanged.
  - A successful `TIOCLINUX` during recording marks the recording as one
    replay must refuse, and says so at the end of the recording. Replaying it
    refuses before the guest starts. A recording without that mark refuses at
    the event. Both exit 122. Its failures record and replay exactly.
  - Replaying any recording marked as not replayable now exits 122 with the
    policy class, where it exited with an ordinary error before.
  - The recording version moves, so recordings made before this change are
    refused by name, and older Hermit binaries refuse recordings made after it
    by name instead of crashing.
  - Library callers: `hermit_replay::spawn_tracer` refuses a configuration
    that is not a replay configuration, before the guest starts.
