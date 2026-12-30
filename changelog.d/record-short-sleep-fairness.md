- `hermit record` with real time no longer lets a thread that sleeps for a
  few microseconds at a time keep the CPU while its siblings wait. A
  host-clock expiry wakes its thread behind work that queued first, as
  Linux wakes a sleeper without running it ahead of every other runnable
  thread, so a program whose parent polls a counter with short sleeps
  records in about the time it takes to run.
  - The recording format moves to 0x1bf, because turn order changes
    wherever a host-clock wait expired beside queued work, and replay
    refuses an older recording by its version rather than meeting expiry
    points that no longer line up.
