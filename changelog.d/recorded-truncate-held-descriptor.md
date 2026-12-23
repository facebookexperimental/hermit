- A recorded pathname `truncate` now stays bound to the file it
  acted on. The recorder used to truncate the name and then
  resolve the name again, so a file replaced -- or a symlink
  retargeted -- between the two could make replay truncate a
  different file's backing, and a failed probe crashed the
  recording. The recorder resolves the name once into a held
  descriptor and truncates through that descriptor, pinning the
  same object from the tracer when the guest's table is full.
  When it can't bind the call, the guest's own `truncate` still
  runs exactly as Linux would run it, and a success marks the
  recording as one replay refuses instead of guessing. Replay's
  descriptor-table exit accounting also belongs to one replay
  now, so overlapping replays in a process no longer charge
  each other for an anomaly.
