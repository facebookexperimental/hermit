#!/usr/bin/python3 -I
# overlay-temp-names.py TOP
# End-to-end check of Detcore's overlay temporary-name presentation, as root in Hermit's
# container: three overlays in turn, each mounted with mount(2), a lower file removed
# through it (a whiteout, which overlayfs links to the whiteout cache it keeps in
# <workdir>/work), unmounted with umount2, then <workdir>/work listed. Overlay "b" has a
# work directory named "w,x y", given in the mount data with overlayfs's backslash escape,
# which the kernel shows octal-escaped (\134\054 and \040) in the mount's options.
import ctypes, os, sys

libc = ctypes.CDLL(None, use_errno=True)


def check(rc, what):
    if rc != 0:
        e = ctypes.get_errno()
        raise OSError(e, f"{what}: {os.strerror(e)}")


top = sys.argv[1]
for name, workdir, spelled in [("a", "w", "w"), ("b", "w,x y", r"w\,x y"), ("c", "w", "w")]:
    base = os.path.join(top, name)
    for d in ("lo", "up", workdir, "m"):
        os.makedirs(os.path.join(base, d), exist_ok=True)
    with open(os.path.join(base, "lo", "f"), "w") as f:
        f.write("lower\n")
    data = f"lowerdir={base}/lo,upperdir={base}/up,workdir={base}/{spelled}"
    check(libc.mount(b"overlay", f"{base}/m".encode(), b"overlay", ctypes.c_ulong(0), data.encode()), f"mount {name}")
    os.unlink(f"{base}/m/f")
    check(libc.umount2(f"{base}/m".encode(), 0), f"umount {name}")
    work = sorted(os.listdir(f"{base}/{workdir}/work"))
    upper = sorted(os.listdir(f"{base}/up"))
    print(f"overlay {name}: work={work} upper={upper}", flush=True)
print("RESULT overlay-temp-names done", flush=True)
