- `/proc/locks`: a guest whose list is longer than a page gets the list as
  of one moment. The kernel prints the file a page per `read` and restarts
  its walk at every `read`, so a lock the host took or released between two
  reads could make a row appear twice or go missing, at moments the host
  chose, and the guest's list could differ between two runs. Detcore now
  reads such a list again from offset 0 until two passes show the guest the
  same rows, none of them twice (the locks of other processes, which it
  drops from the file, may change as they like), and refuses the read by
  name (exit 122, or `EOPNOTSUPP` with `--allow-unsupported-syscalls`) when
  eight passes never do, when it cannot tell which rows of a pass are the
  guest's, or when the descriptor cannot seek back to offset 0 to read the
  file again (every later read through that open file description is then
  refused too). A list that one read returns is read once, as before; a pass
  of one read that follows another pass is checked for a row shown twice, as
  any later pass is. A recording keeps every read and every rewind of every
  pass, so a replay takes the same passes and ends where the recording did.
  Two passes that both skip the same row still agree, since a skipped row
  leaves nothing to see; and a list that itself shows one of the guest's rows
  twice, over several reads, is refused.
