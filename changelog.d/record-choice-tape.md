- `hermit record start --chaos --choice-tape=FILE` records under the
  schedule a choice tape makes, so a failure a fuzzing tape provokes can be
  replayed under GDB. The recording holds its own copy of the tape, and
  replay answers choices from it without being given the tape again.
  - A replay given a different tape, or a recording whose tape is gone, is
    refused by name rather than replayed seeded. Recording still takes no
    `--choice-controller`, whose answers aren't recording content, and a
    tape's choices under the recording configuration aren't the ones it
    meets under `hermit run`.
