- A replay of a masked wait (`ppoll`, `pselect6` or `epoll_pwait` with a
  temporary signal mask) that a timer interrupted no longer commits the
  interrupted turn at the time before the timer. The scheduler now moves
  committed time with a host-clock expiry in the pass that pops it, rather
  than at its next snapshot. That turn's committed time no longer depends
  on an empty pass happening to follow, and every virtual event the
  advance makes due pops in that pass too.
