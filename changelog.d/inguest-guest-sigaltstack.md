- On the in-guest backends a guest can install, query and disable its
  alternate signal stack as on Linux, where a set used to receive EPERM and
  a warning. Signal phase 1 still can't run a SIGALRM handler on that stack,
  so `SA_ONSTACK` beside a usable one is EPERM, and `sigaltstack` while a
  SIGALRM handler is installed stays outside the phase's table. A refused
  SIGALRM handler's warning now names the phase's conditions rather than
  claiming the feature is unsupported.
