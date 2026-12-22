# Find concurrency bugs with chaos scheduling

Chaos mode makes scheduling decisions from a seeded generator. Different seeds
explore different thread orders, and the same seed gives you the same order
again, so a failure you find is a command you can hand to someone else.

This isn't input fuzzing. Chaos varies the schedule and the randomness Hermit
supplies; it doesn't mutate inputs, keep a corpus or take coverage feedback,
and there's no libFuzzer or syzkaller integration to point at. Keep the input
fixed and vary the seed.

## One seed, then a survey

Freeze the program first, as `hermit quickstart --run` describes. A campaign
over a changing filesystem finds your filesystem, not your race.

```bash
hermit run --chaos --sched-seed=7 --epoch=2026-01-01T00:00:00Z \
  --base-env=minimal --timeout=120 -- ./program
```

`--sched-seed` controls the scheduler, `--rng-seed` the random data the guest
reads, and `--seed` is the fallback for both. Vary one at a time or you won't
know what a finding depends on.

Timeslice length matters as much as the seed. A race whose window spans a few
branches needs short slices, while another needs a thread to run far into its
work first, and no single value finds both. Let each seed draw its own:

```bash
mkdir -p out
for seed in $(seq 0 63); do
  hermit run --chaos --chaos-seeded-timeslice --sched-seed="$seed" \
    --epoch=2026-01-01T00:00:00Z --base-env=minimal --timeout=120 \
    -- ./program > "out/$seed.log" 2>&1
  echo "$seed $?"
done
```

Hermit prints the timeslice each seed drew. Short slices run much slower,
because every slice ends with a timer event, so some seeds in a survey will
take far longer than others.

## Running the campaign well

- Decide the oracle before you start. An exit status, a signal or a line of
  output all work, but write it down, and accept only the outcomes you named.
- A refusal isn't a finding. Exit 122 means Hermit declined the run, and 124
  means your timeout fired. A slow seed and a hung program look alike, so
  rerun a timeout with a longer bound before you call it a deadlock.
- Keep the interesting seeds and their logs, not everything. A few thousand
  full logs is a disk problem, and you can regenerate any seed on demand.
- Confirm a finding by rerunning its seed alone, then save its schedule with
  `--record-preemptions-to` so the order survives even if seed meanings change.
- Check `hermit host-capabilities`. If the branch counter isn't exact, the
  same seed isn't guaranteed to reproduce a schedule that has a timeslice, so
  confirm findings from such a host on one where it is.

Parallel workers are fine, since runs don't share state, but each run pins a
CPU and heavy load brings late-preemption refusals. More workers than cores
mostly buys refusals.

Once a seed fails reliably, `hermit quickstart --analyze` narrows it to the two
events whose order decides the outcome. `demos/03-chaos-concurrency/` shows
the loop on a small race, including a survey and a saved schedule.
