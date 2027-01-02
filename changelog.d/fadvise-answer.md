- `fadvise64` now answers as Linux does instead of always succeeding. Detcore
  forwards the call to the backend, so a pipe gets `ESPIPE`, a closed or
  `O_PATH` descriptor gets `EBADF`, and bad advice or a negative length gets
  `EINVAL`.
