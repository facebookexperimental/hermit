- A `--chaos` slice now ends once its committed turns number one maximum
  timeslice of nominal turn charges, at every maximum, including the small
  ones `--chaos-seeded-timeslice` draws and the raised bound a crashed
  process takes. A 400-turn floor used to nullify that bound below the
  default, and one turn charge of the thread's own time stayed under the cap
  as well, so four threads looping on 10 us timed futex waits took 237,709
  loops and held a compute worker for 125.7 s of virtual time at a 5.1 ms
  maximum; they now take 16,661 loops and 10.6 s. Chaos schedules change
  wherever turns spend a slice, the default included, since the cap's floor
  is gone there too, so a seed that found a race before may not find it now.
  - Slices of a few hundred branches still cost what they cost. A guest with
    100M retired branches doesn't finish in 120 s when a seeded draw gives
    it 100 branches a slice, and Hermit's notice says so.
