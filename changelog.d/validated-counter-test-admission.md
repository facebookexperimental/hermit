- The internal Buck integration tests now measure a remote-execution
  worker's retired-branch counter before they run a case whose exact
  stderr needs it validated. A worker whose counter passes Reverie's
  validation runs and judges the case as before, while an AMD SpecLockMap
  absence becomes a counted skip that names the measured failure. Other
  inexact counters and probe errors still fail by name, and no exact
  stderr assertion changed.
