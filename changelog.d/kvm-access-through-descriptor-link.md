- On the KVM backend, `access`, and the `stat` and `lstat` system calls made
  directly, now follow a symbolic link that leads through one of the guest's
  own `/proc/self/fd/N` links to a name below that descriptor, as Linux does.
  They used to be refused, while `faccessat` and the C library's `stat`
  already worked.
  - Those calls and `statx` now also resolve such a link by Linux's rules
    where they did not: one limit of 40 links covers the whole path, a
    relative path starts at the directory the guest holds rather than at a
    path to it, and a final `/` after a descriptor link does not need
    permission to search the directory. A link that `fs.protected_symlinks`
    or a `nosymfollow` mount does not let the guest follow is no longer
    followed. A sysfs name Hermit hides is missing below every descriptor a
    link leads to, and only where the lookup reaches it.
  - `open` follows the same rules up to the last name of its path. A symbolic
    link there gets a limit of its own, and a final `/` after a descriptor
    link still needs permission to search the directory.
  - KVM still refuses such a link, with `ELOOP` or another error, where it
    leads to the descriptor itself with nothing after it, or to a descriptor
    open on one of the `/proc` directories Hermit serves itself, and where
    the path to it starts in `/dev`. It also still refuses the link as the
    last name of an `open`, and anywhere in the path of `readlink`, `chdir`,
    `statfs`, `truncate`, `inotify_add_watch`, the extended attribute calls
    and the calls that make, remove or rename a name.
  - What Hermit cannot decide below a descriptor, `access`, `open`, `stat`,
    `lstat` and `statx` now refuse with `ELOOP`, also where the path names
    the descriptor link itself, which used to be left to the host: a path
    that leads through more names than fit in one, a directory whose own path
    KVM does not report, and a last link, in a sticky directory every user may
    write, whose owner is outside the user namespace, as is the directory's
    or the caller's.
