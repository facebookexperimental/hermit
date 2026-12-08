#!/usr/bin/python3 -I
# overlay-temp-names.py TOP [CASE]
# End-to-end check of Detcore's overlay temporary-name presentation, as root in Hermit's
# container. overlayfs links each whiteout to one it keeps in <workdir>/work, named "#%x" from
# one counter for the whole host; Detcore presents that name from the run's own sequence once
# the kernel releases the overlay, and refuses a guest's reading of the work directory before.
#
# CASE (default "three"):
#   three    three overlays in turn, each mounted with mount(2), a lower file removed through it
#            (a whiteout), unmounted with umount2, then <workdir>/work listed. Overlay "b" has a
#            work directory named "w,x y", given in the mount data with overlayfs's backslash
#            escape, which the kernel shows octal-escaped (\134\054 and \040) in its options.
#   live     the work directory listed while the overlay is mounted and holds the whiteout:
#            the run stops by name.
#   empty    the work directory listed while the overlay is mounted, before anything made a
#            temporary file there: the listing reveals no host name and is Linux's answer.
#   several  a bind mount of the overlay, the overlay unmounted, then the bind: one rename, at
#            the last unmount, when the kernel releases the superblock.
#   detach   the overlay mounted on a tmpfs that a lazy unmount (MNT_DETACH) detaches with it.
#   held     the overlay lazily unmounted while a file in it is open (the kernel keeps it), the
#            file closed, then the work directory listed: the run stops by name.
#   chroot   the overlay unmounted by a child whose root chroot moved to the overlay's base,
#            beside an unrelated directory at the path the old resolution named: only the
#            overlay's own work directory is renamed.
import ctypes, os, sys

libc = ctypes.CDLL(None, use_errno=True)
MNT_DETACH = 2


def check(rc, what):
    if rc != 0:
        e = ctypes.get_errno()
        raise OSError(e, f"{what}: {os.strerror(e)}")


def overlay(base, workdir="w", spelled="w", target=None):
    for d in ("lo", "up", workdir, "m"):
        os.makedirs(os.path.join(base, d), exist_ok=True)
    with open(os.path.join(base, "lo", "f"), "w") as f:
        f.write("lower\n")
    target = target or f"{base}/m"
    os.makedirs(target, exist_ok=True)
    data = f"lowerdir={base}/lo,upperdir={base}/up,workdir={base}/{spelled}"
    check(libc.mount(b"overlay", target.encode(), b"overlay", ctypes.c_ulong(0), data.encode()), f"mount {base}")
    os.unlink(f"{target}/f")
    return target


def show(name, base, workdir="w"):
    work = sorted(os.listdir(f"{base}/{workdir}/work"))
    upper = sorted(os.listdir(f"{base}/up"))
    print(f"overlay {name}: work={work} upper={upper}", flush=True)


top = sys.argv[1]
case = sys.argv[2] if len(sys.argv) > 2 else "three"
if case == "three":
    for name, workdir, spelled in [("a", "w", "w"), ("b", "w,x y", r"w\,x y"), ("c", "w", "w")]:
        base = os.path.join(top, name)
        m = overlay(base, workdir, spelled)
        check(libc.umount2(m.encode(), 0), f"umount {name}")
        show(name, base, workdir)
elif case == "live":
    base = os.path.join(top, "a")
    overlay(base)
    print("listing a mounted overlay's work directory", flush=True)
    show("a", base)
elif case == "empty":
    base = os.path.join(top, "a")
    for d in ("lo", "up", "w", "m"):
        os.makedirs(os.path.join(base, d), exist_ok=True)
    data = f"lowerdir={base}/lo,upperdir={base}/up,workdir={base}/w"
    check(libc.mount(b"overlay", f"{base}/m".encode(), b"overlay", ctypes.c_ulong(0), data.encode()), "mount empty")
    show("a", base)
    check(libc.umount2(f"{base}/m".encode(), 0), "umount empty")
elif case == "several":
    base = os.path.join(top, "a")
    m = overlay(base)
    os.makedirs(f"{base}/m2", exist_ok=True)
    check(libc.mount(m.encode(), f"{base}/m2".encode(), None, ctypes.c_ulong(4096), None), "bind")
    check(libc.umount2(m.encode(), 0), "umount the overlay")
    check(libc.umount2(f"{base}/m2".encode(), 0), "umount the bind")
    show("a", base)
elif case == "detach":
    base = os.path.join(top, "a")
    os.makedirs(f"{base}/t", exist_ok=True)
    check(libc.mount(b"t", f"{base}/t".encode(), b"tmpfs", ctypes.c_ulong(0), None), "mount tmpfs")
    overlay(base, target=f"{base}/t/m")
    check(libc.umount2(f"{base}/t".encode(), MNT_DETACH), "detach the tmpfs")
    show("a", base)
elif case == "held":
    base = os.path.join(top, "a")
    m = overlay(base)
    with open(f"{m}/held", "w") as f:
        f.write("held\n")
    fd = os.open(f"{m}/held", os.O_RDONLY)
    check(libc.umount2(m.encode(), MNT_DETACH), "detach the overlay")
    os.close(fd)
    print("listing a lazily unmounted overlay's work directory", flush=True)
    show("a", base)
elif case == "chroot":
    base = os.path.join(top, "a")
    m = overlay(base)
    # What the work directory's absolute path names from the child's root.
    decoy = base + base + "/w/work"
    os.makedirs(decoy, exist_ok=True)
    open(f"{decoy}/#5", "w").close()
    pid = os.fork()
    if pid == 0:
        os.chroot(base)
        libc.umount2(b"/m", 0) == 0 or os._exit(3)
        os._exit(0)
    _, status = os.waitpid(pid, 0)
    print(f"child status {status}", flush=True)
    show("a", base)
    print(f"unrelated: {sorted(os.listdir(decoy))}", flush=True)
else:
    sys.exit(f"unknown case {case}")
print(f"RESULT overlay-temp-names {case} done", flush=True)
