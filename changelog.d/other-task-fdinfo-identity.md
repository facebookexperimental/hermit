- Another task's `/proc/<task>/fdinfo/<n>` now describes that task's
  file. Detcore used to take the identity from the reader's descriptor
  of the same number, so a rendering in that slot answered for the
  other file, its lock lines included, and an empty slot failed the
  read with `EBADF`. Lock lines Detcore can't vouch for are refused by
  name instead. The flags are still the kernel's, so a status flag
  Detcore set privately on a guest pipe or socket can show there
  where the owner's own fdinfo hides it. A `--verify` run that meets such a refusal now shows
  what the guest printed before it, while keeping the refusal's exit
  status and claiming no comparison.
