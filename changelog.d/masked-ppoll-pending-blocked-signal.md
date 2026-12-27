- A masked `ppoll` now refuses by name when it can't promise Linux's mask
  for the ending signal while a signal its temporary mask blocks is still
  pending. Host timing used to choose whether that state refused or
  completed, and the completing shape delivered the interrupting signal
  under the guest's own mask, where the blocked signal could nest inside its
  handler in a way no Linux run permits. Endings the kernel provably owned
  keep working, including a signal only the temporary mask lets in and an
  ignored one, as do ready descriptors and timeouts. Masked `pselect6` and
  `epoll_pwait` still share the older window, and so does a zero-timeout
  masked `ppoll`.
