- `hermit run --backend=kvm` starts a `#!` script as Linux does, by the rules
  it already used for a guest's own exec. Hermit had a second copy of those
  rules for a run's first program, with differences:
  - The rest of a script's first line is one argument now. It was split at
    spaces, so `#!/usr/bin/awk -f` worked, but an argument with a space in it
    arrived as two.
  - Five scripts may follow one another, as on Linux. The limit was four.
  - An interpreter that may not be executed is refused. It used to run if it
    was named by a script that is itself an interpreter.
