- Cargo 1.100 replaces its shared `deps/` directory with a directory
  per compilation unit, so Hermit's install staging, its in-guest
  runtime lookup and the compatibility producer now read both layouts
  exactly rather than guessing a depth. A test executable finds the
  runtime Cargo uplifted to its profile root, and an installed binary
  still can't pick one up from above `bin/`. A library no selection
  asked for has no predictable copy any more, so those paths refuse
  by name instead of using whichever variant Cargo linked last.
