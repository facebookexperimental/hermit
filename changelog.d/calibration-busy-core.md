- The x86-64-v3 host qualification no longer counts a TLB-flush or
  performance-monitoring interrupt twice when it checks its interrupt
  counter against the kernel's totals, and on Intel it keeps the sibling
  hyperthread busy while it calibrates. The counter reads high on some
  Intel hosts when that sibling isn't busy, which refused hosts for a
  measurement condition rather than a host fact. No tolerance changed. The spinner is
  Intel-only, while the parser fix applies everywhere.
