- A gated wait no longer refuses a run because a preemption stop the backend
  can prove is its own stopped one of its probes. Detcore compares the
  backend's held signal, with its generation and siginfo, across each
  injection and cross-checks it against `/proc`; only that proof earns
  harmless treatment in a wait with a deadline, while a late stop over a
  precious or unaccounted hold still refuses rather than drop a guest signal.
  - An unbacked late timer notification stays unproven and keeps the refusal,
    and a backend that can't name its hold keeps today's behavior throughout.
