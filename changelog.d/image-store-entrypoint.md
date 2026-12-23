- Images from the local podman store no longer keep files the image
  deleted, and `hermit run --image` takes `--entrypoint`. The store
  materializer looked only for a tar layer's `.wh.` markers, while
  overlay storage writes a same-name character device 0:0 for a
  deletion and marks an opaque directory with an extended attribute,
  so deleted files came back — loudly where a later layer re-added the
  path and met the device node, quietly otherwise. The merge now runs
  inside podman's user namespace, honours whiteouts and opaque
  directories, settles every destination the copy creates so a lower
  layer's symlink or FIFO can't aim a later layer's file outside the
  tree or hang it, clears a partial tree an interrupted run left, and
  refuses a layer it can't read whole; store cache keys name the
  merge, so trees built the old way are rebuilt rather than reused. `--entrypoint` follows podman's flag for the shapes that
  mean something: an empty value or `[]` clears the image's
  `Entrypoint`, a plain value is one program, a JSON array is a
  program with arguments, and touching it resets the image's `Cmd`.
  A value podman would misparse, such as malformed JSON, is refused by
  name instead.
