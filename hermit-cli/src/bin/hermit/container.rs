/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::any::Any;
use std::ffi::CString;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

use anyhow::anyhow;
use detcore_model::config::MountInfoRootRewrite;
use detcore_model::container_mounts::ContainerMountTable;
use detcore_model::container_mounts::Installation;
use detcore_model::container_mounts::assign_installed_rows;
use detcore_model::container_mounts::check_installed_rows;
use detcore_model::container_mounts::owned_mounts;
use detcore_model::host_input::HostFileIdentity;
use detcore_model::host_input::HostInputSnapshot;
use hermit::Context;
use hermit::Error;
use hermit::FailureKind;
use hermit::HERMIT_DEADLINE_EXIT;
use hermit::HERMIT_INTERNAL_FAILURE_EXIT;
use hermit::HERMIT_LOG_CAP_EXIT;
use hermit::SerializableError;
use hermit::SkidOvershootError;
use nix::sched::CpuSet;
use nix::sched::sched_getaffinity;
use nix::sys::signal::SaFlags;
use nix::sys::signal::SigAction;
use nix::sys::signal::SigHandler;
use nix::sys::signal::SigSet;
use nix::sys::signal::Signal;
use nix::sys::signal::sigaction;
use nix::unistd::Pid;
use reverie::process::Container;
use reverie::process::ExitStatus;
use reverie::process::Mount;
use reverie::process::MountFlags;
use reverie::process::Namespace;
use reverie::process::RunError;

const GUEST_ETC: &str = "/etc";
const GROUP_FILE: &str = "/etc/group";
const LD_SO_CACHE: &str = "/etc/ld.so.cache";
const DETERMINISTIC_GROUP_ROOT: &[u8] = b"/tmpvol/.hermit/etc/group";
const DETERMINISTIC_LD_SO_CACHE_ROOT: &[u8] = b"/tmpvol/.hermit/etc/ld.so.cache";
const NSCD_DIR: &str = "/var/run/nscd";
/// The root the guest's mount table shows for Hermit's staged `/etc`
/// cover bind, in place of the run's private staging directory. Like the
/// other deterministic roots, it names no host path and is the same
/// every run.
const DETERMINISTIC_ETC_ROOT: &[u8] = b"/tmpvol/.hermit/etc";
const DETERMINISTIC_NSCD_ROOT: &[u8] = b"/tmpvol/.hermit/run/nscd";
const DETERMINISTIC_TMP_ROOT: &[u8] = b"/tmpvol/.hermit/tmp";

/// Where a container holds Detcore's placeholder directory
/// (`DetConfig::directory_placeholder`): procfs's `/proc/fs/nfsd`, a
/// directory every procfs has, empty and permanently so (`proc_root_init`
/// makes it with `proc_create_mount_point`, there for the nfsd filesystem to
/// be mounted on). Detcore's `--proc` level table hides `/proc/fs` from the
/// guest at every level, so no guest path reaches it, and the guest's mount
/// table leaves its mount out ([`PlannedMount::placeholder`]). Mounting on it
/// creates nothing on the host or on an image, and a guest's own procfs mount
/// stays permitted after it (`mnt_already_visible` accepts a submount on a
/// permanently empty directory).
pub(super) const DIRECTORY_PLACEHOLDER: &str = "/proc/fs/nfsd";

/// The mount of Detcore's placeholder directory at `target`: a fresh tmpfs
/// named `hermit`, read-only, holding nothing (one inode, its root, of mode
/// 0555), with no set-user-ID, device or executable file possible on it. A
/// fresh filesystem, not a bind of a host directory, so its mountinfo row
/// names no host path, and nothing on the host has to outlive the run.
pub(super) fn directory_placeholder_mount(target: impl AsRef<std::ffi::OsStr>) -> Mount {
    Mount::tmpfs(target)
        .source("hermit")
        .readonly()
        .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV | MountFlags::MS_NOEXEC)
        .data("mode=0555,size=4k,nr_inodes=1")
}

#[derive(Debug)]
struct MountInfoRootSource {
    source: Option<File>,
    target: PathBuf,
    deterministic_root: Option<Vec<u8>>,
    rewrite_descendant_roots: bool,
    raw_mountpoint_prefix: Option<Vec<u8>>,
    deterministic_mountpoint_prefix: Option<Vec<u8>>,
}

fn open_path(path: &Path) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // O_PATH pins the object without requiring read permission.  The descriptor
    // remains valid if a path is renamed after this point, which is exactly why
    // provenance is carried by descriptors rather than by a second stat(path).
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` returned a new owned descriptor above.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn mount_id_for_fd(fd: i32) -> io::Result<u64> {
    let contents = fs::read(format!("/proc/thread-self/fdinfo/{fd}"))?;
    detcore_model::procfs::parse_fdinfo_mount_id(&contents).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "fdinfo must contain exactly one decimal mnt_id field",
        )
    })
}

fn mountinfo_root_for_id(raw_mount_id: u64) -> io::Result<Vec<u8>> {
    let contents = fs::read("/proc/thread-self/mountinfo")?;
    let rows = detcore_model::procfs::parse_mountinfo(&contents).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "mountinfo has a malformed row")
    })?;
    rows.into_iter()
        .find(|row| row.raw_mount_id == raw_mount_id)
        .map(|row| row.root)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "mountinfo omitted the proven mount ID",
            )
        })
}

fn mountinfo_escape_path(path: &Path) -> Vec<u8> {
    let mut encoded = Vec::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b' ' => encoded.extend_from_slice(b"\\040"),
            b'\t' => encoded.extend_from_slice(b"\\011"),
            b'\n' => encoded.extend_from_slice(b"\\012"),
            b'\\' => encoded.extend_from_slice(b"\\134"),
            byte => encoded.push(*byte),
        }
    }
    encoded
}

/// One `/proc/self/mountinfo` row's mount ID, device (`major:minor`), root and
/// mountpoint, the last two as the kernel escapes them.
struct MountRow {
    id: u64,
    device: Vec<u8>,
    root: Vec<u8>,
    mountpoint: Vec<u8>,
}

/// This process's mount table, as [`MountRow`]s.
fn mount_rows() -> io::Result<Vec<MountRow>> {
    let contents = fs::read("/proc/thread-self/mountinfo")?;
    contents
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields = line.split(|byte| *byte == b' ').collect::<Vec<_>>();
            let id = (fields.len() > 4)
                .then(|| std::str::from_utf8(fields[0]).ok()?.parse().ok())
                .flatten();
            match id {
                Some(id) => Ok(MountRow {
                    id,
                    device: fields[2].to_vec(),
                    root: fields[3].to_vec(),
                    mountpoint: fields[4].to_vec(),
                }),
                None => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "mountinfo has a malformed row",
                )),
            }
        })
        .collect()
}

/// This process's mount namespace, every row of it (host FUSE seed rows
/// included).
fn namespace_rows() -> Result<Vec<detcore_model::container_mounts::ContainerMount>, Error> {
    let contents = fs::read("/proc/thread-self/mountinfo")
        .context("Failed to read the guest mount table for its container mount table")?;
    detcore_model::container_mounts::parse_container_mounts(&contents)
        .ok_or_else(|| anyhow!("the guest mount table has a malformed row"))
}

/// Whether `row`, the row the walk took for the plan's first mount, is the
/// container's own `/proc`: a procfs, and, where `/proc` reaches it, the
/// procfs of this process's PID namespace (its `self` names this process's
/// own PID, which a copy of the host's `/proc` does not). Where a later mount
/// covers `/proc` (a user's mount at `/` or `/proc`), no path reaches the row,
/// and only its filesystem type is checked.
fn is_this_namespaces_proc(row: &detcore_model::container_mounts::ContainerMount) -> bool {
    if row.fstype.as_slice() != b"proc" {
        return false;
    }
    let Ok(proc_dir) = open_path(Path::new("/proc")) else {
        return true;
    };
    if mount_id_for_fd(proc_dir.as_raw_fd()).ok() != Some(row.raw_mount_id) {
        return true;
    }
    // SAFETY: getpid has no preconditions and cannot fail.
    let me = unsafe { libc::getpid() };
    fs::read_link("/proc/self").is_ok_and(|link| link.as_os_str() == me.to_string().as_str())
}

/// Where the contents at a guest path come from, for [`InstallTimeTree`]:
/// a host directory or file; a tmpfs the plan mounted fresh, which starts
/// empty and so holds no symbolic link a target could cross; or another
/// filesystem the plan mounted fresh (a procfs, a sysfs, an overlay), whose
/// contents the model cannot see. A procfs holds links such as `self/root`
/// that name the task's root, so no lookup below one can be modelled.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Backing {
    Host(PathBuf),
    Fresh,
    Opaque,
}

/// The first lookup an [`InstallTimeTree`] walk could not model, for
/// [`InstallTimeTree::resolve_checked`].
#[derive(Debug)]
enum Unresolved {
    /// A component whose type it could not learn (other than by its absence),
    /// a symbolic link it could not read, or more than
    /// [`InstallTimeTree::MAX_LINKS`] links (`ELOOP`).
    Lookup(io::Error),
    /// A component strictly below a fresh filesystem the model cannot see
    /// into ([`Backing::Opaque`]), mounted at this mountpoint.
    BelowOpaque(PathBuf),
    /// A component whose deepest layer, mounted at this mountpoint, a later
    /// mount at or above it covers: the kernel resolves it through the later
    /// mount, which the model's deepest-layer rule would not.
    /// ([`InstallTimeTree::checking`] only.)
    Covered(PathBuf),
    /// A component at or below `copy`, where a recursive bind copied the
    /// earlier layer mounted at `original`, while the model's deepest layer
    /// for it lies above `copy`: the kernel resolves it through the copy,
    /// which the model holds no layer for. ([`InstallTimeTree::checking`]
    /// only.)
    Copied { copy: PathBuf, original: PathBuf },
}

/// The guest's directory tree as each mount of the plan finds it when the
/// container's setup installs it: the host's tree (which the container's
/// mount namespace starts as a copy of) with the plan's earlier mounts laid
/// over it. It resolves a target the way the kernel's `mount(2)` does at that
/// moment, following symbolic links component by component, so that the
/// mountpoint the kernel lists for each installation is known before any
/// later mount can change how the same name resolves (a later bind that
/// replaces a directory holding a symbolic link the target crossed).
#[derive(Debug, Default)]
struct InstallTimeTree {
    /// What the plan's mounts so far show, by mountpoint: the latest mount at
    /// each one (a later mount at the same path covers an earlier one). Keyed
    /// by path, so that a lookup probes only the ancestors of the path it
    /// resolves, never every mount installed before it: a plan holds one
    /// mount per entry of the staged `/etc`, hundreds on a typical host.
    layers: std::collections::HashMap<PathBuf, Backing>,
    /// Whether this tree marks where its layers depart from the kernel's mount
    /// tree, for the root check ([`Self::checking`]). The container's own
    /// bookkeeping (`installations_of`, `later_mount_covers`) uses a tree that
    /// does not, so nothing it resolves or records moves.
    checking: bool,
    /// The mountpoints of layers that a later mount at or above them covers
    /// (marked only while [`Self::checking`]). The deepest-layer rule would
    /// still answer for them; the kernel resolves through the later mount.
    covered: std::collections::HashSet<PathBuf>,
    /// Where a recursive bind copied an earlier layer, as (the copy's path,
    /// the copied layer's mountpoint), marked only while [`Self::checking`].
    /// The model holds no layer at a copy.
    copies: Vec<(PathBuf, PathBuf)>,
    /// How many mountpoints [`Self::backing_of`] has compared against the
    /// paths it looked up: the work a test bounds.
    #[cfg(test)]
    probes: std::cell::Cell<usize>,
}

impl InstallTimeTree {
    /// The most symbolic links one resolution follows, as Linux's `MAXSYMLINKS`.
    const MAX_LINKS: usize = 40;

    /// A tree for the root check: as the default one, and it also marks the
    /// two places its layers depart from the kernel's mount tree, so that
    /// [`Self::resolve_checked`] refuses a lookup through either rather than
    /// answer it wrongly: a layer a later mount covers ([`Unresolved::Covered`]),
    /// and a recursive bind's copy of an earlier layer
    /// ([`Unresolved::Copied`]). The marks never change a resolved path.
    fn checking() -> Self {
        Self {
            checking: true,
            ..Self::default()
        }
    }

    /// The mountpoint of the covered layer ([`Self::covered`]) that is the
    /// deepest layer at or above the resolved guest path `path`, if it is one.
    fn covered_at(&self, path: &Path) -> Option<PathBuf> {
        if self.covered.is_empty() {
            return None;
        }
        let (mountpoint, _) = self.layer_of(path)?;
        self.covered
            .contains(mountpoint)
            .then(|| mountpoint.to_path_buf())
    }

    /// The copy ([`Self::copies`]) at or above the resolved guest path `path`
    /// whose place the model answers from a layer above it (or the host), and
    /// the layer it copies.
    fn copy_at(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
        if self.copies.is_empty() {
            return None;
        }
        let deepest = self.layer_of(path).map(|(mountpoint, _)| mountpoint);
        self.copies
            .iter()
            .find(|(copy, _)| {
                path.starts_with(copy) && !deepest.is_some_and(|layer| layer.starts_with(copy))
            })
            .cloned()
    }

    /// The latest of the plan's mounts at the deepest of its mountpoints at
    /// or above the resolved guest path `path`: that mountpoint and what the
    /// mount shows. A mountpoint is at or above `path` exactly when it is one
    /// of `path`'s ancestors (`path` itself included), so the lookup visits
    /// those, deepest first, and nothing else.
    fn layer_of<'p>(&self, path: &'p Path) -> Option<(&'p Path, &Backing)> {
        path.ancestors().find_map(|mountpoint| {
            #[cfg(test)]
            self.probes.set(self.probes.get() + 1);
            Some((mountpoint, self.layers.get(mountpoint)?))
        })
    }

    /// Where the contents at the resolved guest path `path` come from: the
    /// mount [`Self::layer_of`] finds, or the host.
    fn backing_of(&self, path: &Path) -> Backing {
        match self.layer_of(path) {
            None => Backing::Host(path.to_path_buf()),
            Some((mountpoint, Backing::Host(source))) => match path.strip_prefix(mountpoint) {
                Ok(rest) if !rest.as_os_str().is_empty() => Backing::Host(source.join(rest)),
                _ => Backing::Host(source.clone()),
            },
            Some((_, Backing::Fresh)) => Backing::Fresh,
            Some((_, Backing::Opaque)) => Backing::Opaque,
        }
    }

    /// The mountpoint of the fresh filesystem the model cannot see into
    /// ([`Backing::Opaque`]) that the resolved guest path `path` lies
    /// strictly below: the mount [`Self::layer_of`] finds is one, and `path`
    /// is not its mountpoint.
    fn opaque_above(&self, path: &Path) -> Option<PathBuf> {
        match self.layer_of(path) {
            Some((mountpoint, Backing::Opaque)) if mountpoint != path => {
                Some(mountpoint.to_path_buf())
            }
            _ => None,
        }
    }

    /// `path` resolved as the kernel resolves it now: absolute, with every
    /// symbolic link it crosses followed (a final one too), and its missing
    /// components kept as named (Reverie creates a missing target).
    fn resolve(&self, path: &Path) -> PathBuf {
        self.walk(path, &mut |_| {})
    }

    /// [`Self::resolve`], without guessing: the first lookup it could not
    /// model is returned instead of a path ([`Unresolved`]). That is a
    /// component whose type it could not learn (other than by its absence), a
    /// symbolic link it could not read, more than [`Self::MAX_LINKS`] links
    /// (`ELOOP`), or any component strictly below a fresh filesystem it
    /// cannot see into, at the first such lookup, whatever `..` does after it.
    fn resolve_checked(&self, path: &Path) -> Result<PathBuf, Unresolved> {
        let mut failed = None;
        let resolved = self.walk(path, &mut |unresolved| {
            failed.get_or_insert(unresolved);
        });
        match failed {
            Some(unresolved) => Err(unresolved),
            None => Ok(resolved),
        }
    }

    /// The symbolic link at the resolved guest path `path`, when there is
    /// one and the walk may still follow it: only a host path holds one (a
    /// fresh filesystem holds none the model can see). A lookup it cannot
    /// complete is reported to `failed`, and the path taken as no link.
    fn link_at(
        &self,
        path: &Path,
        links: usize,
        failed: &mut dyn FnMut(Unresolved),
    ) -> Option<PathBuf> {
        let Backing::Host(host) = self.backing_of(path) else {
            return None;
        };
        match fs::symlink_metadata(&host) {
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            Ok(_) => return None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                failed(Unresolved::Lookup(error));
                return None;
            }
        }
        if links >= Self::MAX_LINKS {
            failed(Unresolved::Lookup(io::Error::from_raw_os_error(
                libc::ELOOP,
            )));
            return None;
        }
        fs::read_link(&host)
            .map_err(|error| failed(Unresolved::Lookup(error)))
            .ok()
    }

    /// The walk behind [`Self::resolve`] and [`Self::resolve_checked`]. Each
    /// component it looks up below a fresh filesystem the model cannot see
    /// into is reported to `failed` before anything else is done with it: a
    /// procfs's `self/root` is the task's root, so a `..` after it could end
    /// anywhere, and a later lexical `..` back to or above that filesystem's
    /// mountpoint does not undo the report.
    fn walk(&self, path: &Path, failed: &mut dyn FnMut(Unresolved)) -> PathBuf {
        let mut resolved = PathBuf::from("/");
        let mut pending: std::collections::VecDeque<std::ffi::OsString> = path
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name.to_os_string()),
                std::path::Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect();
        let mut links = 0;
        while let Some(name) = pending.pop_front() {
            if name == ".." {
                resolved.pop();
                continue;
            }
            let candidate = resolved.join(&name);
            if let Some(opaque) = self.opaque_above(&candidate) {
                failed(Unresolved::BelowOpaque(opaque));
            }
            if let Some(covered) = self.covered_at(&candidate) {
                failed(Unresolved::Covered(covered));
            }
            if let Some((copy, original)) = self.copy_at(&candidate) {
                failed(Unresolved::Copied { copy, original });
            }
            if let Some(target) = self.link_at(&candidate, links, failed) {
                links += 1;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                let mut front: std::collections::VecDeque<std::ffi::OsString> = target
                    .components()
                    .filter_map(|component| match component {
                        std::path::Component::Normal(name) => Some(name.to_os_string()),
                        std::path::Component::ParentDir => Some("..".into()),
                        _ => None,
                    })
                    .collect();
                front.extend(pending);
                pending = front;
                continue;
            }
            resolved = candidate;
        }
        resolved
    }

    /// Install `mount` in the tree, and return what the kernel will list for
    /// it: its mountpoint (none for a remount, which creates no mount) and,
    /// for a recursive bind, the resolved source whose mounts it copies. A
    /// bind shows what its source shows (so a bind of a path below a
    /// filesystem the model cannot see into is opaque too); any other mount
    /// is a fresh filesystem, empty if it is a tmpfs, else opaque.
    fn install(&mut self, mount: &Mount) -> (Option<PathBuf>, Option<PathBuf>) {
        let kind = mount_kind(mount);
        if kind == MountKind::Remount {
            return (None, None);
        }
        let mountpoint = self.resolve(mount.get_target());
        let (backing, source) = match (kind, mount.get_source()) {
            (MountKind::Bind { recursive }, Some(source)) => {
                let source = self.resolve(source);
                (self.backing_of(&source), recursive.then_some(source))
            }
            _ if mount.clone().fstype("tmpfs") == *mount => (Backing::Fresh, None),
            _ => (Backing::Opaque, None),
        };
        if self.checking {
            self.mark_departures(&mountpoint, source.as_deref());
        }
        self.layers.insert(mountpoint.clone(), backing);
        (Some(mountpoint), source)
    }

    /// The marks of [`Self::checking`] for a mount about to be installed at
    /// `mountpoint` (and, for a recursive bind, from `source`), as Linux
    /// installs it:
    /// - A recursive bind copies its source's tree as it stands before the
    ///   bind attaches (`copy_tree`): every earlier layer strictly below
    ///   `source` that is not covered (a covered layer is not in the source's
    ///   tree, or lies under the copy of the mount that covers it), and every
    ///   earlier copy strictly below `source`, each at the same place below
    ///   `mountpoint`. A copy of a copy names the layer first copied.
    /// - A mount covers every earlier layer strictly below `mountpoint`, and
    ///   every earlier copy at or below it; a mount at a covered mountpoint is
    ///   itself visible. One mount covers nothing: a recursive bind whose
    ///   source is its own mountpoint re-creates every mount it shows below
    ///   it, layers and copies alike, at its own place, so it covers nothing
    ///   and keeps every copy.
    ///
    /// No mount at `/` reaches here: [`refuse_mounts_landing_on_root`] refuses
    /// every one.
    ///
    /// The plan is marked once, in mount order, as the setup installs it, and
    /// that records copies of copies to any depth with no fixpoint: a later
    /// recursive bind re-roots the copies an earlier one made, as `copy_tree`
    /// copies them. One pass is exact because no mount of the plan propagates
    /// to another: no mount in the namespace is shared (see
    /// [`refuse_mounts_landing_on_root`], which also refuses every caller step
    /// that makes no mount: a propagation change, a move or a remount).
    fn mark_departures(&mut self, mountpoint: &Path, source: Option<&Path>) {
        fn strictly_below(path: &Path, base: &Path) -> bool {
            path != base && path.starts_with(base)
        }
        // What a recursive bind copies, read before its own mount covers
        // anything: its source's tree as it stands now.
        let made: Vec<(PathBuf, PathBuf)> = match source.filter(|source| *source != mountpoint) {
            Some(source) => {
                let layers = self
                    .layers
                    .keys()
                    .filter(|layer| strictly_below(layer, source) && !self.covered.contains(*layer))
                    .map(|layer| (layer.clone(), layer.clone()));
                let copies = self
                    .copies
                    .iter()
                    .filter(|(copy, _)| strictly_below(copy, source))
                    .cloned();
                layers
                    .chain(copies)
                    .filter_map(|(at, original)| {
                        let rest = at.strip_prefix(source).ok()?;
                        Some((mountpoint.join(rest), original))
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        if source != Some(mountpoint) {
            let covered: Vec<PathBuf> = self
                .layers
                .keys()
                .filter(|layer| strictly_below(layer, mountpoint))
                .cloned()
                .collect();
            self.covered.extend(covered);
            self.copies
                .retain(|(copy, _)| !copy.starts_with(mountpoint));
        }
        self.covered.remove(mountpoint);
        self.copies.extend(made);
        // The layers come from a hash map: sorted, a refusal names the same
        // copy on every run.
        self.copies.sort();
        self.copies.dedup();
    }
}

/// Whether a mount of `plan` after the one at `index` covers that one's
/// mountpoint, as the container's setup installs them in order over the
/// host's current tree ([`InstallTimeTree`]): its target resolves, when it
/// is installed, to that mountpoint or one above it (`/`, `/proc`,
/// `/proc/fs`, or the mountpoint itself, by any spelling that resolves to
/// one: `/proc/fs/nfsd/../..`, a host symbolic link to `/proc`). A remount
/// creates no mount and covers nothing.
pub(super) fn later_mount_covers(plan: &[PlannedMount], index: usize) -> bool {
    let mut tree = InstallTimeTree::default();
    let mut covered = None;
    for (position, planned) in plan.iter().enumerate() {
        let (mountpoint, _) = tree.install(&planned.mount);
        if position == index {
            covered = mountpoint;
        } else if position > index
            && let (Some(covered), Some(mountpoint)) = (&covered, &mountpoint)
            && covered.starts_with(mountpoint)
        {
            return true;
        }
    }
    false
}

/// What the kernel will list for each mount of `plan`, as the container's
/// setup installs them in order over the host's current tree
/// ([`InstallTimeTree`]), as installations with no rows yet.
fn installations_of(plan: &[PlannedMount]) -> Vec<Installation> {
    let mut tree = InstallTimeTree::default();
    plan.iter()
        .map(|planned| {
            let (mountpoint, source) = tree.install(&planned.mount);
            Installation {
                ids: Vec::new(),
                mountpoints: mountpoint
                    .iter()
                    .map(|path| mountinfo_escape_path(path))
                    .collect(),
                sources: source
                    .iter()
                    .map(|path| mountinfo_escape_path(path))
                    .collect(),
                backend: planned.backend,
            }
        })
        .collect()
}

/// One step of a command's mount plan, for [`refuse_mounts_landing_on_root`]
/// and [`refuse_binds_on_autofs`], in the order the container's setup
/// installs them.
#[derive(Clone)]
pub(super) enum PlanStep<'a> {
    /// A caller's `--mount` or `--bind`, or a mount or bind a backend adapter
    /// added (`spelling` names which, for a refusal), with the target given
    /// (`given`) and the mount as the setup installs it, at the target the
    /// command chose (`hermit run` stages one under `/tmp`).
    Caller {
        spelling: &'static str,
        given: &'a Path,
        mount: Mount,
        /// Whether the command moved the mount to a target it chose (`hermit
        /// run` stages a target under `/tmp` into its private `/tmp`
        /// directory). It is told by the plan, not by the targets: with that
        /// directory at host `/tmp` itself, a staged target reads as given.
        staged: bool,
    },
    /// A fresh, empty filesystem Hermit installs there: the private
    /// shared-memory filesystem (`GUEST_DEV_SHM`). The private `/tmp` staging
    /// directory of `hermit run` has no step: it is a host directory on which
    /// no mount is made, so the check walks it as the kernel will.
    Fresh(PathBuf),
}

impl<'a> PlanStep<'a> {
    /// The caller's `mount`, named by `spelling` and given at `given`, as the
    /// setup installs it: at `target` when the command moves it there (a
    /// staged step), else at its own target.
    pub(super) fn caller(
        spelling: &'static str,
        given: &'a Path,
        mount: &Mount,
        target: Option<PathBuf>,
    ) -> Self {
        let staged = target.is_some();
        let mount = match target {
            Some(target) => mount.clone().target(target),
            None => mount.clone(),
        };
        PlanStep::Caller {
            spelling,
            given,
            mount,
            staged,
        }
    }
}

/// Refuse, by name and before launch, the first caller mount of `plan` that
/// the container's setup would make AT the root.
///
/// The setup makes each mount at its target and enters a new root only for
/// `--image`, native exec's declared root and replay's root. So a mount made
/// over `/` is stacked on the root without becoming it: the guest keeps the
/// current root, and its lookups start beneath the mount. They do not all
/// stay there: a `..` that reaches the root steps onto the topmost mount
/// stacked on it (`follow_dotdot`, then `step_into`, in fs/namei.c at v7.1.3,
/// lines 2195-2196, 2217-2220 and 2240), so a path that climbs through `/`,
/// in a target, a source or a link, sees that mount instead of the guest's
/// tree. A caller's mount whose mountpoint, as the kernel resolves the target
/// when the setup installs it ([`InstallTimeTree`], over the plan's earlier
/// steps), is `/` is therefore refused, whatever it is, a bind of `/` itself
/// included.
///
/// The decision is made in that one model, so it never guesses where a mount
/// lands. A target, or the source of any bind whatever its target, is refused
/// too when its resolution ([`InstallTimeTree::resolve_checked`], on a
/// [`InstallTimeTree::checking`] tree):
/// - fails (other than by a missing component, which the setup creates) or
///   loops;
/// - at any step of its walk looks up a component below a fresh filesystem
///   other than a tmpfs (a procfs, say, whose links the model cannot see);
/// - looks up a component whose deepest layer a later mount covers, or that
///   lies where a recursive bind copied an earlier layer, at any depth of
///   copies, the two places the model's layers depart from the kernel's mount
///   tree. Every mount covers the earlier layers below it but one: a
///   recursive bind of a path onto itself, which re-creates the mounts below
///   it in place ([`InstallTimeTree::mark_departures`]);
/// - or ends strictly below such a fresh filesystem (the second revision's
///   rule, kept).
///
/// Before any of that, a caller's step that makes no mount is refused: Linux
/// takes a remount, a propagation change (a propagation flag on a mount that
/// is not a bind) or a move as an operation on a mount that already exists
/// ([`MountKind`], in `path_mount`'s order), which the model does not follow,
/// and a shared or slave mount would let later mounts propagate. The model
/// marks the plan once, in mount order, which is exact only while no mount of
/// the plan propagates to another, that is, while none is shared:
/// - the container makes its namespace recursively private before the plan,
///   then its autofs mounts unbindable (`namespace_container`), so each of
///   its mounts is private or unbindable;
/// - `--namespace-only` makes none private, but its namespace, copied into a
///   new user namespace, holds the host's shared mounts as slaves (fs/namespace.c
///   at v7.1.3, lines 4258-4259 and 1277-1279) and the host's private and
///   unbindable ones as they are, so each of its mounts is private, a slave
///   or unbindable; a slave has no peer or slave there for a mount event to
///   reach, and a bind of one is another slave of the same master, not a
///   slave of its source (lines 1280-1282);
/// - Linux applies no propagation flag that rides on a bind
///   ([`MountKind::Bind`]);
/// - and this refusal covers the caller's own steps,
///
/// so the check refuses rather than iterate.
///
/// None of these changes where a mount resolves; each only refuses.
///
/// This is interim: when the container enters a caller-supplied root instead
/// of mounting over the current one, this check can be lifted.
pub(super) fn refuse_mounts_landing_on_root(plan: Vec<PlanStep<'_>>) -> Result<(), Error> {
    let mut tree = InstallTimeTree::checking();
    // The mountpoints of the plan's fresh filesystems that are not a tmpfs,
    // whose contents the model cannot see: a resolved target or source
    // strictly below one is refused, whatever the walk reported (the second
    // revision's rule, kept so that nothing it refused is accepted now).
    let mut opaque: Vec<PathBuf> = Vec::new();
    for step in plan {
        let (spelling, given, mount) = match step {
            PlanStep::Fresh(path) => {
                tree.install(&Mount::tmpfs(path));
                continue;
            }
            PlanStep::Caller {
                spelling,
                given,
                mount,
                ..
            } => (spelling, given, mount),
        };
        // A step that makes no mount is, in Linux, an operation on a mount
        // that already exists, which the model's one pass in mount order does
        // not follow (and a shared or slave one would let later mounts
        // propagate).
        let operation = match mount_kind(&mount) {
            MountKind::Remount => Some(
                "carries MS_REMOUNT, with which Linux changes the options of the mount already at \
                 the target",
            ),
            MountKind::ChangeType => Some(
                "is not a bind but carries a propagation flag, which Linux applies to the mount \
                 already at the target",
            ),
            MountKind::Move => Some(
                "carries MS_MOVE, with which Linux moves the mount at its source to the target",
            ),
            MountKind::Bind { .. } | MountKind::New => None,
        };
        if let Some(operation) = operation {
            anyhow::bail!(
                "{spelling} target {}: Hermit cannot tell where this mount would land, because it \
                 {operation} instead of making a mount there, so it refuses the mount rather than \
                 risk one at / that the guest would not enter. Give a bind or a new filesystem, \
                 and a propagation flag only to a bind",
                given.display()
            );
        }
        let cannot_tell = |what: &str, path: &Path, why: String| {
            anyhow::anyhow!(
                "{spelling} target {}: Hermit cannot tell where this mount would land, because \
                 its {what} {} {why}, so it refuses the mount rather than risk one at / that the \
                 guest would not enter. Use a {what} whose path resolves",
                given.display(),
                path.display()
            )
        };
        let below_opaque = |fresh: &Path, what: &str, path: &Path| {
            cannot_tell(
                what,
                path,
                format!(
                    "runs below {}, a fresh filesystem it cannot see into",
                    fresh.display()
                ),
            )
        };
        let resolve = |path: &Path, what: &str| -> Result<PathBuf, Error> {
            let resolved = tree
                .resolve_checked(path)
                .map_err(|unresolved| match unresolved {
                    Unresolved::Lookup(error) => {
                        cannot_tell(what, path, format!("does not resolve ({error})"))
                    }
                    Unresolved::BelowOpaque(fresh) => below_opaque(&fresh, what, path),
                    Unresolved::Covered(covered) => cannot_tell(
                        what,
                        path,
                        format!(
                            "runs through {}, an earlier mount that a later one covers",
                            covered.display()
                        ),
                    ),
                    Unresolved::Copied { copy, original } => cannot_tell(
                        what,
                        path,
                        format!(
                            "runs through {}, where a recursive bind copied the earlier mount at {}",
                            copy.display(),
                            original.display()
                        ),
                    ),
                })?;
            match opaque
                .iter()
                .find(|fresh| resolved.starts_with(fresh) && resolved != **fresh)
            {
                Some(fresh) => Err(below_opaque(fresh, what, path)),
                None => Ok(resolved),
            }
        };
        let mountpoint = resolve(mount.get_target(), "target")?;
        // Every bind's source is resolved through the same check, whatever
        // its target: the mount shows what the source shows, so a source the
        // model cannot follow is a mount it cannot place.
        let source = mount.get_source().filter(|_| is_bind_mount(&mount));
        if let Some(source) = source {
            resolve(source, "source")?;
        }
        if mountpoint == Path::new("/") {
            let what = match source {
                Some(source) => format!("source {}", source.display()),
                None if is_bind_mount(&mount) => "bind without a source".to_owned(),
                None => "of a new filesystem".to_owned(),
            };
            let at = if given == Path::new("/") {
                "/".to_owned()
            } else {
                format!("{} (which resolves to /)", given.display())
            };
            anyhow::bail!(
                "{spelling} {what} at target {at} would not become the guest's root: Hermit \
                 refuses every mount at /, because it does not enter a mount made there, so the \
                 guest would keep the current root. Mount it below / instead (for example at \
                 /mnt/root)"
            );
        }
        if !is_bind_mount(&mount) && mount.clone().fstype("tmpfs") != mount {
            opaque.push(mountpoint);
        }
        tree.install(&mount);
    }
    Ok(())
}

/// The autofs mount that stops the container's setup from binding a host
/// path, for [`refuse_binds_on_autofs`]. The container makes every host
/// autofs mount unbindable (`namespace_container`), and its namespace, copied
/// into a new user namespace, locks every mount it inherits.
#[derive(Debug, PartialEq, Eq)]
enum AutofsInTheWay {
    /// The path lies on this autofs mount: at its mountpoint, or below it
    /// with no other mount between (a key that is not mounted). Linux refuses
    /// to bind an unbindable mount (`__do_loopback`, fs/namespace.c at
    /// v7.1.3, lines 2978-2979), with `EINVAL`.
    On(PathBuf),
    /// This autofs mount lies strictly below the path, in the tree a bind of
    /// the path copies: Linux refuses to copy a mount that is both unbindable
    /// and locked (`copy_tree`, lines 2181-2186), with `EPERM`, and a bind
    /// without `MS_REC` of a path that holds a locked mount (`__do_loopback`,
    /// lines 2984-2985), with `EINVAL`.
    Below(PathBuf),
}

/// The autofs mount in the way of a bind of the host path `source` (absolute,
/// its links followed), by the host mount table `rows`, as the kernel finds
/// the mounts: `source` lies on the mount reached from the table's root by
/// taking, at each ancestor of `source` in turn, the mount there whose parent
/// is the mount reached so far, and then the mounts stacked on it, by mount
/// and parent id; a bind of `source` copies the mounts that descend from that
/// one and whose mountpoints lie strictly below `source`. The deepest
/// mountpoint alone would answer wrongly where a later mount covers an
/// earlier one. A table with no autofs row has nothing in the way: the
/// container then makes nothing unbindable. Otherwise it fails when the table
/// names no root (a row at `/` whose parent is not in it, or is itself) or
/// holds a malformed mountpoint.
fn autofs_in_the_way(
    rows: &[detcore_model::container_mounts::ContainerMount],
    source: &Path,
) -> Result<Option<AutofsInTheWay>, Error> {
    use std::os::unix::ffi::OsStringExt as _;
    if !rows.iter().any(|row| row.fstype == b"autofs") {
        return Ok(None);
    }
    let points = rows
        .iter()
        .map(|row| {
            detcore_model::container_mounts::unescape_mountinfo_path(&row.mountpoint)
                .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
                .ok_or_else(|| anyhow!("the host mount table has a malformed mountpoint"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let index_of = |id: u64| rows.iter().position(|row| row.raw_mount_id == id);
    let root = (0..rows.len())
        .find(|&i| {
            points[i] == Path::new("/")
                && index_of(rows[i].raw_parent_id).is_none_or(|parent| parent == i)
        })
        .ok_or_else(|| anyhow!("the host mount table names no root mount"))?;
    // The mount at `path` whose parent is `parent`, then each mount stacked
    // on it there; the latest row wins, as the latest mount is on top. Each
    // step moves to a row whose parent is the row before, so at most one
    // step per row.
    let top_at = |parent: usize, path: &Path| {
        let mut at = parent;
        for _ in 0..rows.len() {
            match (0..rows.len()).rev().find(|&i| {
                i != at && rows[i].raw_parent_id == rows[at].raw_mount_id && points[i] == path
            }) {
                Some(next) => at = next,
                None => break,
            }
        }
        at
    };
    let mut ancestors: Vec<&Path> = source.ancestors().collect();
    ancestors.reverse();
    let on = ancestors.into_iter().fold(root, top_at);
    if rows[on].fstype == b"autofs" {
        return Ok(Some(AutofsInTheWay::On(points[on].clone())));
    }
    // Whether row `i` descends from `on`, by its parents.
    let descends = |mut i: usize| {
        for _ in 0..rows.len() {
            if rows[i].raw_parent_id == rows[on].raw_mount_id {
                return true;
            }
            match index_of(rows[i].raw_parent_id) {
                Some(parent) if parent != i => i = parent,
                _ => return false,
            }
        }
        false
    };
    Ok((0..rows.len())
        .filter(|&i| {
            i != on
                && rows[i].fstype == b"autofs"
                && points[i] != source
                && points[i].starts_with(source)
                && descends(i)
        })
        .map(|i| points[i].clone())
        .min_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.as_os_str().cmp(b.as_os_str()))
        })
        .map(AutofsInTheWay::Below))
}

/// Refuse, by name and before launch, the first bind of `plan` (the caller's,
/// or a backend's, each named by its step's spelling) that
/// the container's setup could not make because of a host autofs mount, by
/// the host mount table `host` (`host_mount_rows`): one whose source, as a
/// host path, lies on an autofs mount or holds one in the tree a bind of it
/// copies ([`AutofsInTheWay`]). The container makes every host autofs mount
/// unbindable, so that a lookup below one reaches the automount daemon
/// (`namespace_container`), and Linux will not bind such a tree in the
/// container's namespace; unrefused, the bind failed at setup with only
/// `EPERM` or `EINVAL` from a mount.
///
/// For the container's launches only: `--namespace-only` marks no autofs
/// mount, and binds these trees.
///
/// Each source is resolved as the setup resolves it ([`InstallTimeTree`],
/// over the plan's earlier steps), then mapped to the host path behind it; a
/// source on a fresh filesystem of the plan has none, and no autofs mount. An
/// earlier bind cannot have copied an autofs mount for a later source to
/// reach: that bind is refused first. The root check
/// ([`refuse_mounts_landing_on_root`]) runs first and refuses a source the
/// model cannot follow.
///
/// The host mount table is read when the check runs, as the container reads
/// it before its clone; a host mount made between the two is outside it.
///
/// The caller reads `host` only after every bind source of `plan` has been
/// looked up on the host: a lookup through a key of an indirect autofs map
/// mounts that key, so a table read before the lookups could show unmounted a
/// key the setup then finds mounted. Both callers read it after the root check
/// ([`refuse_mounts_landing_on_root`]), which looks up every bind source:
/// `RunOpts::judge_mount_plan` and `record start`. The launch's
/// `pretrigger_autofs_holds` holds the guest's home, working directory and
/// program, and no bind source.
pub(super) fn refuse_binds_on_autofs(
    plan: Vec<PlanStep<'_>>,
    host: &[detcore_model::container_mounts::ContainerMount],
) -> Result<(), Error> {
    let mut tree = InstallTimeTree::default();
    for step in plan {
        let (spelling, given, mount) = match step {
            PlanStep::Fresh(path) => {
                tree.install(&Mount::tmpfs(path));
                continue;
            }
            PlanStep::Caller {
                spelling,
                given,
                mount,
                ..
            } => (spelling, given, mount),
        };
        if let Some(source) = mount.get_source().filter(|_| is_bind_mount(&mount))
            && let Backing::Host(host_source) = tree.backing_of(&tree.resolve(source))
        {
            let named = format!(
                "{spelling} source {} (target {})",
                source.display(),
                given.display()
            );
            match autofs_in_the_way(host, &host_source)? {
                Some(AutofsInTheWay::On(autofs)) => anyhow::bail!(
                    "{named} lies on the autofs mount at {}, which Hermit's container makes \
                     unbindable so that lookups below it reach the automount daemon, and Linux \
                     refuses to bind an unbindable mount, so the container's setup would fail. \
                     Bind a directory that is not on an autofs mount (one inside a key that is \
                     already mounted, say)",
                    autofs.display()
                ),
                Some(AutofsInTheWay::Below(autofs)) => anyhow::bail!(
                    "{named} holds the autofs mount at {}, which Hermit's container makes \
                     unbindable so that lookups below it reach the automount daemon, and Linux \
                     will not bind a tree that holds an unbindable mount the container has \
                     locked, so the container's setup would fail. Bind a directory that holds \
                     no autofs mount instead",
                    autofs.display()
                ),
                None => {}
            }
        }
        tree.install(&mount);
    }
    Ok(())
}

/// Whether the root check's `plan` describes the mounts `installed` (a
/// command's real install list) in the same order: each step, in turn, is a
/// later mount of `installed`, a caller's with the same target and source,
/// recursive exactly when the installed one is (a recursive bind copies the
/// mounts below its source, which the check models), a fresh step a new tmpfs
/// at its target ([`MountKind::New`]: not a bind, a remount, a propagation
/// change or a move). The root check installs a fresh step as a new tmpfs, so
/// a mount of another type or kind there is a different mount from the one it
/// modelled. For the tests that keep each command's `caller_mount_plan` and
/// its installing code from drifting apart.
#[cfg(test)]
pub(super) fn plan_agrees_with(plan: &[PlanStep<'_>], installed: &[Mount]) -> Result<(), String> {
    let recursive = |mount: &Mount| mount.clone().flags(MountFlags::MS_REC) == *mount;
    let mut next = 0;
    for step in plan {
        let found = match step {
            PlanStep::Caller { mount, .. } => installed[next..].iter().position(|planned| {
                planned.get_target() == mount.get_target()
                    && planned.get_source() == mount.get_source()
                    && recursive(planned) == recursive(mount)
            }),
            PlanStep::Fresh(path) => installed[next..].iter().position(|planned| {
                planned.get_target() == path
                    && matches!(mount_kind(planned), MountKind::New)
                    && planned.clone().fstype("tmpfs") == *planned
            }),
        };
        match found {
            Some(offset) => next += offset + 1,
            None => {
                let (what, target) = match step {
                    PlanStep::Caller { mount, .. } => (
                        format!("caller's mount from {:?}", mount.get_source()),
                        mount.get_target(),
                    ),
                    PlanStep::Fresh(path) => ("fresh tmpfs".to_owned(), path.as_path()),
                };
                return Err(format!(
                    "no {what} at {} after position {next} of {:?}",
                    target.display(),
                    installed
                        .iter()
                        .map(|planned| (planned.get_target(), planned.get_source()))
                        .collect::<Vec<_>>()
                ));
            }
        }
    }
    Ok(())
}

/// Whether `field` is one Detcore's mountinfo sanitizer accepts: an absolute
/// path with no ASCII control byte or space (the kernel escapes space, tab,
/// newline and backslash; other control bytes it leaves, and the sanitizer
/// refuses them).
fn mountinfo_field_is_canonical(field: &[u8]) -> bool {
    field.first() == Some(&b'/')
        && field
            .iter()
            .all(|byte| !byte.is_ascii_control() && *byte != b' ')
}

/// A user's bind mount (`--bind`, or `--mount` of type bind), whose
/// mountinfo rows show its target as their root rather than the host source
/// path, which differs from run to run and host to host
/// (https://github.com/rrnewton/hermit/issues/4266).
///
/// Its rows are those, in the completed guest namespace, at a mountpoint the
/// kernel may show for the bind that are not the guest's copies of the host's
/// own mounts ([`IdentityGuard::host_rows`]). A row whose root is `/` is
/// included only when the bind source was exactly a filesystem root and the
/// row's device is that source filesystem's device; another mount there,
/// such as a fresh tmpfs with its own device, keeps its root. The
/// mountpoints are the target as named, as
/// the host resolves it before setup (earlier mounts may change that
/// resolution), and as the guest resolves it after, and, for a bind under
/// `/tmp`, its staging path in Hermit's private `/tmp`. A row at a bind's
/// target or staging path as named belongs to that bind before any other
/// bind's resolved spelling claims it. Every layer of the bind at its
/// mountpoint matches, including one a later mount covers, whatever path
/// the source was reached through. No row at another mountpoint changes. It
/// claims no Hermit ownership: the root is the guest's own path, not a
/// `/tmpvol/.hermit` name.
struct UserBind {
    /// The guest path the user named, which its rows show as their root.
    target: PathBuf,
    /// The mountpoints, escaped, at which the bind is installed as named:
    /// its target and, under `/tmp`, its staging path.
    named: Vec<Vec<u8>>,
    /// Further mountpoints, escaped, the kernel may show for the bind, as the
    /// host resolves the named ones before setup.
    resolved: Vec<Vec<u8>>,
    /// The device (`major:minor`) recorded only when the bind source was
    /// exactly a host filesystem root, captured before setup. A bind of
    /// that root carries kernel root `/` like a fresh mount of that
    /// filesystem type would; the device is what tells the bind's row
    /// from a fresh mount's.
    source_device: Option<Vec<u8>>,
}

impl UserBind {
    /// The bind at guest path `target`, staged at `staging` for a bind under
    /// `/tmp`. `None` for a target this cannot show as a root: a relative
    /// one, one with a `..`, or one the mountinfo grammar cannot carry.
    fn new(target: &Path, staging: Option<&Path>, source_device: Option<Vec<u8>>) -> Option<Self> {
        let named = |path: &Path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|component| component == std::path::Component::ParentDir)
        };
        if !named(target) || staging.is_some_and(|staging| !named(staging)) {
            return None;
        }
        // As the kernel spells a mountpoint: no `.` and no trailing `/` (a
        // bind at exactly `/tmp` is staged at the private tmp directory
        // itself).
        let target: PathBuf = target.components().collect();
        if !mountinfo_field_is_canonical(&mountinfo_escape_path(&target)) {
            return None;
        }
        let staging: Option<PathBuf> = staging.map(|staging| staging.components().collect());
        let mut named = vec![mountinfo_escape_path(&target)];
        named.extend(staging.as_deref().map(mountinfo_escape_path));
        let mut resolved = vec![mountinfo_escape_path(&canonical_mount_target(&target))];
        resolved.extend(
            staging
                .as_deref()
                .map(|staging| mountinfo_escape_path(&canonical_mount_target(staging))),
        );
        resolved.retain(|mountpoint| !named.contains(mountpoint));
        Some(Self {
            target,
            named,
            resolved,
            source_device,
        })
    }

    /// The rows of the completed guest namespace `rows` at this bind's
    /// mountpoints as named (`named`) or as resolved, which are neither the
    /// host's own (`host_rows`) nor a filesystem's root -- unless the row is
    /// this bind of a filesystem root, known by its source device.
    fn rows<'rows>(
        &self,
        rows: &'rows [MountRow],
        host_rows: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
        named: bool,
    ) -> impl Iterator<Item = &'rows MountRow> {
        let mountpoints = if named {
            self.named.clone()
        } else {
            let mut resolved = self.resolved.clone();
            // The kernel shows a mountpoint with its symbolic links resolved.
            if let Ok(target) = fs::canonicalize(&self.target) {
                resolved.push(mountinfo_escape_path(&target));
            }
            resolved
        };
        let host_rows = host_rows.to_vec();
        let source_device = self.source_device.clone();
        rows.iter().filter(move |row| {
            mountpoints.contains(&row.mountpoint)
                && (row.root != b"/"
                    || source_device
                        .as_ref()
                        .is_some_and(|device| *device == row.device))
                && !host_rows.iter().any(|(mountpoint, root, device)| {
                    *mountpoint == row.mountpoint && *root == row.root && *device == row.device
                })
        })
    }
}

/// Say that a user bind's mountinfo rows keep the host source path as their
/// root: Hermit could not identify them, so the guest can see that path.
fn warn_unrewritten_bind(target: &Path) {
    crate::app::tracing::diagnostic_eprintln!(
        "WARNING: /proc/self/mountinfo shows the host source path of the bind at {}: \
         Hermit could not identify its rows (https://github.com/rrnewton/hermit/issues/4266).",
        target.display()
    );
}

impl MountInfoRootSource {
    fn new(source: &Path, target: &Path, deterministic_root: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            source: Some(open_path(source).with_context(|| {
                format!(
                    "Failed to pin mountinfo provenance source {}",
                    source.display()
                )
            })?),
            target: target.to_path_buf(),
            deterministic_root: Some(deterministic_root.to_vec()),
            rewrite_descendant_roots: false,
            raw_mountpoint_prefix: None,
            deterministic_mountpoint_prefix: None,
        })
    }

    fn private_tmp(source: &Path) -> Result<Self, Error> {
        let mut provenance = Self::new(source, Path::new("/tmp"), DETERMINISTIC_TMP_ROOT)?;
        provenance.rewrite_descendant_roots = true;
        provenance.raw_mountpoint_prefix = Some(mountinfo_escape_path(source));
        provenance.deterministic_mountpoint_prefix = Some(b"/tmp".to_vec());
        Ok(provenance)
    }

    /// Preserve a user-provided `/tmp` mount's own root while translating the
    /// randomly named staging mountpoint back to the guest path. This does not
    /// claim Hermit ownership of the mounted filesystem: the exact top mount is
    /// selected by a held target descriptor after setup, and only field 5's
    /// internal staging prefix is rewritten.
    fn translated_tmp_mountpoint(staging_path: &Path) -> Self {
        Self {
            source: None,
            target: PathBuf::from("/tmp"),
            deterministic_root: None,
            rewrite_descendant_roots: false,
            raw_mountpoint_prefix: Some(mountinfo_escape_path(staging_path)),
            deterministic_mountpoint_prefix: Some(b"/tmp".to_vec()),
        }
    }

    fn resolve(&self) -> Result<MountInfoRootRewrite, Error> {
        let target = open_path(&self.target).with_context(|| {
            format!(
                "Failed to pin mountinfo provenance target {}",
                self.target.display()
            )
        })?;
        let target_metadata = target.metadata().with_context(|| {
            format!(
                "Failed to inspect pinned mountinfo provenance target {}",
                self.target.display()
            )
        })?;
        if let Some(source) = &self.source {
            let source_metadata = source.metadata().with_context(|| {
                format!(
                    "Failed to inspect pinned mountinfo provenance source for {}",
                    self.target.display()
                )
            })?;
            if (source_metadata.dev(), source_metadata.ino())
                != (target_metadata.dev(), target_metadata.ino())
            {
                let message = format!(
                    "Refusing mountinfo provenance for {}: the completed mount target does not match \
                     the pinned Hermit-owned source",
                    self.target.display()
                );
                // Typed only for the frozen-file binds, where the host
                // replacing the file under the completed mount during
                // setup (its rename detaching the bind) is the proven
                // cause and a setup retry can recover. A mismatch at a
                // directory root (private /tmp, nscd) has no such proven
                // cause, so it stays an ordinary, unretryable refusal.
                if self.target.as_path() == Path::new(GROUP_FILE)
                    || self.target.as_path() == Path::new(LD_SO_CACHE)
                {
                    return Err(Error::new(hermit::SetupDetached).context(message));
                }
                return Err(Error::msg(message));
            }
        }
        let raw_mount_id = mount_id_for_fd(target.as_raw_fd()).with_context(|| {
            format!(
                "Failed to identify the mount containing proven target {}",
                self.target.display()
            )
        })?;
        let observed_root = (self.rewrite_descendant_roots || self.deterministic_root.is_none())
            .then(|| mountinfo_root_for_id(raw_mount_id))
            .transpose()
            .with_context(|| {
                format!(
                    "Failed to identify the proven mount root for {}",
                    self.target.display()
                )
            })?;
        let deterministic_root = self
            .deterministic_root
            .clone()
            .or_else(|| observed_root.clone())
            .expect("an explicit or observed root is required");
        Ok(MountInfoRootRewrite {
            raw_mount_id,
            deterministic_root: deterministic_root.clone(),
            raw_root_prefix: self.rewrite_descendant_roots.then(|| {
                observed_root
                    .clone()
                    .expect("descendant rewriting captured the observed root")
            }),
            deterministic_root_prefix: self.rewrite_descendant_roots.then_some(deterministic_root),
            raw_mountpoint_prefix: self.raw_mountpoint_prefix.clone(),
            deterministic_mountpoint_prefix: self.deterministic_mountpoint_prefix.clone(),
        })
    }
}

// Bind mount sources must outlive Reverie's pre-exec container setup, which
// applies the mounts in the forked child before exec. Hold this guard in the
// caller until after `Container::run` returns so the backing temp files still
// exist when the child binds them.
/// Hermit's staged mirror of the host `/etc`: a private directory holding
/// the frozen files as regular files, symbolic links recreated, and empty
/// mountpoints the backend stage binds fill, bound recursively over the
/// guest's `/etc`. The guard holds its temp directory until after
/// container setup, like the bind sources it replaces.
#[derive(Debug)]
struct EtcStage {
    // Automatic path-based cleanup is disabled at creation. Only the
    // locked descriptor may be used to traverse the stage, even on error.
    _dir: tempfile::TempDir,
    stage: PathBuf,
    /// The staged frozen files (mirror bind targets share their names, so
    /// existence alone cannot tell a frozen file from a mirrored one).
    _frozen: Vec<PathBuf>,
    /// The stage's directory (`_dir`), open and locked with an exclusive
    /// `flock` from the moment this run takes it ([`locked_etc_stage_dir`]).
    /// The lock belongs to the open file description, so every process with
    /// a descriptor for it holds the lock: the hermit process, and the
    /// container init that Reverie forks from it without an exec. Nothing
    /// else does: the descriptor closes on exec, so no guest process holds
    /// it. Where those two are all that can use the stage
    /// ([`StageUsers::HermitAndInit`]), a stage whose lock another run can
    /// take is abandoned, and the next stage made beside it removes it
    /// ([`remove_abandoned_etc_stages`]). Fields drop only after
    /// `Drop::drop` has run, so this run lets the lock go only once it has
    /// removed the stage.
    _lock: File,
}

/// Who can use a staged guest `/etc` while it is mounted, and so whether a
/// free lock ([`EtcStage::_lock`]) shows that nothing uses it any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StageUsers {
    /// The hermit process and the container init it forks without an exec,
    /// both holding the lock. When the lock is free both are gone, and so is
    /// the guest: an init's exit ends its PID namespace. Every launch but
    /// `--namespace-only` stages this way.
    HermitAndInit,
    /// The hermit process and a guest that hermit execs as PID 1 of its own
    /// namespace (`--namespace-only`). The lock does not survive that exec,
    /// and the guest is tied to hermit only by `PR_SET_PDEATHSIG`, which the
    /// guest may clear and Linux clears on a credential change
    /// (`commit_creds`). So the guest can outlive hermit and still use the
    /// stage, and a free lock proves nothing. Such a stage takes a name no
    /// other run removes ([`ETC_STAGE_UNSWEPT_PREFIX`]): a run killed by
    /// SIGKILL leaves it in the temp directory, as every killed run's stage
    /// was left before abandoned stages were removed.
    HermitAndExecdGuest,
}

/// The start of every staged guest `/etc` directory's name that another run
/// removes once nothing holds it ([`StageUsers::HermitAndInit`],
/// [`remove_abandoned_etc_stages`]).
const ETC_STAGE_PREFIX: &str = ".hermit-etc-stage-";

/// The start of a staged guest `/etc` directory's name that no other run
/// removes ([`StageUsers::HermitAndExecdGuest`]). It does not begin with
/// [`ETC_STAGE_PREFIX`].
const ETC_STAGE_UNSWEPT_PREFIX: &str = ".hermit-etc-unswept-";

/// Bound losses between creation and locking. A sweeper now ignores an
/// unpublished directory, but another process may still move or lock it.
const ETC_STAGE_ATTEMPTS: usize = 8;

/// `flock(2)` on `file` with `operation` (`LOCK_EX`, `LOCK_NB`, ...).
fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    // SAFETY: `flock` only reads the descriptor and the operation.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether `path` still names the directory `dir` has open: not removed,
/// and not removed and made again, since `dir` was opened. (While `dir` is
/// open its inode stays allocated, so a directory made again at `path` has
/// another inode.)
fn names_open_directory(path: &Path, dir: &File) -> bool {
    match (fs::symlink_metadata(path), dir.metadata()) {
        (Ok(named), Ok(open)) => (named.dev(), named.ino()) == (open.dev(), open.ino()),
        _ => false,
    }
}

/// Reach the locked directory even if its public name changes. Only use
/// this path while holding `dir`. The mount plan still needs ordinary
/// paths that remain usable by the child during container setup.
fn stage_by_fd(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/thread-self/fd/{}", dir.as_raw_fd()))
}

/// The empty file beside `etc` binds this version of the stage layout to
/// the original name (including the sweep policy) and both directory
/// identities. A copy on a different inode will not match.
/// Only `etc` is bound into the guest. This is provenance between cooperating
/// runs, not authentication against a process with the same credentials.
fn stage_marker(root: &Path, dir: &File) -> io::Result<PathBuf> {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("invalid staged guest /etc name"))?;
    let wrapper = dir.metadata()?;
    let pinned = stage_by_fd(dir);
    let etc = fs::symlink_metadata(pinned.join("etc"))?;
    if !etc.is_dir() || etc.dev() != wrapper.dev() || etc.uid() != wrapper.uid() {
        return Err(io::Error::other("invalid staged guest /etc directory"));
    }
    Ok(pinned.join(format!(
        ".hermit-v1-{name}-{}-{}-{}",
        wrapper.dev(),
        wrapper.ino(),
        etc.ino(),
    )))
}

/// Allocate the wrapper, its empty `etc` and the lock ([`EtcStage::_lock`]).
fn locked_etc_stage_dir(temp: &Path, prefix: &str) -> Result<(tempfile::TempDir, File), Error> {
    locked_etc_stage_dir_planted(temp, prefix, &mut |_, _| {}).map(|(dir, lock, _)| (dir, lock))
}

/// Where [`locked_etc_stage_dir_planted`] calls its hook on a new directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttemptStep {
    /// Made, not yet opened.
    Made,
    /// Opened, not yet locked.
    Opened,
}

/// [`locked_etc_stage_dir`], with `between` run on each new directory at
/// each [`AttemptStep`] before its lock (a test plants another run's removal
/// or lock there), and the count of attempts lost.
///
/// Publish the marker last, under the lock. Leave an unclaimed directory
/// alone on every error, including a lost attempt or a failure to publish.
/// An interruption before publication can strand an empty wrapper or its
/// empty `etc`. A later run cannot distinguish either from unrelated data.
fn locked_etc_stage_dir_planted(
    temp: &Path,
    prefix: &str,
    between: &mut dyn FnMut(AttemptStep, &Path),
) -> Result<(tempfile::TempDir, File, usize), Error> {
    for lost in 0..ETC_STAGE_ATTEMPTS {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .permissions(fs::Permissions::from_mode(0o700))
            .disable_cleanup(true)
            .tempdir_in(temp)
            .with_context(|| {
                format!(
                    "Failed to create the private staged guest /etc in {}",
                    temp.display()
                )
            })?;
        let made = match fs::symlink_metadata(dir.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).context("Failed to identify the new staged guest /etc");
            }
        };
        between(AttemptStep::Made, dir.path());
        let lock = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir.path())
        {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to open the private staged guest /etc at {} to lock it",
                        dir.path().display()
                    )
                });
            }
        };
        between(AttemptStep::Opened, dir.path());
        match flock(&lock, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EWOULDBLOCK) => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to lock the private staged guest /etc at {}",
                        dir.path().display()
                    )
                });
            }
        }
        let opened = lock.metadata()?;
        let pinned = stage_by_fd(&lock);
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if (made.dev(), made.ino()) != (opened.dev(), opened.ino())
            || opened.uid() != uid
            || opened.mode() & 0o077 != 0
            || !names_open_directory(dir.path(), &lock)
            || fs::read_dir(&pinned)?.next().transpose()?.is_some()
        {
            continue;
        }
        fs::create_dir(pinned.join("etc")).context("Failed to create the staged guest /etc")?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(stage_marker(dir.path(), &lock)?)
            .context("Failed to mark the private staged guest /etc")?;
        return Ok((dir, lock, lost));
    }
    anyhow::bail!(
        "Failed to create the private staged guest /etc in {}: another run removed or held \
         each of the {ETC_STAGE_ATTEMPTS} directories made for it before this run could lock \
         them",
        temp.display()
    )
}

/// The filesystems on which a stage's lock holds it against every run that
/// can reach it: local ones, which one kernel serves, by `statfs(2)`'s
/// `f_type` (include/uapi/linux/magic.h). On any other, a directory's
/// `flock(2)` may stay on the host that took it. NFS has no `flock` method for
/// a directory (`nfs_dir_operations`), so fs/locks.c takes a lock only the
/// client's kernel sees, and a run on another host that shares the directory
/// could lock a live stage and remove it. ext2 and ext3 share ext4's type. An
/// overlay's writes, a stage included, land in its upper directory, which no
/// other overlay mount may use and nothing may change while it is mounted
/// (Documentation/filesystems/overlayfs.rst), so one kernel serves it too.
/// What `statfs` cannot see is an export: a local filesystem exported over NFS
/// is shared with each client's kernel, whose flock stays on the client, so a
/// stage a run there holds looks unheld here. The guard does not cover such a
/// directory.
const LOCAL_STAGE_FILESYSTEMS: [libc::c_long; 6] = [
    libc::EXT4_SUPER_MAGIC,
    libc::XFS_SUPER_MAGIC,
    libc::BTRFS_SUPER_MAGIC,
    libc::TMPFS_MAGIC,
    libc::F2FS_SUPER_MAGIC,
    libc::OVERLAYFS_SUPER_MAGIC,
];

/// `statfs(2)`'s `f_type` for the filesystem `path` is on.
fn filesystem_type(path: &Path) -> io::Result<libc::c_long> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated, and `statfs` fills `stats` when it
    // succeeds.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `stats` is filled.
    Ok(unsafe { stats.assume_init() }.f_type)
}

/// Why [`remove_abandoned_etc_stages`] leaves the stages in `temp` alone:
/// its filesystem's type, `kind`, is not one of [`LOCAL_STAGE_FILESYSTEMS`],
/// or could not be read. `None` where it is one of them.
fn stage_sweep_skipped(temp: &Path, kind: &io::Result<libc::c_long>) -> Option<String> {
    let filesystem = match kind {
        Ok(kind) if LOCAL_STAGE_FILESYSTEMS.contains(kind) => return None,
        Ok(kind) => {
            format!("its filesystem (statfs type {kind:#x}) is not one Hermit knows is local")
        }
        Err(error) => format!("its filesystem's type could not be read ({error})"),
    };
    Some(format!(
        "hermit: note: not removing staged guest /etc directories that killed runs left in {}: \
         {filesystem}, so a run on another host that shares it might hold one. They stay, as \
         every killed run's stage did before.",
        temp.display()
    ))
}

/// Whether `temp` holds a directory of this user's named like a stage
/// ([`ETC_STAGE_PREFIX`]), so that the note of [`stage_sweep_skipped`] has
/// something to say. A listing only: it opens and removes nothing.
fn holds_a_stage_of_this_user(temp: &Path) -> bool {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    fs::read_dir(temp).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .as_bytes()
                .starts_with(ETC_STAGE_PREFIX.as_bytes())
                && fs::symlink_metadata(entry.path())
                    .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == uid)
        })
    })
}

/// Remove every staged guest `/etc` in `temp` that no run holds.
///
/// A run removes its own stage when its guard drops ([`EtcStage`]'s `Drop`),
/// but a run killed by SIGKILL (a CPU-budget or deadline kill) runs no
/// `Drop`. Only the marked layout is eligible. Leave legacy, incomplete
/// and malformed directories alone. A stage a guest can outlive Hermit
/// with has a different name and a different marker. A free lock on a
/// sweepable stage proves that both Hermit and init are gone, and sweeps
/// exclude one another by holding that same lock through removal.
///
/// Only this user's directories are considered, each opened without
/// following a symbolic link, and its owner checked both before the open
/// and on the directory opened; another user's entry, or anything but a
/// directory, is left alone without a word. One of this user's stages that
/// cannot be opened, locked or removed is reported by path, and the caller
/// goes on: another run's leftovers never fail this one.
///
/// Only on a local filesystem ([`LOCAL_STAGE_FILESYSTEMS`]): anywhere else
/// nothing is removed, and a note on stderr says why.
fn remove_abandoned_etc_stages(temp: &Path) {
    remove_abandoned_etc_stages_on(temp, &filesystem_type(temp));
}

/// [`remove_abandoned_etc_stages`] where `temp`'s filesystem type is `kind`,
/// which the tests give for filesystems they cannot mount.
fn remove_abandoned_etc_stages_on(temp: &Path, kind: &io::Result<libc::c_long>) {
    sweep_etc_stages(temp, kind, |_| {}, |_| {});
}

/// Run test hooks after locking a stage and at the last identity check
/// before retiring it.
fn sweep_etc_stages(
    temp: &Path,
    kind: &io::Result<libc::c_long>,
    mut after_check: impl FnMut(&Path),
    mut after_lock: impl FnMut(&Path),
) {
    if let Some(note) = stage_sweep_skipped(temp, kind) {
        // The outer process prepares the guest here, where a capped run's
        // diagnostics must not wait on a stderr nobody drains.
        if holds_a_stage_of_this_user(temp) {
            crate::app::tracing::diagnostic_eprintln!("{note}");
        }
        return;
    }
    let entries = match fs::read_dir(temp) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                "Failed to list {} for staged guest /etc directories no run holds: {error}",
                temp.display()
            );
            return;
        }
    };
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .as_bytes()
            .starts_with(ETC_STAGE_PREFIX.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        if !fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == uid)
        {
            continue;
        }
        let dir = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    "Failed to open the staged guest /etc at {} to see whether a run holds it: \
                     {error}",
                    path.display()
                );
                continue;
            }
        };
        // The owner again, of the directory opened, which the lock, the path
        // check and the removal act on: the entry the lstat saw may have been
        // removed since, and another user's made in its place.
        if !dir
            .metadata()
            .is_ok_and(|metadata| metadata.uid() == uid && metadata.mode() & 0o077 == 0)
        {
            continue;
        }
        // A mount here may differ from the temp directory's filesystem.
        // Avoid taking the lock from a creator before it has even made
        // `etc`. This is only a filter. Check provenance under the lock.
        let pinned = stage_by_fd(&dir);
        if !filesystem_type(&pinned).is_ok_and(|kind| LOCAL_STAGE_FILESYSTEMS.contains(&kind))
            || !fs::symlink_metadata(pinned.join("etc")).is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        match flock(&dir, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EWOULDBLOCK) => continue,
            Err(error) => {
                tracing::warn!(
                    "Failed to lock the staged guest /etc at {} to see whether a run holds it: \
                     {error}",
                    path.display()
                );
                continue;
            }
        }
        after_lock(&path);
        let _ = remove_etc_stage(&path, &dir, IfGone::Quiet, &mut after_check);
    }
}

/// Whether [`remove_etc_stage`] reports a stage that is already gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IfGone {
    /// The run's own stage, which it held: gone means another process
    /// removed a held stage, which is what the lock exists to prevent.
    Report,
    /// An abandoned stage another run may be removing at the same moment.
    Quiet,
}

/// Retire only the payload proved to be ours under the lock. There are
/// exactly two entries in the private wrapper. Never follow a link to a
/// marker, descend through the public name or remove arbitrary siblings.
fn retire_etc_stage(root: &Path, dir: &File, after_check: impl FnOnce(&Path)) -> io::Result<()> {
    let gone = || io::Error::from(io::ErrorKind::NotFound);
    if !names_open_directory(root, dir) {
        return Err(gone());
    }
    let pinned = stage_by_fd(dir);
    let marker = stage_marker(root, dir)?;
    let metadata = fs::symlink_metadata(&marker)?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.len() != 0
        || metadata.uid() != dir.metadata()?.uid()
    {
        return Err(io::Error::other("invalid staged guest /etc marker"));
    }
    let payload = pinned.join("etc");
    for entry in fs::read_dir(&pinned)? {
        let path = entry?.path();
        if path != marker && path != payload {
            return Err(io::Error::other(
                "unexpected entry beside the staged guest /etc",
            ));
        }
    }

    after_check(root);
    // Mirroring preserves read-only host modes. Open these up before
    // removal (https://github.com/facebookexperimental/hermit/issues/584).
    // Only the private contents of the locked directory are traversed.
    restore_owner_access(dir.as_raw_fd(), c"etc");
    fs::remove_dir_all(payload)?;
    fs::remove_file(marker)?;

    // Linux has no conditional unlink by inode. A rename after this last
    // check can at most remove an empty replacement. Never recurse here.
    if !names_open_directory(root, dir) {
        return Err(gone());
    }
    fs::remove_dir(root)
}

/// Report a failed removal, including a missing held stage. An unmarked
/// candidate in a sweep (including an old stage) is left alone quietly.
fn remove_etc_stage(
    root: &Path,
    dir: &File,
    if_gone: IfGone,
    after_check: impl FnOnce(&Path),
) -> bool {
    match retire_etc_stage(root, dir, after_check) {
        Err(error) if error.kind() != io::ErrorKind::NotFound || if_gone == IfGone::Report => {
            tracing::warn!(
                "Failed to remove the staged guest /etc at {}: {error}",
                root.display()
            );
            true
        }
        _ => false,
    }
}

impl EtcStage {
    /// Open sources through the locked wrapper, even after its name check.
    /// This path is local to the preparing thread. Never put it in a mount
    /// or in a guest path mapping.
    fn pinned_root(&self) -> PathBuf {
        stage_by_fd(&self._lock).join("etc")
    }

    /// The public name of a frozen file for the child's mount plan.
    fn file(&self, guest_path: &Path) -> PathBuf {
        self.stage.join(guest_path.file_name().unwrap_or_default())
    }
}

impl Drop for EtcStage {
    /// Remove the stage ([`remove_etc_stage`]), still holding its lock, and
    /// report it if it is already gone. [`frozen_etc_stage`] builds this
    /// guard before it stages anything, so a failed setup is removed the
    /// same way.
    fn drop(&mut self) {
        let _ = remove_etc_stage(self._dir.path(), &self._lock, IfGone::Report, |_| {});
    }
}

/// Add owner read, write and search to the directory `name` (relative to the
/// directory descriptor `parent`) and to every directory below it, each
/// before it is listed, so one its owner could neither list nor search opens
/// up too. Each directory is opened `O_PATH | O_DIRECTORY | O_NOFOLLOW`
/// relative to its parent's descriptor and changed through its own
/// descriptor, so a symbolic link is never followed or changed, even one that
/// replaces a directory during the walk. A directory whose owner already has
/// all three is not changed. Errors are left to the removal that follows,
/// which reports them.
fn restore_owner_access(parent: libc::c_int, name: &std::ffi::CStr) {
    // SAFETY: `openat` only reads its arguments, which hold what it needs:
    // - `parent` is the locked wrapper or an open subdirectory, kept open
    //   across this recursion (the standalone test uses `AT_FDCWD`);
    // - `name` is a `CStr`, so the pointer names a NUL-terminated string
    //   that outlives the call;
    // - the flags open a path handle that needs no read permission
    //   (`O_PATH`), closed on exec (`O_CLOEXEC`). `O_NOFOLLOW` applies to the
    //   last component only, and with `O_PATH` alone it would open a
    //   symbolic link itself; `O_DIRECTORY` is what refuses one (`ENOTDIR`).
    //   The stage walk uses only single-component names.
    // A descriptor it returns is new and unowned, and the `File` below takes
    // it at once, before any early return.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return;
    }
    // SAFETY: `fd` is the new descriptor `openat` just returned; nothing
    // else owns or closes it.
    let dir = unsafe { File::from_raw_fd(fd) };
    let Ok(metadata) = dir.metadata() else {
        return;
    };
    // `fchmod` refuses an `O_PATH` descriptor; its `/proc/thread-self/fd` link names
    // exactly the directory opened above. A directory whose owner already
    // has read, write and search is left as it is.
    let by_fd = stage_by_fd(&dir);
    let mode = metadata.mode() & 0o7777;
    if mode & 0o700 != 0o700 {
        let _ = fs::set_permissions(&by_fd, fs::Permissions::from_mode(mode | 0o700));
    }
    let Ok(entries) = fs::read_dir(&by_fd) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(child) = CString::new(entry.file_name().as_bytes()) {
            restore_owner_access(dir.as_raw_fd(), &child);
        }
    }
}

pub(super) struct IdentityGuard {
    _etc_stage: Option<EtcStage>,
    ld_so_cache_origin: Option<HostInputSnapshot>,
    _nscd_dir: Option<tempfile::TempDir>,
    mountinfo_roots: Vec<MountInfoRootSource>,
    user_mount_targets: Vec<PathBuf>,
    user_binds: Vec<UserBind>,
    /// Guest targets of the caller's fresh tmpfs mounts in an image
    /// root, whose superblock options are shown as root's (no host
    /// uid/gid), like a recorded plan's fresh mounts.
    user_tmpfs_targets: Vec<PathBuf>,
    /// The host's mount table before setup, as (mountpoint, root, device):
    /// the guest's copies of these rows are not any user bind's.
    host_rows: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    /// The container's mount plan, which the container's setup installs, in
    /// order, as the last of its mounts, and what each installation created,
    /// recorded in the container's init before the guest starts
    /// ([`Self::record_plan`]).
    plan: MountPlan,
    /// The guest path of the placeholder directory the plan mounts
    /// ([`DIRECTORY_PLACEHOLDER`]), if it mounts one.
    directory_placeholder: Option<PathBuf>,
}

/// One mount of the container's mount plan.
#[derive(Clone, Debug)]
pub(super) struct PlannedMount {
    /// The mount, at the target it is installed at (a mount below guest
    /// `/tmp` is installed in Hermit's private tmp directory first).
    pub(super) mount: Mount,
    /// Whether it is plumbing the guest's machine does not have, which the
    /// guest's mount table leaves out by this identity, not by its path: a
    /// backend's own mount (DBT's statistics bind, e9patch's overlay of the
    /// rewritten program) or Detcore's placeholder directory
    /// ([`PlannedMount::placeholder`]). DBT's tmpfs at the test workdir is not
    /// one: it is the guest's working directory, shown as the caller's mount
    /// there is on every other backend.
    pub(super) backend: bool,
}

impl PlannedMount {
    /// One of the plan's own mounts.
    pub(super) fn hermit(mount: Mount) -> Self {
        Self {
            mount,
            backend: false,
        }
    }

    /// A backend's own mount.
    pub(super) fn backend(mount: Mount) -> Self {
        Self {
            mount,
            backend: true,
        }
    }

    /// Detcore's placeholder directory ([`directory_placeholder_mount`]):
    /// plumbing, which the guest's mount table leaves out as it leaves out a
    /// backend's own mounts. No path of the guest's reaches it either: it is
    /// below `/proc/fs`, which Detcore's `--proc` level table hides.
    pub(super) fn placeholder(mount: Mount) -> Self {
        Self::backend(mount)
    }
}

/// Where the guest's container mount table learns which mounts are Hermit's.
#[derive(Debug, Default)]
enum MountPlan {
    /// No table: the container's mounts were installed by its setup, without
    /// a record of what each one made (a native exec domain's container, whose
    /// declared-input mounts must follow the plan's in that setup).
    #[default]
    Unrecorded,
    /// The plan, given to the container's setup to install; what the kernel
    /// will list for each of its mounts, resolved over the host's tree before
    /// the container starts ([`installations_of`]); and, once the rows each
    /// installation created are recorded in them
    /// ([`IdentityGuard::record_plan`]), the namespace's rows as read then,
    /// which nothing changes afterwards (a container's namespace can hold
    /// hundreds of rows, so it is read and parsed once per launch).
    Recorded(
        Vec<PlannedMount>,
        Vec<Installation>,
        Option<Vec<detcore_model::container_mounts::ContainerMount>>,
    ),
    /// An image root (`--image`): every mount the guest's root can see is one
    /// the container's setup installed into the image, so all are Hermit's.
    ImageRoot,
}

/// The device named by the visible (last) host row at exactly `source`
/// (already canonical and mountinfo-escaped), only when that row's root
/// is `/`. Pure over the captured rows so unit tests never canonicalize
/// real host paths, whose spellings vary by host.
fn source_device_from_rows(
    source: &[u8],
    host_rows: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
) -> Option<Vec<u8>> {
    let (_, root, device) = host_rows
        .iter()
        .rev()
        .find(|(mountpoint, _, _)| source == mountpoint.as_slice())?;
    (root.as_slice() == b"/").then(|| device.clone())
}

impl IdentityGuard {
    /// A guard that owns no backing temp files, for container configurations
    /// (e.g. `--image`) that supply their filesystem from another source and do
    /// not use the frozen-identity bind mounts.
    pub(super) fn empty() -> Self {
        Self {
            _etc_stage: None,
            ld_so_cache_origin: None,
            _nscd_dir: None,
            mountinfo_roots: Vec::new(),
            user_mount_targets: Vec::new(),
            user_binds: Vec::new(),
            user_tmpfs_targets: Vec::new(),
            host_rows: Vec::new(),
            plan: MountPlan::Unrecorded,
            directory_placeholder: None,
        }
    }

    /// The guest path of the placeholder directory the container's setup
    /// mounts, if it mounts one (`DetConfig::directory_placeholder`).
    pub(super) fn directory_placeholder(&self) -> Option<&Path> {
        self.directory_placeholder.as_deref()
    }

    /// The exact private cache object and the input from which it was copied.
    /// A later user mount needs no pathname exception: its raw identity will
    /// not match this still-owned file, even at `/etc/ld.so.cache`.
    pub(super) fn host_input_snapshots(&self) -> Vec<HostInputSnapshot> {
        self.ld_so_cache_origin.iter().cloned().collect()
    }

    /// The staged file holding the frozen bytes for a guest `/etc` path,
    /// when identity hardening froze that path.
    #[cfg(test)]
    fn frozen_etc_path(&self, guest_path: &Path) -> Option<PathBuf> {
        let stage = self._etc_stage.as_ref()?;
        let path = stage.file(guest_path);
        stage._frozen.contains(&path).then_some(path)
    }

    /// Record that the container's setup mounts the placeholder directory at
    /// guest path `path` (or none).
    pub(super) fn set_directory_placeholder(&mut self, path: Option<PathBuf>) {
        self.directory_placeholder = path;
    }

    /// In the container's init, once its setup installed every mount and
    /// before the guest starts: keep the placeholder directory only where its
    /// guest path still reaches the tmpfs the setup mounted there (its mount,
    /// by the descriptor's mount ID, is that `hermit` tmpfs at that
    /// mountpoint). A later mount that covers it by a spelling the plan
    /// could not resolve before setup (through procfs's own links) leaves the
    /// guest's `/proc` unknown to Detcore, which then serves no placeholder
    /// directory, as without a container (`DetConfig::directory_placeholder`).
    pub(super) fn confirm_directory_placeholder(&mut self) {
        let Some(path) = self.directory_placeholder.clone() else {
            return;
        };
        let reached = (|| {
            let directory = open_path(&path).ok()?;
            let id = mount_id_for_fd(directory.as_raw_fd()).ok()?;
            let rows = namespace_rows().ok()?;
            let row = rows.iter().find(|row| row.raw_mount_id == id)?;
            Some(
                row.fstype.as_slice() == b"tmpfs"
                    && row.source.as_slice() == b"hermit"
                    && row.mountpoint == mountinfo_escape_path(&path),
            )
        })()
        .unwrap_or(false);
        if !reached {
            self.directory_placeholder = None;
        }
    }

    /// Give `plan` to `container`'s setup, which installs it after every
    /// mount the container already has, and keep it to record what each
    /// mount makes ([`Self::record_plan`]). The plan's first mount must be
    /// the container's own `/proc` ([`container_proc_mount`]), whose row
    /// marks where the plan's rows begin. Mounts the container already has
    /// come before it: `/` made private, and for `--network=local` Reverie's
    /// fresh `/sys`, which rule 2 shows as a base mountpoint.
    pub(super) fn set_plan(
        &mut self,
        container: &mut Container,
        plan: Vec<PlannedMount>,
    ) -> Result<(), Error> {
        if plan.first().map(|planned| &planned.mount) != Some(&container_proc_mount()) {
            anyhow::bail!("a container's mount plan must begin with its own /proc");
        }
        container.mounts(plan.iter().map(|planned| planned.mount.clone()));
        let installations = installations_of(&plan);
        self.plan = MountPlan::Recorded(plan, installations, None);
        Ok(())
    }

    /// The container's mounts were installed into an image root, every one
    /// of them Hermit's.
    pub(super) fn set_image_root(&mut self) {
        self.plan = MountPlan::ImageRoot;
    }

    // TODO-HUMAN-REVIEW(https://github.com/rrnewton/hermit/issues/4213):
    // Review the provenance of the container mount table's rule 1: the mount
    // IDs each installation of the plan created.
    /// Record what each mount of the plan created, in the container's init,
    /// after its setup installed the plan and before the guest starts or
    /// anything else changes the namespace (the guest cannot mount). The
    /// setup installs the plan with Reverie's own mount operation, one mount
    /// after another, as its last mounts, and the kernel lists rows in
    /// creation order. The premise: the setup makes `/` recursively private
    /// (`namespace_container`) before the plan's first mount, the
    /// container's `/proc`, so no host mount or unmount propagates into the
    /// namespace after that, and no row can follow that `/proc` but the
    /// plan's own. So the plan's rows are the end of the namespace's list,
    /// each installation's together and in plan order:
    /// `detcore_model::container_mounts::assign_installed_rows` walks them
    /// back from the end, giving each to the installation that made it (a
    /// recursive bind's copies included), until it reaches the plan's first
    /// row, the container's `/proc`. A row is matched by the mountpoint its
    /// installation's target resolved to when the setup installed it
    /// ([`installations_of`], resolved before the container starts), never by
    /// how the target resolves after later mounts. Then
    /// `check_installed_rows` refuses the record unless every mount that
    /// creates a row got one at its recorded target and the first row is
    /// this namespace's own procfs ([`is_this_namespaces_proc`]): a walk that
    /// ran past the plan into the host's rows (which hold a copy of the
    /// host's `/proc` at the same path) is refused, not trusted. No process
    /// is created for this, so no guest PID moves. Nothing for a plan with
    /// no record.
    pub(super) fn record_plan(&mut self) -> Result<(), Error> {
        let MountPlan::Recorded(plan, installations, recorded) = &mut self.plan else {
            return Ok(());
        };
        if recorded.is_some() {
            return Ok(());
        }
        let rows = namespace_rows()?;
        if !assign_installed_rows(&rows, installations) {
            anyhow::bail!(
                "the container's mount table has no row for the plan's first mount, its /proc, \
                 so the plan's rows cannot be told from the host's"
            );
        }
        if let Err(refusal) = check_installed_rows(&rows, installations, is_this_namespaces_proc) {
            // A bind installation with no row at its target was detached
            // when the host replaced the file underneath it during setup
            // (https://github.com/rrnewton/hermit/issues/4799): typed, so
            // the launcher may retry setup. Any other refusal (a fresh
            // mount missing, the first row not this namespace's /proc)
            // stays an ordinary, unretryable refusal.
            let detached_bind = plan
                .iter()
                .zip(installations.iter())
                .any(|(planned, inst)| {
                    is_bind_mount(&planned.mount)
                        && !inst.mountpoints.is_empty()
                        && !inst.ids.iter().any(|id| {
                            rows.iter().any(|row| {
                                row.raw_mount_id == *id
                                    && inst.mountpoints.contains(&row.mountpoint)
                            })
                        })
                });
            let message = format!("refusing the container's mount table: {refusal}");
            if detached_bind {
                return Err(Error::new(hermit::SetupDetached).context(message));
            }
            anyhow::bail!(message);
        }
        *recorded = Some(rows);
        Ok(())
    }

    /// Forget the record of a plan whose container's setup is followed by
    /// more mounts (a native exec domain's declared inputs), so that the
    /// plan's rows are not the end of the namespace's list: no table.
    #[cfg(feature = "native-exec")]
    pub(super) fn forget_plan(&mut self) {
        self.plan = MountPlan::Unrecorded;
    }

    /// The container mount table ([`Self::container_mount_table_of`]) and the
    /// namespace's identity order (the order Detcore validates guest
    /// mountinfo views against), from ONE read of the namespace's rows, with
    /// the namespace they were read in (`hermit::current_mount_namespace`).
    /// Two reads need not agree: when a host process removes the directory a
    /// host mount was on, Linux detaches the mounts on that dentry in every
    /// mount namespace (`detach_mounts`, from `vfs_rmdir`, `vfs_unlink` and
    /// rename), this private one included, so a copied host row can leave
    /// between them. One read gives a table whose every row is in the order.
    pub(super) fn container_mount_view(&self) -> Result<ContainerMountView, Error> {
        let namespace = hermit::current_mount_namespace()?;
        let contents = fs::read("/proc/thread-self/mountinfo")
            .context("Failed to read the guest mount table for its identity order")?;
        let rows = detcore_model::container_mounts::parse_container_mounts(&contents)
            .ok_or_else(|| anyhow!("the guest mount table has a malformed row"))?;
        let autofs_roots = detcore_model::container_mounts::autofs_mountpoints(&rows)
            .ok_or_else(|| anyhow!("an autofs mountpoint in the guest mount table is malformed"))?;
        let table = match &self.plan {
            MountPlan::Unrecorded => None,
            _ => self.container_mount_table_of(rows)?,
        };
        let order = hermit::mountinfo_identity_order_keeping_from_raw(
            &contents,
            &table
                .as_ref()
                .map(ContainerMountTable::shown_mount_ids)
                .unwrap_or_default(),
        )
        .context("Failed to capture guest mountinfo identity order")?;
        if hermit::current_mount_namespace()? != namespace {
            anyhow::bail!("the guest mount table was read across a change of mount namespace");
        }
        let root_rewrites = rewrites_of_snapshot(self.mountinfo_root_rewrites()?, &order);
        Ok(ContainerMountView {
            table,
            order,
            namespace,
            root_rewrites,
            autofs_roots,
        })
    }

    /// The guest's container mount table
    /// (`detcore_model::container_mounts::ContainerMountTable::select`) over
    /// `current`, the rows of this process's mount namespace, which must be
    /// the completed, quiescent guest namespace (with the guest's root), after
    /// [`Self::record_plan`]. `None` where the plan has no record
    /// ([`MountPlan::Unrecorded`]).
    ///
    /// Rule 1's rows are those the installations recorded
    /// (`detcore_model::container_mounts::owned_mounts`, over the rows the
    /// plan was recorded from), a backend's own excepted, and every row under
    /// an image root. Rule 2's are the top mounts at the base mountpoints,
    /// proven by a descriptor held on each. Host FUSE seed rows stay in the
    /// topology, for ancestry and for the mount a file on one reports, and are
    /// only never shown (`is_ephemeral_host_seed`), unless the plan installed
    /// one. A row of the record that `current` no longer has is simply absent.
    fn container_mount_table_of(
        &self,
        current: Vec<detcore_model::container_mounts::ContainerMount>,
    ) -> Result<Option<ContainerMountTable>, Error> {
        let (mut rows, installed, backend, fresh) = match &self.plan {
            MountPlan::Unrecorded => return Ok(None),
            MountPlan::Recorded(_, _, None) => {
                anyhow::bail!(
                    "the container mount table was asked for before the plan was recorded"
                )
            }
            MountPlan::Recorded(plan, installations, Some(rows)) => {
                let (installed, backend) = owned_mounts(rows, installations);
                // The rows of the plan's fresh (not bind) mounts, one each.
                let fresh = plan
                    .iter()
                    .zip(installations)
                    .filter(|(planned, _)| !is_bind_mount(&planned.mount))
                    .flat_map(|(_, installation)| installation.ids.iter().copied())
                    .collect::<std::collections::BTreeSet<_>>();
                (current, installed, backend, fresh)
            }
            MountPlan::ImageRoot => {
                // Every row under an image root is one the setup installed.
                // The placeholder directory's (the one tmpfs at its path) is
                // plumbing, which the table leaves out as it leaves out a
                // backend's own mounts (`PlannedMount::placeholder`): not
                // installed for rule 1, and never shown by rules 2 and 3.
                let placeholder: std::collections::BTreeSet<u64> = current
                    .iter()
                    .filter(|row| {
                        self.directory_placeholder.as_deref().is_some_and(|path| {
                            row.mountpoint == mountinfo_escape_path(path)
                                && row.fstype.as_slice() == b"tmpfs"
                        })
                    })
                    .map(|row| row.raw_mount_id)
                    .collect();
                let installed = current
                    .iter()
                    .map(|row| row.raw_mount_id)
                    .filter(|id| !placeholder.contains(id))
                    .collect();
                // The caller's fresh tmpfs mounts, by guest target:
                // their superblock options lose the host uid/gid below,
                // like a recorded plan's fresh mounts.
                let fresh = current
                    .iter()
                    .filter(|row| {
                        row.fstype.as_slice() == b"tmpfs"
                            && self
                                .user_tmpfs_targets
                                .iter()
                                .any(|target| row.mountpoint == mountinfo_escape_path(target))
                    })
                    .map(|row| row.raw_mount_id)
                    .collect();
                (current, installed, placeholder, fresh)
            }
        };
        for row in &mut rows {
            if fresh.contains(&row.raw_mount_id) {
                row.super_options = superblock_options_as_root(&row.super_options);
            }
        }
        let never = rows
            .iter()
            .filter(|row| row.is_ephemeral_host_seed() && !installed.contains(&row.raw_mount_id))
            .map(|row| row.raw_mount_id)
            .chain(backend)
            .collect();
        let base = hermit::base_mountpoint_mount_ids();
        Ok(Some(ContainerMountTable::select(
            &rows, &installed, &base, &never,
        )))
    }

    /// Include an automatically-created private `/tmp` in mountinfo provenance.
    /// User-supplied `--tmp` paths deliberately do not call this method.
    pub(super) fn add_private_tmp(&mut self, source: &Path) -> Result<(), Error> {
        self.mountinfo_roots
            .push(MountInfoRootSource::private_tmp(source)?);
        Ok(())
    }

    /// Show a user's bind at guest path `target` (staged at `staging` for a
    /// bind under `/tmp`) with the target as its mountinfo root
    /// ([`UserBind`]).
    /// Record a caller tmpfs at guest `target` in an image root, so its
    /// row's superblock options are stripped of the host uid/gid.
    pub(super) fn add_user_tmpfs(&mut self, target: &Path) {
        self.user_tmpfs_targets.push(target.to_path_buf());
    }

    /// The device of the host filesystem whose root `source` is, from the
    /// host rows captured before setup. The visible (last) host row at
    /// exactly the canonical source mountpoint is the only candidate, and
    /// it qualifies only when its root is `/`. `None` when there is no
    /// source, no exact mountpoint row, or that row is not a filesystem
    /// root.
    fn source_device(&self, source: Option<&Path>) -> Option<Vec<u8>> {
        let source = mountinfo_escape_path(&canonical_mount_target(source?));
        source_device_from_rows(&source, &self.host_rows)
    }

    pub(super) fn add_user_bind(
        &mut self,
        target: &Path,
        staging: Option<&Path>,
        source: Option<&Path>,
    ) {
        if self.user_binds.is_empty() {
            match mount_rows() {
                Ok(rows) => {
                    self.host_rows = rows
                        .into_iter()
                        .map(|row| (row.mountpoint, row.root, row.device))
                        .collect();
                }
                Err(_) => return warn_unrewritten_bind(target),
            }
        }
        let source_device = self.source_device(source);
        match UserBind::new(target, staging, source_device) {
            Some(bind) => self.user_binds.push(bind),
            None => warn_unrewritten_bind(target),
        }
    }

    /// Translate the internal staging path used for an explicit user mount at
    /// `/tmp`, without rewriting the user mount's root or claiming it as a
    /// Hermit-owned filesystem.
    pub(super) fn add_translated_tmp_mountpoint(&mut self, staging_path: &Path) {
        self.mountinfo_roots
            .push(MountInfoRootSource::translated_tmp_mountpoint(staging_path));
    }

    /// Drop provenance for a Hermit mount hidden by an explicit user mount.
    /// The hidden mount must also be omitted from the mount plan: otherwise its
    /// private root would remain visible as a lower stacked mountinfo row even
    /// though no pathname could reopen that exact layer afterward.
    pub(super) fn discard_mounts_shadowed_by(
        &mut self,
        mounts: &mut Vec<PlannedMount>,
        overriding_target: &Path,
    ) {
        // Host canonicalization describes the namespace only until the first
        // user mount that can replace an ancestor of this target. After that,
        // pathname resolution must follow the ordered mount plan rather than
        // the launcher's host tree. For example, mounting a new `/var` changes
        // what a later `/var/run/nscd` names and must not remove the earlier
        // hardening mount installed at the host-resolved `/run/nscd`.
        let resolution_changed = self
            .user_mount_targets
            .iter()
            .any(|earlier| overriding_target.starts_with(earlier));
        let resolved_override = if resolution_changed {
            overriding_target.to_path_buf()
        } else {
            canonical_mount_target(overriding_target)
        };
        mounts.retain(|planned| {
            // The staged /etc mirror's backend binds name staging paths,
            // not guest paths: a user mount at /tmp (or a staging parent)
            // shadows no guest path they serve, and dropping them while
            // the cover survives would leave the guest an /etc of empty
            // placeholder files. They drop only with the cover, below.
            if planned.backend
                && self
                    ._etc_stage
                    .as_ref()
                    .is_some_and(|stage| planned.mount.get_target().starts_with(&stage.stage))
            {
                return true;
            }
            !canonical_mount_target(planned.mount.get_target()).starts_with(&resolved_override)
        });
        self.mountinfo_roots.retain(|source| {
            !canonical_mount_target(&source.target).starts_with(&resolved_override)
        });
        // The staged `/etc` cover and its frozen-file binds drop together
        // above: an override at a frozen file drops that bind (the staged
        // frozen file stays shadowed below the guest's own mount), an
        // override at `/etc` or above drops cover and binds, and a mount
        // below `/etc` stacks inside the staged directory, dropping
        // neither. The mirror's backend binds serve only the cover: when
        // the override drops it, drop them too.
        if canonical_mount_target(Path::new(GUEST_ETC)).starts_with(&resolved_override)
            && let Some(stage) = &self._etc_stage
        {
            let staged = stage.stage.clone();
            mounts.retain(|planned| !planned.mount.get_target().starts_with(&staged));
        }
        self.user_mount_targets
            .push(overriding_target.to_path_buf());
    }

    /// Resolve proven source objects to exact mount IDs in the completed guest
    /// namespace.  This runs after all mounts are installed and before the guest
    /// starts, while the namespace is quiescent.  Held source and target
    /// descriptors plus the target fd's `mnt_id` avoid both pathname TOCTOU and
    /// ambiguity from stacked mounts sharing one textual mountpoint.
    pub(super) fn mountinfo_root_rewrites(&self) -> Result<Vec<MountInfoRootRewrite>, Error> {
        let mut rewrites = self
            .mountinfo_roots
            .iter()
            .map(MountInfoRootSource::resolve)
            .collect::<Result<Vec<_>, _>>()?;
        if self.user_binds.is_empty() {
            return Ok(rewrites);
        }
        let rows = mount_rows().context("Failed to read the guest mount table")?;
        // A row at a bind's target or staging path as named is that bind's;
        // only a row no bind names may go to a bind's resolved spelling.
        let mut found = std::collections::BTreeMap::<u64, Vec<u8>>::new();
        for named in [true, false] {
            for bind in &self.user_binds {
                let root = mountinfo_escape_path(&bind.target);
                for row in bind.rows(&rows, &self.host_rows, named) {
                    found.entry(row.id).or_insert_with(|| root.clone());
                }
            }
        }
        for bind in &self.user_binds {
            let root = mountinfo_escape_path(&bind.target);
            if !found.values().any(|found| *found == root) {
                warn_unrewritten_bind(&bind.target);
            }
        }
        for (raw_mount_id, deterministic_root) in found {
            // A row already carries a rewrite as one of Hermit's own mounts,
            // which keeps its fixed name, or as the staging translation of a
            // user mount at `/tmp`, which kept the mount's root: that root
            // becomes the target. Two binds at one mountpoint name the same
            // rows with the same root.
            match rewrites
                .iter_mut()
                .find(|rewrite| rewrite.raw_mount_id == raw_mount_id)
            {
                Some(rewrite) if rewrite.deterministic_root.starts_with(b"/tmpvol/.hermit/") => {}
                Some(rewrite) => rewrite.deterministic_root = deterministic_root,
                None => rewrites.push(MountInfoRootRewrite {
                    raw_mount_id,
                    deterministic_root,
                    raw_root_prefix: None,
                    deterministic_root_prefix: None,
                    raw_mountpoint_prefix: None,
                    deterministic_mountpoint_prefix: None,
                }),
            }
        }
        Ok(rewrites)
    }

    /// What a recording takes from the completed, quiescent recording
    /// namespace: the proven roots of Hermit's mounts
    /// ([`Self::mountinfo_root_rewrites`]), and the guest's container mount
    /// table with the namespace's identity order, from one read
    /// ([`Self::container_mount_view`]).
    pub(super) fn mount_provenance(&self) -> Result<hermit::MountProvenance, Error> {
        let view = self.container_mount_view()?;
        Ok(hermit::MountProvenance {
            root_rewrites: view.root_rewrites,
            container_mount_table: view.table,
            mount_ids: Some(view.order),
        })
    }
}

/// One read of a container's mount namespace
/// ([`IdentityGuard::container_mount_view`]).
pub(super) struct ContainerMountView {
    /// The container mount table, if the plan was recorded.
    pub(super) table: Option<ContainerMountTable>,
    /// The namespace's identity order (`DetConfig::mountinfo_mount_ids`).
    pub(super) order: Vec<u64>,
    /// The namespace read (`DetConfig::mountinfo_mount_namespace`).
    pub(super) namespace: detcore_model::config::MountNamespaceIdentity,
    /// The proven roots of Hermit's mounts ([`IdentityGuard::mountinfo_root_rewrites`])
    /// that name a mount of `order` (`rewrites_of_snapshot`).
    pub(super) root_rewrites: Vec<MountInfoRootRewrite>,
    /// The namespace's `autofs` mountpoints (`DetConfig::autofs_roots`),
    /// from the same read.
    pub(super) autofs_roots: Vec<PathBuf>,
}

/// `rewrites` less any that names a mount `order` does not have. The rewrites
/// come from their own reads of the namespace (a user bind's rows, its
/// recursive copies of host submounts included), and a host process that
/// removes such a copy's directory detaches it from this namespace too
/// (Linux's `detach_mounts`). A rewrite for a mount that left before the
/// snapshot applies to no row any later view can show, and Detcore refuses a
/// snapshot whose rewrites name a mount outside its order.
fn rewrites_of_snapshot(
    rewrites: Vec<MountInfoRootRewrite>,
    order: &[u64],
) -> Vec<MountInfoRootRewrite> {
    rewrites
        .into_iter()
        .filter(|rewrite| order.contains(&rewrite.raw_mount_id))
        .collect()
}

/// What Linux does with a mount(2) call carrying a [`Mount`]'s flags: the
/// branch `path_mount` takes, testing the flags in its order (fs/namespace.c
/// at v7.1.3, lines 4146-4157). Only a bind and a new filesystem make a mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MountKind {
    /// `MS_REMOUNT`, with or without `MS_BIND`: changes the options of the
    /// mount already at the target.
    Remount,
    /// `MS_BIND` without `MS_REMOUNT`: a bind of the source, which copies the
    /// mounts below it exactly when `MS_REC` is set too. A propagation flag
    /// in the same call is not applied.
    Bind { recursive: bool },
    /// `MS_SHARED`, `MS_PRIVATE`, `MS_SLAVE` or `MS_UNBINDABLE` without the
    /// flags above: changes the propagation of the mount already at the target.
    ChangeType,
    /// `MS_MOVE` without the flags above: moves the mount at the source to
    /// the target.
    Move,
    /// None of these: a new filesystem at the target.
    New,
}

/// The [`MountKind`] of `mount` (flags only accumulate, so adding one again
/// changes nothing exactly when it is already there).
pub(super) fn mount_kind(mount: &Mount) -> MountKind {
    let has = |flag: MountFlags| mount.clone().flags(flag) == *mount;
    if has(MountFlags::MS_REMOUNT) {
        MountKind::Remount
    } else if has(MountFlags::MS_BIND) {
        MountKind::Bind {
            recursive: has(MountFlags::MS_REC),
        }
    } else if [
        MountFlags::MS_SHARED,
        MountFlags::MS_PRIVATE,
        MountFlags::MS_SLAVE,
        MountFlags::MS_UNBINDABLE,
    ]
    .into_iter()
    .any(has)
    {
        MountKind::ChangeType
    } else if has(MountFlags::MS_MOVE) {
        MountKind::Move
    } else {
        MountKind::New
    }
}

/// Whether `mount` is a bind mount ([`MountKind::Bind`]): `--mount` without a
/// `type`, or of type `bind`, which sets `MS_BIND`, and is not a remount.
pub(super) fn is_bind_mount(mount: &Mount) -> bool {
    matches!(mount_kind(mount), MountKind::Bind { .. })
}

fn canonical_mount_target(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(mut canonical) = fs::canonicalize(ancestor)
            && let Ok(suffix) = path.strip_prefix(ancestor)
        {
            if !suffix.as_os_str().is_empty() {
                canonical.push(suffix);
            }
            return canonical;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
pub(super) fn mount_target_is_shadowed(target: &Path, overriding_target: &Path) -> bool {
    canonical_mount_target(target).starts_with(canonical_mount_target(overriding_target))
}

/// The overflow group ID of the guest's machine (`kernel/overflowgid`), which
/// the frozen group database must name. It does not depend on the run's
/// configuration.
fn overflow_gid() -> String {
    detcore::machine::MachineDescription::default()
        .limits
        .overflow_gid
        .to_string()
}

/// The frozen guest group database: the host's contents, with a synthetic
/// overflow group (`nobody:x:<overflow gid>`) appended when the host lacks
/// one. Serving these bytes at `/etc/group` for the whole run keeps guest
/// group-name resolution stable across otherwise-identical runs. Native exec
/// reads it this way; container setup takes a [`GroupSnapshot`].
#[cfg(feature = "native-exec")]
fn frozen_group_contents() -> Result<Vec<u8>, Error> {
    Ok(frozen_group_from(fs::read_to_string(GROUP_FILE).context(
        "Failed to read the host group database for the guest",
    )?))
}

/// [`frozen_group_contents`] of a host group database read elsewhere.
fn frozen_group_from(mut contents: String) -> Vec<u8> {
    let overflow_gid = overflow_gid();
    let has_overflow_group = contents.lines().any(|line| {
        line.split(':')
            .nth(2)
            .is_some_and(|gid| gid == overflow_gid)
    });
    if !has_overflow_group {
        if !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str("nobody:x:");
        contents.push_str(&overflow_gid);
        contents.push_str(":\n");
    }

    contents.into_bytes()
}

/// Write one frozen file into the staged `/etc`, with the mode the frozen
/// file binds used (0644: what the host files carry).
fn write_frozen_etc_file(stage: &Path, guest_path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let path = stage.join(guest_path.file_name().unwrap_or_default());
    let mut file = File::create(&path).with_context(|| {
        format!(
            "Failed to create the frozen guest file for {}",
            guest_path.display()
        )
    })?;
    file.write_all(bytes).with_context(|| {
        format!(
            "Failed to populate the frozen guest file for {}",
            guest_path.display()
        )
    })?;
    file.set_permissions(fs::Permissions::from_mode(0o644))
        .with_context(|| {
            format!(
                "Failed to set permissions on the frozen guest file for {}",
                guest_path.display()
            )
        })?;
    Ok(())
}

/// Refuse, by name, a host on which the guest's `/etc` cannot be the staged
/// mirror [`frozen_etc_stage`] builds. Falling back to binding frozen
/// files over the host's own dentries would silently restore the
/// host-rename detachment staging exists to remove
/// (https://github.com/rrnewton/hermit/issues/4799), so there is no fallback.
fn require_guest_etc_stage(etc: &Path) -> Result<(), Error> {
    if !etc.is_dir() {
        anyhow::bail!(Error::new(PolicyRefusal).context(
            "refusing the staged guest /etc: this host has no /etc directory to freeze \
             identity files into (https://github.com/rrnewton/hermit/issues/4799)"
        ));
    }
    Ok(())
}

/// Stage a mirror of the host `etc` directory at `stage`, appending the
/// backend bind mounts that fill it to `mounts`. Each entry is bound as
/// one unit, except along paths that hold host submounts, which are
/// mirrored entry by entry (a bind of a tree holding locked submounts
/// fails `EINVAL` in a user namespace). Symbolic links are recreated as
/// links. Entries named in `skip` (the frozen files, already staged as
/// regular files) get no mirror entry. Entry order is sorted, so the
/// staged entry set -- and the mount plan -- is a deterministic function
/// of the host directory at setup: a host entry created mid-run does not
/// appear, which is the setup snapshot the frozen files already are.
/// Staging failures refuse by name: this mirror is the only `/etc` the
/// guest may be given, and there is no fallback to host dentries.
fn mirror_etc_stage(
    etc: &Path,
    stage: &Path,
    mount_stage: &Path,
    skip: &[&std::ffi::OsStr],
    mounts: &mut Vec<PlannedMount>,
) -> Result<(), Error> {
    use std::os::unix::ffi::OsStringExt;
    let mountpoints: std::collections::BTreeSet<PathBuf> = mount_rows()
        .context("Failed to read the host mount table for the staged guest /etc")?
        .into_iter()
        .map(|row| {
            detcore_model::container_mounts::unescape_mountinfo_path(&row.mountpoint)
                .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
                .ok_or_else(|| {
                    Error::new(PolicyRefusal).context(
                        "refusing the staged guest /etc: a host mountpoint in mountinfo \
                         is malformed, so the staged /etc mirror cannot be proven complete \
                         (https://github.com/rrnewton/hermit/issues/4799)",
                    )
                })
        })
        .collect::<Result<_, _>>()?;
    mirror_etc_dir(etc, stage, mount_stage, &mountpoints, skip, mounts)
}

/// Whether any host mountpoint lies strictly below `path`.
fn etc_has_submount(path: &Path, mountpoints: &std::collections::BTreeSet<PathBuf>) -> bool {
    mountpoints
        .iter()
        .any(|mountpoint| mountpoint != path && mountpoint.starts_with(path))
}

/// One directory of [`mirror_etc_stage`]: `stage` already exists with the
/// host directory's mode. `skip` applies at every level (the frozen names
/// occur only at the top, where the upper serves them).
fn mirror_etc_dir(
    host: &Path,
    stage: &Path,
    mount_stage: &Path,
    mountpoints: &std::collections::BTreeSet<PathBuf>,
    skip: &[&std::ffi::OsStr],
    mounts: &mut Vec<PlannedMount>,
) -> Result<(), Error> {
    let refuse = |path: &Path, what: &str| {
        Error::new(PolicyRefusal).context(format!(
            "refusing the staged guest /etc: cannot stage host /etc entry {} ({what}); \
             the staged mirror is the only /etc the guest may be given \
             (https://github.com/rrnewton/hermit/issues/4799)",
            path.display()
        ))
    };
    let mut entries: Vec<_> = fs::read_dir(host)
        .map_err(|_| refuse(host, "the directory cannot be listed"))?
        .collect::<Result<_, _>>()
        .map_err(|_| refuse(host, "a directory entry cannot be read"))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        if skip.contains(&name.as_os_str()) {
            continue;
        }
        let source = entry.path();
        let target = stage.join(&name);
        let mount_target = mount_stage.join(&name);
        // The link itself decides: a dangling symbolic link mirrors as one,
        // so metadata (which follows links) is read only for directories.
        let file_type = entry
            .file_type()
            .map_err(|_| refuse(&source, "its type cannot be read"))?;
        if file_type.is_symlink() {
            let link = fs::read_link(&source).map_err(|_| refuse(&source, "a symbolic link"))?;
            std::os::unix::fs::symlink(&link, &target)
                .map_err(|_| refuse(&source, "its symbolic link cannot be recreated"))?;
        } else if file_type.is_dir() {
            let metadata = entry
                .metadata()
                .map_err(|_| refuse(&source, "its metadata cannot be read"))?;
            fs::create_dir(&target).map_err(|_| refuse(&source, "its mirror directory"))?;
            if etc_has_submount(&source, mountpoints) {
                // Fill before chmod: a read-only host mode (0555) must not
                // refuse staging its own contents.
                mirror_etc_dir(&source, &target, &mount_target, mountpoints, &[], mounts)?;
                fs::set_permissions(
                    &target,
                    fs::Permissions::from_mode(metadata.mode() & 0o7777),
                )
                .map_err(|_| refuse(&source, "its mirror directory mode"))?;
            } else {
                // Writable, like the host view it mirrors: the guest's
                // writes meet the host file's own permissions, as today.
                // Optional: an entry that vanishes after this listing is
                // simply absent from the setup snapshot.
                mounts.push(PlannedMount::backend(
                    Mount::bind(&source, &mount_target).optional(),
                ));
            }
        } else if file_type.is_file()
            || file_type.is_fifo()
            || file_type.is_char_device()
            || file_type.is_block_device()
            || file_type.is_socket()
        {
            File::create(&target).map_err(|_| refuse(&source, "its mirror file"))?;
            mounts.push(PlannedMount::backend(
                Mount::bind(&source, &mount_target).optional(),
            ));
        } else {
            return Err(refuse(
                &source,
                "it is not a regular file, directory or symbolic link",
            ));
        }
    }
    Ok(())
}

/// The guest's `etc` as private mounts no host rename can detach: a staged
/// mirror of the host directory (backend binds, hidden from the guest's
/// mount table) bound recursively over `etc`, with Hermit's frozen
/// identity files staged as regular files in the mirror and then each
/// bind-mounted read-only over its guest path, as the frozen binds were
/// read-only before. `None` when there is nothing to freeze. Returns the
/// mounts in install order, the stage to keep alive, and the mountinfo
/// provenance of the cover bind and each frozen bind. Each frozen input
/// pairs its bytes with the deterministic mountinfo root its bind shows.
///
/// Why not bind each frozen file over its host path directly, as before:
/// the host's package manager replaces `/etc/ld.so.cache` many times an
/// hour (ldconfig writes a new file and renames it over the old one), and
/// Linux answers a rename over a mountpoint by detaching the mounts on
/// that dentry in every namespace (`detach_mounts` from `vfs_rename`). A
/// frozen file bound over the host's dentry therefore vanishes mid-run and
/// later opens read the host's new file
/// (https://github.com/rrnewton/hermit/issues/4799; a replacement during
/// setup was already caught and retried, but no setup check can cover the
/// run itself).
///
/// Why the staged mirror instead of serving the host directory itself:
/// measured in a private namespace on this kernel class, a bind of a tree
/// holding locked submounts fails `EINVAL`, an overlay will not clone such
/// a lower ("failed to clone lowerpath"), and the locked mounts cannot be
/// unmounted either -- and production hosts carry them inside `/etc` (a
/// tmpfs cert bundle, configuration-injection binds). The mirror's binds
/// are Hermit's own, never locked, so the recursive cover bind copies
/// them cleanly while every guest-visible mountpoint dentry belongs to
/// the private stage, never to the host filesystem: the cover's
/// mountpoint is the `/etc` directory, which no package manager renames
/// over, and the frozen binds sit inside it. The rebinds keep the frozen
/// files read-only to the guest exactly as the direct binds did; the
/// entry set is the setup snapshot, so a host entry created mid-run does
/// not appear.
/// What [`frozen_etc_stage`] builds: the mounts in install order, the
/// stage to keep alive, and the mountinfo provenance of its binds.
struct FrozenEtcStage {
    mounts: Vec<PlannedMount>,
    stage: EtcStage,
    roots: Vec<MountInfoRootSource>,
}

/// What the staged `/etc` serves at one frozen path, `/etc/group` or
/// `/etc/ld.so.cache` ([`frozen_etc_stage`]).
#[derive(Clone, Copy, Debug)]
enum FrozenEntry<'a> {
    /// Nothing to freeze, and no snapshot held for the path: the stage
    /// mirrors the host's entry, if it has one at setup, as it does any other.
    Mirrored,
    /// These bytes, staged as a file of Hermit's and bound read-only over the
    /// stage's entry, with the mountinfo root the bind reports.
    Bytes(&'a [u8], &'a [u8]),
    /// A held snapshot of a host without the file: the stage has no entry at
    /// the path, and a host entry created after the snapshot is not mirrored.
    Absent,
}

impl<'a> FrozenEntry<'a> {
    /// The entry for a snapshot's `bytes` (`None` for a host without the
    /// file), served with mountinfo root `root`. A snapshot both runs of a
    /// verification hold (`held`) keeps its absence; one setup takes for its
    /// own run with nothing to freeze mirrors the host's entry, as before
    /// snapshots were held.
    fn of(bytes: Option<&'a [u8]>, root: &'a [u8], held: bool) -> Self {
        match (bytes, held) {
            (Some(bytes), _) => FrozenEntry::Bytes(bytes, root),
            (None, true) => FrozenEntry::Absent,
            (None, false) => FrozenEntry::Mirrored,
        }
    }

    /// Whether the path needs the private stage: a held absence does as much
    /// as frozen bytes do, since only the stage can keep the host's entry out.
    fn staged(self) -> bool {
        match self {
            FrozenEntry::Mirrored => false,
            FrozenEntry::Bytes(..) | FrozenEntry::Absent => true,
        }
    }
}

fn frozen_etc_stage(
    etc: &Path,
    group: FrozenEntry<'_>,
    cache: FrozenEntry<'_>,
    users: StageUsers,
) -> Result<Option<FrozenEtcStage>, Error> {
    frozen_etc_stage_in(&tempfile::env::temp_dir(), etc, group, cache, users)
}

/// [`frozen_etc_stage`], creating its private temp directory in `temp`,
/// for a run whose stage `users` can use.
fn frozen_etc_stage_in(
    temp: &Path,
    etc: &Path,
    group: FrozenEntry<'_>,
    cache: FrozenEntry<'_>,
    users: StageUsers,
) -> Result<Option<FrozenEtcStage>, Error> {
    stage_with_identity_check(temp, etc, group, cache, users, |_| {})
}

/// The test can switch the public wrapper after its last name check,
/// before the same provenance lookups used by a normal launch.
fn stage_with_identity_check(
    temp: &Path,
    etc: &Path,
    group: FrozenEntry<'_>,
    cache: FrozenEntry<'_>,
    users: StageUsers,
    after_check: impl FnOnce(&Path),
) -> Result<Option<FrozenEtcStage>, Error> {
    if !group.staged() && !cache.staged() {
        return Ok(None);
    }
    require_guest_etc_stage(etc)?;
    remove_abandoned_etc_stages(temp);
    let prefix = match users {
        StageUsers::HermitAndInit => ETC_STAGE_PREFIX,
        StageUsers::HermitAndExecdGuest => ETC_STAGE_UNSWEPT_PREFIX,
    };
    let (dir, lock) = locked_etc_stage_dir(temp, prefix)?;
    // The guard owns the stage from here on, so every return below -- an
    // error after a read-only mode is applied included -- removes the stage
    // through its Drop. The frozen files are recorded once they are staged.
    let mut guard = EtcStage {
        stage: dir.path().join("etc"),
        _dir: dir,
        _frozen: Vec::new(),
        _lock: lock,
    };
    // Build through the locked wrapper. Only the child's mount plan uses
    // the ordinary path, checked again after staging.
    let stage = guard.pinned_root();
    // The staged root keeps the host `/etc` mode, so the guest's `/etc`
    // directory stats as the host's does rather than as a temp directory.
    // Applied only once the stage is filled, below: a read-only host mode
    // must not refuse staging its own contents.
    let etc_mode = fs::metadata(etc)
        .context("Failed to inspect the host /etc directory for the staged guest /etc")?
        .mode()
        & 0o7777;
    let mut frozen = Vec::new();
    let mut skip: Vec<&std::ffi::OsStr> = Vec::new();
    for (name, entry) in [("group", group), ("ld.so.cache", cache)] {
        match entry {
            FrozenEntry::Mirrored => {}
            FrozenEntry::Bytes(bytes, root) => {
                let guest = etc.join(name);
                write_frozen_etc_file(&stage, &guest, bytes)?;
                frozen.push((name, guest, root));
                skip.push(std::ffi::OsStr::new(name));
            }
            FrozenEntry::Absent => skip.push(std::ffi::OsStr::new(name)),
        }
    }
    let mut mounts = Vec::new();
    mirror_etc_stage(etc, &stage, &guard.stage, &skip, &mut mounts)?;
    fs::set_permissions(&stage, fs::Permissions::from_mode(etc_mode))
        .context("Failed to set permissions on the staged guest /etc")?;
    if !names_open_directory(guard._dir.path(), &guard._lock) {
        anyhow::bail!("The staged guest /etc changed during setup");
    }
    after_check(guard._dir.path());
    mounts.push(PlannedMount::hermit(
        Mount::bind(&guard.stage, etc).rprivate(),
    ));
    // Pin what we built. If the child binds a replacement at the public
    // name, resolve must compare that target with the original object.
    let mut roots = Vec::with_capacity(frozen.len() + 1);
    roots.push(MountInfoRootSource::new(
        &stage,
        etc,
        DETERMINISTIC_ETC_ROOT,
    )?);
    for (name, guest, root) in frozen {
        roots.push(MountInfoRootSource::new(&stage.join(name), &guest, root)?);
        let file = guard.file(&guest);
        mounts.push(PlannedMount::hermit(Mount::bind(&file, &guest).readonly()));
        guard._frozen.push(file);
    }
    Ok(Some(FrozenEtcStage {
        mounts,
        stage: guard,
        roots,
    }))
}

/// The bytes of the host's `/etc/ld.so.cache` at one moment, or `None` when
/// the host has none: what the guest's staged `/etc` serves at that path.
///
/// A package manager replaces the host's cache many times an hour. Two runs of
/// one verification that each read it can see different caches -- the
/// loader's `fstat` of it then differs, and the comparison reports a
/// divergence no host-input check names
/// (https://github.com/rrnewton/hermit/issues/4693) -- so the caller of both
/// runs takes one snapshot and gives it to each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LdSoCacheSnapshot(Option<std::sync::Arc<CapturedLdSoCache>>);

#[derive(Debug, PartialEq, Eq)]
struct CapturedLdSoCache {
    bytes: Vec<u8>,
    origin: Option<HostFileIdentity>,
}

impl LdSoCacheSnapshot {
    /// The host's cache now.
    pub(super) fn of_host() -> Result<Self, Error> {
        Self::of_path(Path::new(LD_SO_CACHE))
    }

    fn of_path(path: &Path) -> Result<Self, Error> {
        match File::open(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self(None)),
            opened => Self::capture(
                opened.context("Failed to open the host dynamic-linker cache")?,
                |file, bytes| {
                    file.read_to_end(bytes)
                        .context("Failed to read the host dynamic-linker cache")?;
                    Ok(())
                },
            ),
        }
    }

    fn capture(
        file: File,
        read: impl FnOnce(&mut File, &mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Self, Error> {
        let (bytes, origin) = capture_unchanged(file, "dynamic-linker cache", read)?;
        Ok(Self::from_captured(bytes, origin))
    }

    /// Bytes with a known captured origin, including the authenticated sealed
    /// descriptor supplied by `hermit verify-inputs`. A sealed holder's identity
    /// is stable for its children, not across independently created holders;
    /// it does not claim to be the current host pathname's identity.
    pub(super) fn from_captured(bytes: Vec<u8>, origin: HostFileIdentity) -> Self {
        Self(Some(std::sync::Arc::new(CapturedLdSoCache {
            bytes,
            origin: Some(origin),
        })))
    }

    /// Synthetic test bytes have no host-file provenance to invent.
    #[cfg(test)]
    pub(super) fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(Some(std::sync::Arc::new(CapturedLdSoCache {
            bytes,
            origin: None,
        })))
    }
}

/// Reads `file` whole with `read`, proving that the host's `what` did not
/// change while it was read: the same identity and change time before and
/// after, and as many bytes read as its size. A change is typed like a
/// detached frozen bind (`hermit::SetupDetached`): setup may retry with a
/// fresh capture, since the guest has not started. Returns the bytes and the
/// identity of the file they came from.
fn capture_unchanged(
    mut file: File,
    what: &str,
    read: impl FnOnce(&mut File, &mut Vec<u8>) -> Result<(), Error>,
) -> Result<(Vec<u8>, HostFileIdentity), Error> {
    let before = nix::sys::stat::fstat(&file)?;
    let mut bytes = Vec::new();
    read(&mut file, &mut bytes)?;
    let after = nix::sys::stat::fstat(&file)?;
    let origin = HostFileIdentity::from_stat(&before);
    if !(origin == HostFileIdentity::from_stat(&after)
        && (before.st_ctime, before.st_ctime_nsec) == (after.st_ctime, after.st_ctime_nsec)
        && u64::try_from(origin.size).ok() == Some(bytes.len() as u64))
    {
        anyhow::bail!(
            Error::new(hermit::SetupDetached)
                .context(format!("the host {what} changed while it was captured"))
        );
    }
    Ok((bytes, origin))
}

/// The frozen guest group database ([`frozen_group_contents`]) of the host's
/// `/etc/group` at one moment, or `None` when the host has none: what the
/// guest's staged `/etc` serves at that path.
///
/// As for [`LdSoCacheSnapshot`]: the host replaces its group file whenever a
/// group or user is added, and two runs of one verification that each read it
/// can see different files. The guest's reads of `/etc/group` then differ, and
/// the comparison reports a divergence no host-input check names. So the
/// caller of both runs takes one snapshot and gives it to each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GroupSnapshot(Option<std::sync::Arc<Vec<u8>>>);

impl GroupSnapshot {
    /// The host's group database now, on a host with `layout`.
    pub(super) fn of_host(layout: HostLayout) -> Result<Self, Error> {
        if !layout.group_file {
            tracing::info!(
                "[hermit] this host has no {GROUP_FILE}, so the guest has none either: there is \
                 no group database to freeze"
            );
            return Ok(Self(None));
        }
        Self::of_path(Path::new(GROUP_FILE))
    }

    fn of_path(path: &Path) -> Result<Self, Error> {
        let file =
            File::open(path).context("Failed to read the host group database for the guest")?;
        let (bytes, _) = capture_unchanged(file, "group database", |file, bytes| {
            file.read_to_end(bytes)
                .context("Failed to read the host group database for the guest")?;
            Ok(())
        })?;
        Self::from_host_bytes(bytes)
    }

    /// The frozen database of host group-file bytes captured elsewhere: the
    /// object the holder of `hermit verify-inputs` sealed.
    pub(super) fn from_host_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let contents = String::from_utf8(bytes)
            .context("Failed to read the host group database for the guest")?;
        Ok(Self(Some(std::sync::Arc::new(frozen_group_from(contents)))))
    }

    /// The bytes the guest's `/etc/group` serves, or `None` for none.
    fn frozen(&self) -> Option<&[u8]> {
        self.0.as_deref().map(Vec::as_slice)
    }
}

/// Deterministic identity-resolution mounts shared by `run`, `record`, and
/// `replay`: the guest's `/etc` as a staged mirror holding the frozen
/// `/etc/group` and `/etc/ld.so.cache` ([`frozen_etc_stage`]), and an
/// empty directory over the host nscd cache. These keep guest NSS lookups
/// from reaching nondeterministic host
/// state (the nscd cache and the systemd-userdb socket), so record/replay
/// reproduce the same group/user resolution that `run` mode already enforces.
/// Returns the mounts plus a guard that must outlive container setup.
///
/// `ld_so_cache`: the snapshot both runs of a verification share, or `None`
/// to take the host's cache now.
pub(super) fn identity_hardening_mounts(
    ld_so_cache: Option<&LdSoCacheSnapshot>,
) -> Result<(Vec<PlannedMount>, IdentityGuard), Error> {
    identity_hardening_mounts_on(
        HostLayout::of_host(),
        ld_so_cache,
        None,
        StageUsers::HermitAndInit,
    )
}

/// The parts of the usual Linux layout that Hermit mounts over, and whether
/// this host has them. Android has no `/tmp` (nor `/run` or `/var`), and its
/// C library keeps no `/etc/group`, so a mount onto either fails with ENOENT
/// at container setup, before the guest starts. Where the host has no such
/// path the guest gets none either: there is nothing to freeze or hide.
#[derive(Clone, Copy, Debug)]
pub(super) struct HostLayout {
    /// `/tmp` is a directory, which Hermit's private `/tmp` goes over.
    pub(super) tmp: bool,
    /// `/etc/group` exists, which the frozen group database goes over.
    pub(super) group_file: bool,
}

impl HostLayout {
    pub(super) fn of_host() -> Self {
        Self {
            tmp: Path::new("/tmp").is_dir(),
            group_file: Path::new(GROUP_FILE).exists(),
        }
    }
}

/// Identify the physical frozen cache for a snapshot with a known origin.
fn frozen_cache_origin(
    stage: Option<&EtcStage>,
    snapshot: &LdSoCacheSnapshot,
) -> Result<Option<HostInputSnapshot>, Error> {
    Ok(match (stage, snapshot.0.as_ref()) {
        (Some(stage), Some(captured)) if captured.origin.is_some() => Some(HostInputSnapshot {
            physical: HostFileIdentity::from_stat(&nix::sys::stat::fstat(
                &File::open(stage.pinned_root().join("ld.so.cache"))
                    .context("Failed to open the frozen guest dynamic-linker cache")?,
            )?),
            origin: captured.origin.unwrap(),
            content: detcore::Digest::new(&captured.bytes).to_string(),
        }),
        _ => None,
    })
}

/// [`identity_hardening_mounts`] on a host with `layout`, for a run whose
/// staged `/etc` `users` can use.
///
/// `group`: the group-database snapshot both runs of a verification share, or
/// `None` to take the host's database now.
pub(super) fn identity_hardening_mounts_on(
    layout: HostLayout,
    ld_so_cache: Option<&LdSoCacheSnapshot>,
    group: Option<&GroupSnapshot>,
    users: StageUsers,
) -> Result<(Vec<PlannedMount>, IdentityGuard), Error> {
    let mut mountinfo_roots = Vec::new();
    let mut mounts = Vec::new();
    // A held snapshot (both runs of a verification share it) keeps a file
    // the host lacked at capture absent; one taken here, for this run alone,
    // has nothing more to hold than the setup's own listing of the host's /etc.
    let group_held = group.is_some();
    let group = match group {
        Some(snapshot) => snapshot.clone(),
        None => GroupSnapshot::of_host(layout)?,
    };
    let cache_held = ld_so_cache.is_some();
    let snapshot = match ld_so_cache {
        Some(snapshot) => snapshot.clone(),
        None => LdSoCacheSnapshot::of_host()?,
    };
    let etc_stage = match frozen_etc_stage(
        Path::new(GUEST_ETC),
        FrozenEntry::of(group.frozen(), DETERMINISTIC_GROUP_ROOT, group_held),
        FrozenEntry::of(
            snapshot
                .0
                .as_deref()
                .map(|captured| captured.bytes.as_slice()),
            DETERMINISTIC_LD_SO_CACHE_ROOT,
            cache_held,
        ),
        users,
    )? {
        Some(FrozenEtcStage {
            mounts: etc_mounts,
            stage,
            roots,
        }) => {
            mounts.extend(etc_mounts);
            mountinfo_roots.extend(roots);
            Some(stage)
        }
        None => None,
    };
    let ld_so_cache_origin = frozen_cache_origin(etc_stage.as_ref(), &snapshot)?;

    // Host nscd cache readiness is external state and can differ between runs.
    let nscd_dir = if Path::new(NSCD_DIR).is_dir() {
        let directory =
            tempfile::TempDir::new().context("Failed to create the empty guest nscd directory")?;
        // Preserve Linux pathname resolution: on distributions where
        // /var/run is a symlink to /run, mounting the hardening directory at
        // the resolved target keeps it reachable even if a user later mounts
        // an unrelated /var tree.
        let target = canonical_mount_target(Path::new(NSCD_DIR));
        mountinfo_roots.push(MountInfoRootSource::new(
            directory.path(),
            &target,
            DETERMINISTIC_NSCD_ROOT,
        )?);
        mounts.push(PlannedMount::hermit(
            Mount::bind(directory.path(), target).readonly(),
        ));
        Some(directory)
    } else {
        None
    };

    // The container's own `/proc` (`default_container`) and the mounts above.
    Ok((
        mounts,
        IdentityGuard {
            _etc_stage: etc_stage,
            ld_so_cache_origin,
            _nscd_dir: nscd_dir,
            mountinfo_roots,
            user_mount_targets: Vec::new(),
            user_binds: Vec::new(),
            user_tmpfs_targets: Vec::new(),
            host_rows: Vec::new(),
            plan: MountPlan::Unrecorded,
            directory_placeholder: None,
        },
    ))
}

fn cpu_ids(affinity: &CpuSet) -> Vec<usize> {
    (0..CpuSet::count())
        .filter(|cpu| affinity.is_set(*cpu).unwrap_or(false))
        .collect()
}

/// Pin the container to the CPU [`super::pinned_cpu::choose_for_run`] chooses
/// and reserves, when `pin_threads`. `cpu_profile_source` is the CPU a
/// `--cpu-profile host-no-rdrand` run verified CPUID faulting on
/// (`Config::cpu_profile_source`): its launch guard pins the tracer there, so
/// that CPU is the one chosen and reserved, not another the run never uses.
pub(super) fn apply_affinity(
    container: &mut Container,
    pin_threads: bool,
    cpu_profile_source: Option<usize>,
) -> Result<(), Error> {
    if pin_threads {
        let affinity = sched_getaffinity(Pid::from_raw(0))
            .expect("failed to query the tracer's allowed CPU affinity mask");
        let mut allowed = cpu_ids(&affinity);
        if let Some(source) = cpu_profile_source.filter(|cpu| allowed.contains(cpu)) {
            allowed = vec![source];
        }
        let choice = super::pinned_cpu::place(&allowed)
            .map_err(|refusal| Error::new(PolicyRefusal).context(refusal.0))?
            .expect("the tracer's allowed CPU affinity mask is empty");
        tracing::info!(
            "Pinning tracer and guest threads to core {} ({choice})",
            choice.cpu
        );
        container.affinity(choice.cpu);
    }
    Ok(())
}

/// The mountpoints of this process's `autofs` mounts
/// ([`detcore_model::container_mounts::autofs_mountpoints`] over one read
/// of `/proc/thread-self/mountinfo`). Read host-side before the clone, it
/// names the autofs mounts the container's copied tree will contain.
/// Fails closed: an unreadable or malformed mount table is an error, not
/// an empty list, so a host whose autofs mounts Hermit cannot identify
/// refuses the launch instead of silently keeping their EPERM behavior.
pub(super) fn host_autofs_mountpoints() -> Result<Vec<PathBuf>, Error> {
    let rows = host_mount_rows()?;
    detcore_model::container_mounts::autofs_mountpoints(&rows)
        .ok_or_else(|| anyhow!("an autofs mountpoint in the host mount table is malformed"))
}

/// This process's mount table, one read of `/proc/thread-self/mountinfo`,
/// whose rows the container's namespace copies at its clone. Fails closed on
/// an unreadable or malformed table.
pub(super) fn host_mount_rows()
-> Result<Vec<detcore_model::container_mounts::ContainerMount>, Error> {
    let contents = fs::read("/proc/thread-self/mountinfo")
        .context("Failed to read the host mount table to find its autofs mounts")?;
    detcore_model::container_mounts::parse_container_mounts(&contents)
        .ok_or_else(|| anyhow!("the host mount table has a malformed row"))
}

pub fn default_container(pin_threads: bool) -> Result<Container, Error> {
    let mut container = namespace_container(pin_threads, None, false)?;
    container.mount(container_proc_mount());
    Ok(container)
}

/// [`default_container`] without its `/proc`: the namespaces and the private
/// `/`, for a container given a mount plan, `/proc` first, which its setup
/// installs and its init records (`IdentityGuard::set_plan`).
/// `real_root_no_userns` is `--real-root-no-userns`: the caller has proved
/// the starter is real root, so the container creates no user namespace
/// (no `map_root()`, whose uid/gid maps are what imply one) and its
/// `/proc` mount happens in the initial user namespace. The PID, IPC, UTS
/// and mount namespaces are created either way.
pub(super) fn namespace_container(
    pin_threads: bool,
    cpu_profile_source: Option<usize>,
    real_root_no_userns: bool,
) -> Result<Container, Error> {
    let mut container = Container::new();
    container.unshare(GUEST_NAMESPACES);
    if !real_root_no_userns {
        container.map_root();
    }
    container
        .hostname("hermetic-container.local")
        .domainname("local")
        // A mount namespace created inside a user namespace starts as a slave
        // of the host's, so host mounts and unmounts would keep changing the
        // guest's mount table during a run. Cut that propagation first.
        .mount(Mount::new("/").rprivate());
    // Since Linux 6.19 (commit 922a6f34c175), autofs refuses a lookup from
    // a mount namespace that does not own the autofs mount when the mount
    // is strictly private, returning EPERM where native returns ENOENT or
    // automounts (fs/autofs/root.c, autofs_d_automount). Making just the
    // autofs mounts unbindable after the recursive-private remount keeps
    // the propagation cut (unbindable mounts receive nothing) while
    // letting lookups reach the daemon, so missing names answer ENOENT.
    // Keys the launcher pre-triggered are already mounted in the copied
    // tree; other real keys mount only in the host's namespace and the
    // lookup loops to ELOOP, which Detcore explains once
    // (DetConfig::notice_autofs_eloop).
    for mountpoint in host_autofs_mountpoints()? {
        container.mount(Mount::new(mountpoint).flags(MountFlags::MS_UNBINDABLE));
    }

    apply_affinity(&mut container, pin_threads, cpu_profile_source)?;
    Ok(container)
}

/// The namespaces a guest's container makes besides the user, mount and UTS
/// ones its setup adds (and the network one of `--network local`): its own
/// PID namespace, and its own IPC namespace, empty, so that the guest shares
/// System V IPC objects and POSIX message queues with neither the host nor
/// another run. Every run of a program gets the same PIDs and random bytes,
/// so a program that keys or names such objects after them chooses the same
/// keys and names in every run. Detcore refuses the System V and `mq_*`
/// calls (`is_unsupported_async_ipc_syscall`), but a guest still reaches the
/// namespace's message queues through its mqueue filesystem
/// ([`private_mqueue`]), and a `--namespace-only` guest reaches all of it.
pub(super) const GUEST_NAMESPACES: Namespace = Namespace::PID.union(Namespace::IPC);

/// The container's own `/proc`, a new procfs of its PID namespace.
pub(super) fn container_proc_mount() -> Mount {
    Mount::proc().allow_readonly_fallback()
}

/// Where glibc's `shm_open` and `sem_open` keep POSIX shared memory objects
/// and named semaphores.
pub(super) const GUEST_DEV_SHM: &str = "/dev/shm";

/// The guest's private `/dev/shm`, a fresh tmpfs over the host's, so that no
/// two runs, and no run and the host, share POSIX shared memory objects or
/// semaphores. Every run of a program gets the same PIDs and random bytes, so
/// a program that names such objects after them chooses the same names in
/// every run, and concurrent runs on the host's `/dev/shm` open, truncate and
/// unlink each other's. It is mounted as Linux distributions mount
/// `/dev/shm`: `nosuid`, `nodev` and `strictatime`, with tmpfs's default mode
/// (1777) and size (half the host's RAM). It is not `noexec`, as theirs is
/// not: SaBRe stages a program there.
///
/// A plan installs it after every mount whose source is a host path, so that a
/// source below the host's `/dev/shm` (or a `$TMPDIR` there, which holds the
/// private `/tmp`) is still the host's, and before the mounts below
/// `/dev/shm` ([`is_below_dev_shm`]), which go into it.
///
/// `None` where one of the caller's mounts at `covering` covers `/dev/shm` (a
/// mount at `/dev/shm` or `/dev`, which replaces it, or at `/`, which the root
/// check refuses before launch; `--bind /dev/shm` keeps the host's), or where
/// the host has no `/dev/shm` to cover.
pub(super) fn private_dev_shm<'a>(covering: impl Iterator<Item = &'a Path>) -> Option<Mount> {
    let target = Path::new(GUEST_DEV_SHM);
    is_uncovered_directory(target, covering, Path::is_dir).then(|| {
        Mount::tmpfs(target)
            .source("tmpfs")
            .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV | MountFlags::MS_STRICTATIME)
    })
}

/// Whether the host has a directory at guest path `target` (by `is_dir`) for
/// a mount of Hermit's own to cover, and none of the caller's mounts at
/// `covering` covers it (a mount at `target` or at one of its ancestors,
/// which replaces it).
fn is_uncovered_directory<'a>(
    target: &Path,
    mut covering: impl Iterator<Item = &'a Path>,
    is_dir: impl Fn(&Path) -> bool,
) -> bool {
    let resolved = canonical_mount_target(target);
    is_dir(target) && !covering.any(|user| resolved.starts_with(canonical_mount_target(user)))
}

/// Where Linux distributions mount the mqueue filesystem, which lists the IPC
/// namespace's POSIX message queues as files.
pub(super) const GUEST_DEV_MQUEUE: &str = "/dev/mqueue";

/// The guest's own `/dev/mqueue`, a fresh mount of the mqueue filesystem of
/// its IPC namespace ([`GUEST_NAMESPACES`]) over the host's, which lists, and
/// lets a guest create, open and unlink, the host's queues: Detcore refuses
/// `mq_open`, but not an `open` of `/dev/mqueue/NAME` with `O_CREAT`, which
/// creates a queue. It is mounted as systemd mounts it (`nosuid`, `nodev`,
/// `noexec`), last in the plan: nothing is mounted into it and no mount's
/// source is in it.
///
/// `None` where one of the caller's mounts at `user_targets` covers
/// `/dev/mqueue` (a mount at `/dev/mqueue`, `/dev` or `/`; a bind of the
/// host's `/dev/mqueue` keeps the host's queues there), or where the host has
/// no `/dev/mqueue`. A caller's mount below `/dev/mqueue`, which the private
/// mount would cover, is refused ([`refuse_mount_below_private_mqueue`]).
pub(super) fn private_mqueue<'a>(
    user_targets: impl Iterator<Item = &'a Path> + Clone,
) -> Result<Option<Mount>, Error> {
    let target = Path::new(GUEST_DEV_MQUEUE);
    if !is_uncovered_directory(target, user_targets.clone(), Path::is_dir) {
        return Ok(None);
    }
    refuse_mount_below_private_mqueue(user_targets, Path::is_dir)?;
    Ok(Some(
        Mount::new(target)
            .source("mqueue")
            .fstype("mqueue")
            .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV | MountFlags::MS_NOEXEC),
    ))
}

/// Where a guest's pseudoterminals live.
pub(super) const GUEST_DEV_PTS: &str = "/dev/pts";

/// The guest's own `devpts`, a fresh instance over the host's, so the kernel
/// numbers the guest's pseudoterminals from 0 in the guest's own order of
/// opening them (dh-bfvljp). The host's instance instead hands out the
/// lowest index free on the whole host, and that index reaches the guest
/// through every channel at once: `TIOCGPTN` writes it into guest memory,
/// where glibc's `ptsname` formats `/dev/pts/N` from it, and the slave's
/// name, its `st_rdev`, its inode and its `/proc/self/fd` link all carry it,
/// so a program that prints its slave's name prints host state. Image mode
/// mounts the same fresh instance ([`image_container`]); `ptmxmode=0666`
/// makes the instance's own `pts/ptmx` usable, and a host `/dev/ptmx` node
/// allocates from the mount namespace's instance once one is mounted there,
/// as a `/dev/ptmx` symlink into `pts/` does by resolution.
///
/// An inherited controlling terminal keeps working through its descriptor
/// and `/dev/tty`, which this mount does not touch. Naming its slave does
/// not: `ttyname` on a host slave answers ENODEV, because that `/dev/pts/N`
/// is not in the guest's namespace. That is the kernel's own answer in this
/// namespace shape, measured natively, not a Hermit invention.
///
/// Mounted `nosuid` and `noexec`, last in the plan with the private
/// `/dev/mqueue`: every caller's mount installs first, so a source below
/// the host's `/dev/pts` still names the host's terminal, and nothing is
/// mounted into the fresh instance.
///
/// `None` where one of the caller's mounts at `user_targets` covers
/// `/dev/pts` (a mount at `/dev/pts`, `/dev` or `/`; a bind of the host's
/// `/dev/pts` keeps the host's terminals there), or where the host has no
/// `/dev/pts`. A caller's mount below `/dev/pts`, which the private mount
/// would cover, is refused ([`refuse_mount_below_private_devpts`]).
pub(super) fn private_devpts<'a>(
    user_targets: impl Iterator<Item = &'a Path> + Clone,
) -> Result<Option<Mount>, Error> {
    let target = Path::new(GUEST_DEV_PTS);
    if !is_uncovered_directory(target, user_targets.clone(), Path::is_dir) {
        return Ok(None);
    }
    refuse_mount_below_private_devpts(user_targets, Path::is_dir)?;
    Ok(Some(
        Mount::devpts(target)
            .data("newinstance,ptmxmode=0666")
            .flags(MountFlags::MS_NOSUID | MountFlags::MS_NOEXEC),
    ))
}

/// Refuse a mount at one of the caller's targets `user_targets` that the
/// guest's own `/dev/mqueue` ([`private_mqueue`]) would cover: one below
/// `/dev/mqueue`, where the host has that directory (by `is_dir`) and no
/// other of the caller's mounts covers it. `hermit run` checks this with the
/// other `--mount` targets before setup, ahead of the check that a target
/// exists on the host: a host's `/dev/mqueue` holds only the host's queues,
/// so a target below it is usually missing there, and that would hide why
/// the mount cannot be made.
pub(super) fn refuse_mount_below_private_mqueue<'a>(
    user_targets: impl Iterator<Item = &'a Path> + Clone,
    is_dir: impl Fn(&Path) -> bool,
) -> Result<(), Error> {
    refuse_mount_below_private(
        Path::new(GUEST_DEV_MQUEUE),
        "its own mqueue filesystem",
        user_targets,
        is_dir,
    )
}

/// [`refuse_mount_below_private_mqueue`] for the guest's own `/dev/pts`
/// ([`private_devpts`]), checked the same way and for the same reason: a
/// host's `/dev/pts` holds only the host's terminals.
pub(super) fn refuse_mount_below_private_devpts<'a>(
    user_targets: impl Iterator<Item = &'a Path> + Clone,
    is_dir: impl Fn(&Path) -> bool,
) -> Result<(), Error> {
    refuse_mount_below_private(
        Path::new(GUEST_DEV_PTS),
        "its own devpts instance",
        user_targets,
        is_dir,
    )
}

/// Refuse a caller's target below `target`, where Hermit mounts the guest's
/// private filesystem `description` names, unless another of the caller's
/// mounts already covers `target` or the host has no such directory.
fn refuse_mount_below_private<'a>(
    target: &Path,
    description: &str,
    user_targets: impl Iterator<Item = &'a Path> + Clone,
    is_dir: impl Fn(&Path) -> bool,
) -> Result<(), Error> {
    if !is_uncovered_directory(target, user_targets.clone(), is_dir) {
        return Ok(());
    }
    let resolved = canonical_mount_target(target);
    if let Some(below) = user_targets
        .into_iter()
        .find(|user| canonical_mount_target(user).starts_with(&resolved))
    {
        anyhow::bail!(
            "cannot mount at {}: the guest's {} is {}, which would cover it; mount at {} \
             itself to replace it",
            below.display(),
            target.display(),
            description,
            target.display()
        );
    }
    Ok(())
}

/// Whether guest path `path` is `/dev/shm` itself.
pub(super) fn is_dev_shm(path: &Path) -> bool {
    canonical_mount_target(path) == canonical_mount_target(Path::new(GUEST_DEV_SHM))
}

/// Whether a mount at guest path `target` goes into the private `/dev/shm`:
/// it is strictly below `/dev/shm`.
pub(super) fn is_below_dev_shm(target: &Path) -> bool {
    let dev_shm = canonical_mount_target(Path::new(GUEST_DEV_SHM));
    let resolved = canonical_mount_target(target);
    resolved.starts_with(&dev_shm) && resolved != dev_shm
}

/// Whether host path `path` is `/dev/shm` or below it.
pub(super) fn is_in_dev_shm(path: &Path) -> bool {
    canonical_mount_target(path).starts_with(canonical_mount_target(Path::new(GUEST_DEV_SHM)))
}

/// Refuse a bind into the private `/dev/shm` whose source is below host
/// directory `covered`, which an earlier mount of the plan covers, so that
/// the bind would find that mount's contents instead; `reason` says which.
pub(super) fn refuse_covered_bind_source(
    mount: &Mount,
    covered: &Path,
    reason: &str,
) -> Result<(), Error> {
    if let Some(source) = mount.get_source().filter(|_| is_bind_mount(mount))
        && canonical_mount_target(source).starts_with(canonical_mount_target(covered))
    {
        anyhow::bail!(
            "cannot bind {} from host {} to {} in the guest's private /dev/shm: {reason}",
            source.display(),
            covered.display(),
            mount.get_target().display()
        );
    }
    Ok(())
}

/// Refuse a bind into the private `/dev/shm` whose source is in the host's
/// `/dev/shm`: the private one covers that source before the bind is made,
/// so the bind would find the guest's own empty tmpfs instead.
pub(super) fn refuse_bind_from_host_dev_shm(mount: &Mount) -> Result<(), Error> {
    refuse_covered_bind_source(
        mount,
        Path::new(GUEST_DEV_SHM),
        "the private /dev/shm covers the host's before the bind is made; pass --bind /dev/shm \
         to keep the host's /dev/shm instead",
    )
}

/// The superblock options `options` of a row a fresh (not bind) mount of the
/// plan made, as the same mount by root shows them: without `uid=` or `gid=`.
/// The container's user namespace maps one ID to its root, so a filesystem
/// the plan mounts can be owned by no one else, and Linux prints a tmpfs's
/// owner as the initial user namespace sees it, omitting root
/// (`shmem_show_options`): a tmpfs the container's root mounts shows the host
/// IDs of the user who ran Hermit (`uid=1000,gid=1000`) where the same mount
/// by root shows none. The guest is root in its namespace and is told the
/// host IDs nowhere else.
fn superblock_options_as_root(options: &[u8]) -> Vec<u8> {
    options
        .split(|byte| *byte == b',')
        .filter(|option| !option.starts_with(b"uid=") && !option.starts_with(b"gid="))
        .collect::<Vec<_>>()
        .join(&b',')
}

/// A container whose root filesystem is a materialized OCI image
/// rootfs. This is the *filesystem half* of hermit-as-container-runtime: the
/// guest's file inputs come deterministically from the pinned image rather than
/// from the host filesystem.
///
/// Like the replay chroot path (`replay.rs`), mounts are applied at their
/// literal (pre-chroot) target paths and then `chroot(rootfs)` makes them
/// visible under the new root. We therefore mount the deterministic `/proc`
/// *into* `<rootfs>/proc` (pre-created by the materializer) before chrooting, so
/// the guest sees a `/proc` after entering the image root. The image already
/// carries its own `/etc/group`, loader, and libc — pinned by the image digest —
/// so the frozen-identity hardening mounts that `run` normally adds are
/// unnecessary here. The returned [`IdentityGuard`] still records an
/// automatically-created private `/tmp`; a user-supplied `--tmp` remains
/// unclaimed.
///
/// The CLI enables this for the ptrace and KVM backends. Other backends
/// have distinct launch/runtime-file requirements and must be qualified before
/// they can safely share this filesystem setup.
/// Backend/device and caller-bind choices for [`image_container`].
pub(super) struct ImageContainerOpts<'a> {
    pub bind_kvm: bool,
    /// Caller binds as (source, guest target, read-only).
    pub workdir_binds: &'a [(PathBuf, PathBuf, bool)],
    /// Caller `--mount`s, already retargeted to their pre-chroot paths
    /// inside the rootfs.
    pub mounts: &'a [Mount],
}

pub(super) fn image_container(
    rootfs: &Path,
    tmpfs: &Path,
    pin_threads: bool,
    cpu_profile_source: Option<usize>,
    private_tmp: bool,
    placeholder: bool,
    opts: ImageContainerOpts<'_>,
) -> Result<(Container, IdentityGuard), Error> {
    let mut container = Container::new();
    container
        .unshare(GUEST_NAMESPACES)
        .map_root()
        .hostname("hermetic-container.local")
        .domainname("local")
        // As in `default_container`: stop host mount propagation.
        .mount(Mount::new("/").rprivate());

    // The cache is a deterministic input, not a writable container layer. Bind
    // it onto itself and remount it read-only so a guest cannot poison later
    // runs or mutate run one underneath `--verify` run two. A fresh writable
    // /tmp is mounted separately for ordinary scratch files.
    //
    // Use Reverie's read-only bind rather than a hand-written
    // `MS_BIND | MS_REMOUNT | MS_RDONLY`. When the cache lives on a filesystem
    // mounted `nosuid`, `nodev` or `noexec` outside this user namespace, the
    // kernel locks those flags on the copied mount and refuses (EPERM) any
    // remount that omits them. Reverie restates the source's locked flags in
    // its read-only remount; the hand-written remount did not, so every image
    // run failed at spawn under such a cache.
    container.mount(Mount::bind(rootfs, rootfs).readonly());
    container.mount(Mount::bind(tmpfs, rootfs.join("tmp")).rshared());
    // Caller work directories (--bind HOST:GUEST with --image): bound after
    // the read-only root so the guest can read/write its test workdir while
    // the image itself stays immutable. Targets are guest-absolute paths.
    for (source, target, readonly) in opts.workdir_binds {
        let rel = target.strip_prefix("/").unwrap_or(target);
        let mount = Mount::bind(source, rootfs.join(rel));
        container.mount(if *readonly { mount.readonly() } else { mount });
    }
    // Caller --mounts (bind and tmpfs, targets already inside the
    // rootfs), in the caller's order so a later mount can layer over an
    // earlier one, after the read-only root, the private /tmp, and the
    // --bind work directories, and before Hermit's own /proc and /dev.
    for mount in opts.mounts {
        container.mount(mount.clone());
    }

    // Mount the deterministic /proc into the target root. The materializer
    // guarantees <rootfs>/proc exists, so we do not need `touch_target()` (which
    // defers dir creation to the pre-exec child on a tiny clone stack).
    let proc_target = rootfs.join("proc");
    container.mount(Mount::proc().allow_readonly_fallback().target(&proc_target));
    // No sysfs is mounted into the image root: a fresh sysfs would expose
    // host kernel state (DMI, block, NIC, CPU topology) on every path
    // Detcore does not render, and mounting one also fails without a new
    // network namespace. The guest therefore sees the image's empty /sys
    // until Detcore serves a rendered sysfs; that gap is deliberate.
    // Detcore's placeholder directory, where the backend needs one
    // (`placeholder`, `detcore::needs_directory_placeholder`), on the image's
    // own procfs (`DIRECTORY_PLACEHOLDER`), which the image's table leaves
    // out (`IdentityGuard::container_mount_table_of`).
    if placeholder {
        let path = Path::new(DIRECTORY_PLACEHOLDER);
        container.mount(directory_placeholder_mount(
            proc_target.join(path.strip_prefix("/proc").unwrap_or(path)),
        ));
    }

    // A minimal /dev. An OCI image layer ships no device nodes, so without this
    // the guest sees an empty /dev on a read-only root: `> /dev/null` fails with
    // EROFS and anything wanting a pty fails outright.
    //
    // Every node here is one whose contents a guest cannot use to observe the
    // host:
    //
    // * `null`, `zero` and `full` have kernel-defined, constant behaviour.
    // * `random` and `urandom` are bound only so that `open(2)` finds an inode.
    //   Detcore classifies these two by the path the guest opened
    //   (`FdType::Rng`, see `detcore/src/syscalls/files.rs`) and serves reads
    //   from its deterministic PRNG, so the host entropy pool is never read.
    //   Binding the host node therefore restores functionality without handing
    //   the guest host entropy -- but it does mean the determinism of these two
    //   rests on Detcore's path classification, not on the mount.
    //
    // Deliberately absent:
    //
    // * `/dev/tty` -- its contents *are* the caller's controlling terminal, so it
    //   is pure host coupling, and the guest's behaviour would depend on whether
    //   Hermit was invoked from a terminal or a pipe. Removing exactly that kind
    //   of environmental coupling is the point of image mode. Absent,
    //   `open("/dev/tty")` reports ENOENT instead of ENXIO; both mean "no
    //   controlling terminal".
    // * `/dev/shm` -- a writable shared-memory area is cross-process shared state,
    //   and nothing in the current image workloads needs it. A namespaced run
    //   without an image gets a private one ([`private_dev_shm`]); an image run
    //   could get the same tmpfs when a workload needs it.
    // The KVM backend's VMM process opens /dev/kvm after chroot, so the host
    // device must be bound inside the root for that backend only. Other
    // backends keep the materializer's empty placeholder file.
    if opts.bind_kvm {
        container.mount(Mount::bind(
            Path::new("/dev/kvm"),
            rootfs.join("dev").join("kvm"),
        ));
    }
    let dev_root = rootfs.join("dev");
    for node in crate::app::image::DEV_BIND_TARGETS {
        container.mount(Mount::bind(
            Path::new("/dev").join(node),
            dev_root.join(node),
        ));
    }

    // A FRESH devpts instance, not a bind of the host's. `newinstance` numbers
    // this container's ptys from 0 independently of the host, which is both the
    // isolation-correct and the deterministic choice: binding the host
    // `/dev/ptmx` would allocate out of the host's devpts and leak host-global
    // pty numbers into the guest. `ptmxmode=0666` makes the instance's own
    // `pts/ptmx` usable, which is what the `/dev/ptmx -> pts/ptmx` symlink the
    // materializer creates points at.
    container.mount(
        Mount::devpts(dev_root.join("pts"))
            .data("newinstance,ptmxmode=0666")
            .flags(MountFlags::MS_NOSUID | MountFlags::MS_NOEXEC),
    );

    // Enter the image root last, mirroring the replay chroot ordering
    // (mounts first, then chroot).
    container.chroot(rootfs);

    apply_affinity(&mut container, pin_threads, cpu_profile_source)?;
    let mut identity_sources = IdentityGuard::empty();
    if private_tmp {
        identity_sources.add_private_tmp(tmpfs)?;
    }
    identity_sources.set_image_root();
    identity_sources
        .set_directory_placeholder(placeholder.then(|| PathBuf::from(DIRECTORY_PLACEHOLDER)));
    Ok((container, identity_sources))
}

/// Common declared-input root setup. This is filesystem setup data, never an
/// InstalledExecDomain, NativeExecProof, or permission to invoke an exec leaf.
#[cfg(feature = "native-exec")]
pub(super) mod declared_inputs {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::os::fd::AsRawFd;
    use std::os::fd::BorrowedFd;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::Context;
    use anyhow::Result;
    use anyhow::bail;
    use reverie::process::Container;
    use reverie::process::Mount;
    use reverie::process::MountFlags;
    use reverie::process::PinnedMountSource;
    use sha2::Digest;
    use sha2::Sha256;

    use super::super::native_exec_inputs::CapturedIdentity;
    use super::super::native_exec_inputs::GuestPath;
    use super::super::native_exec_inputs::HeldDynamicInputs;
    use super::super::native_exec_inputs::InputRole;

    /// The exact independently retained original interpreter object. The
    /// bootstrap replaces PT_INTERP; this separate role preserves its identity.
    pub(crate) const STOCK_LOADER_PATH: &[u8] = b"/run/hermit/native/stock-loader";

    const SEALS: i32 = libc::F_SEAL_SEAL
        | libc::F_SEAL_SHRINK
        | libc::F_SEAL_GROW
        | libc::F_SEAL_WRITE
        | libc::F_SEAL_FUTURE_WRITE
        | 0x0020; // F_SEAL_EXEC
    // Linux statvfs uses 0x1000 for ST_RELATIME, distinct from MS_RELATIME.
    const ROOT_ST_RELATIME: libc::c_ulong = 0x1000;

    /// Distinguishes an addition from a deliberate literal PT_INTERP
    /// substitution. Original loader and bootstrap identities remain separate.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum FilePlacement {
        Additional,
        InterpreterReplacement,
    }

    pub(crate) struct RuntimeFile {
        path: GuestPath,
        file: File,
        identity: CapturedIdentity,
        executable: bool,
        placement: FilePlacement,
    }

    impl RuntimeFile {
        /// Check and duplicate the real sealed object. Runtime provenance,
        /// DT_NEEDED coverage and launch authorization belong to its consumer.
        pub(crate) fn new(
            path: GuestPath,
            descriptor: BorrowedFd<'_>,
            executable: bool,
            placement: FilePlacement,
        ) -> Result<Self> {
            let fd = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let file = unsafe { File::from_raw_fd(fd) };
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || metadata.len() > 64 * 1024 * 1024
                || metadata.mode() & 0o6000 != 0
                || unsafe { libc::fcntl(fd, libc::F_GET_SEALS) } != SEALS
                || (metadata.mode() & 0o111 != 0) != executable
            {
                bail!("runtime root file is not an exact sealed object with the requested mode");
            }
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; usize::try_from(metadata.len())?];
            file.read_exact_at(&mut bytes, 0)?;
            Ok(Self {
                path,
                file,
                identity: CapturedIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                    size: metadata.len(),
                    digest: Sha256::digest(&bytes).into(),
                },
                executable,
                placement,
            })
        }
        pub(crate) fn try_clone(&self) -> Result<Self> {
            Ok(Self {
                path: self.path.clone(),
                file: self.file.try_clone()?,
                identity: self.identity,
                executable: self.executable,
                placement: self.placement,
            })
        }
        pub(crate) fn path(&self) -> &GuestPath {
            &self.path
        }
        pub(crate) fn identity(&self) -> CapturedIdentity {
            self.identity
        }
        pub(crate) fn executable(&self) -> bool {
            self.executable
        }
        pub(crate) fn placement(&self) -> FilePlacement {
            self.placement
        }
        pub(crate) fn descriptor(&self) -> BorrowedFd<'_> {
            use std::os::fd::AsFd;
            self.file.as_fd()
        }
    }

    /// Only named protected control channels have endpoint additions.
    /// Observer and DETLOG use distinct reserved descriptors instead.
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub(crate) enum Endpoint {
        Rpc,
        Provision,
        Statistics,
    }
    impl Endpoint {
        fn path(self) -> &'static str {
            match self {
                Self::Rpc => "/run/rpc.sock",
                Self::Provision => "/run/provision.sock",
                Self::Statistics => "/run/stats.sock",
            }
        }
    }

    /// Parent-owned until actual reaping. No proc path or child PID is accepted
    /// here: those are derived inside the real child after namespace setup.
    #[derive(Default)]
    pub(crate) struct DeclaredRootAdditions {
        files: Vec<RuntimeFile>,
        endpoints: Vec<(Endpoint, PinnedMountSource, u64, u64)>,
        common_group: Option<Arc<RuntimeFile>>,
    }
    impl DeclaredRootAdditions {
        pub(crate) fn try_clone(&self) -> Result<Self> {
            Ok(Self {
                files: self
                    .files
                    .iter()
                    .map(RuntimeFile::try_clone)
                    .collect::<Result<_>>()?,
                endpoints: self.endpoints.clone(),
                common_group: self.common_group.as_ref().map(Arc::clone),
            })
        }
        /// Capture the existing common identity policy once before either
        /// verify plan is cloned. Both plans retain this exact sealed owner.
        pub(crate) fn capture_common_inputs(&mut self) -> Result<()> {
            if self.common_group.is_some() {
                bail!("common identity inputs already captured");
            }
            let sealed = super::super::native_exec_inputs::seal_bytes(
                &super::frozen_group_contents()?,
                InputRole::Data,
            )?;
            self.common_group = Some(Arc::new(RuntimeFile::new(
                GuestPath::new(b"/etc/group".to_vec())?,
                sealed.as_fd(),
                false,
                FilePlacement::Additional,
            )?));
            Ok(())
        }
        pub(crate) fn common_group(&self) -> Result<&RuntimeFile> {
            self.common_group
                .as_deref()
                .context("common identity input is absent")
        }
        pub(crate) fn adopt_common_group(&mut self, descriptor: BorrowedFd<'_>) -> Result<()> {
            if self.common_group.is_some() {
                bail!("common identity inputs already captured");
            }
            self.common_group = Some(Arc::new(RuntimeFile::new(
                GuestPath::new(b"/etc/group".to_vec())?,
                descriptor,
                false,
                FilePlacement::Additional,
            )?));
            Ok(())
        }
        pub(crate) fn add_file(&mut self, file: RuntimeFile) -> Result<()> {
            if file.path.as_bytes() == b"/etc/group"
                || self.files.len() == 256
                || self.files.iter().any(|old| old.path == file.path)
            {
                bail!("duplicate or excessive runtime root files");
            }
            self.files.push(file);
            Ok(())
        }
        pub(crate) fn add_endpoint(&mut self, kind: Endpoint, source: &Path) -> Result<()> {
            if self.endpoints.iter().any(|(old, _, _, _)| *old == kind) {
                bail!("duplicate protected endpoint");
            }
            let metadata = std::fs::symlink_metadata(source)?;
            use std::os::unix::fs::FileTypeExt;
            if !metadata.file_type().is_socket() {
                bail!("protected endpoint is not a socket");
            }
            let pin =
                PinnedMountSource::open(source).map_err(|error| anyhow::anyhow!("{error}"))?;
            self.endpoints
                .push((kind, pin, metadata.dev(), metadata.ino()));
            Ok(())
        }
    }

    /// One root plan per physical run, held by its parent through actual reap.
    /// Both verify plans share the same Arc<HeldDynamicInputs>; additions can
    /// duplicate immutable held descriptors via try_clone, never recapture them.
    pub(crate) struct DeclaredInputRoot {
        inputs: Arc<HeldDynamicInputs>,
        additions: DeclaredRootAdditions,
        stage: tempfile::TempDir,
        stage_parent: Option<File>,
        stage_name: CString,
        stage_pin: PinnedMountSource,
        parent_namespace: (u64, u64),
        stage_identity: (u64, u64),
        configured: bool,
        materialized: bool,
    }

    fn reserved(path: &Path) -> bool {
        ["/proc", "/dev", "/run", "/tmp", "/tool"]
            .iter()
            .any(|reserved| path.starts_with(reserved))
            || path == Path::new("/etc/group")
    }

    impl DeclaredInputRoot {
        /// Stage in an existing caller-owned directory that the common mount
        /// plan does not cover. The caller retains/excludes external writers to
        /// this directory through reap; its pathname is never native authority.
        pub(crate) fn prepare(
            inputs: Arc<HeldDynamicInputs>,
            mut additions: DeclaredRootAdditions,
            staging_parent: &Path,
        ) -> Result<Self> {
            inputs.recheck()?;
            for file in inputs.files() {
                if reserved(file.path.as_path()) || reserved(file.resolved_path.as_path()) {
                    bail!("declared input collides with common runtime-owned paths");
                }
            }
            for alias in inputs.aliases() {
                if reserved(alias.path.as_path()) {
                    bail!("declared alias shadows a runtime-owned path");
                }
                if inputs
                    .resolve_path(&alias.path)
                    .is_ok_and(|target| reserved(target.as_path()))
                {
                    bail!("declared alias redirects into runtime-owned paths");
                }
            }
            // No host input is recaptured here. Per-run plans consume clones
            // of the same pre-verify sealed common identity owner.
            let group = additions
                .common_group
                .as_ref()
                .context("common identity inputs were not captured before verify")?;
            let checked = RuntimeFile::new(
                group.path.clone(),
                group.descriptor(),
                group.executable,
                group.placement,
            )?;
            if checked.identity != group.identity
                || group.path.as_bytes() != b"/etc/group"
                || group.executable
                || group.placement != FilePlacement::Additional
                || additions.files.len() == 256
            {
                bail!("retained common identity object differs or root file bound exceeded");
            }
            additions.files.push(group.try_clone()?);
            let mut endpoints = BTreeSet::new();
            for file in inputs.files() {
                endpoints.insert(file.resolved_path.clone());
            }
            for file in &additions.files {
                let resolved = inputs.resolve_path(&file.path)?;
                match file.placement {
                    FilePlacement::InterpreterReplacement => {
                        if !file.executable
                            || !inputs.is_interpreter(&file.path)
                            || !endpoints.remove(&resolved)
                        {
                            bail!("bootstrap replacement does not name an enrolled PT_INTERP");
                        }
                    }
                    FilePlacement::Additional => {}
                }
                if !endpoints.insert(resolved) {
                    bail!("runtime file collides with declared input");
                }
            }
            for (endpoint, _, _, _) in &additions.endpoints {
                if !endpoints.insert(GuestPath::new(endpoint.path().as_bytes().to_vec())?) {
                    bail!("protected endpoint collides with a runtime file");
                }
            }
            for path in &endpoints {
                if endpoints.iter().any(|other| {
                    other.as_bytes().len() > path.as_bytes().len()
                        && other.as_bytes().starts_with(path.as_bytes())
                        && other.as_bytes()[path.as_bytes().len()] == b'/'
                }) {
                    bail!("root file shadows another endpoint parent");
                }
            }
            for replacement in additions
                .files
                .iter()
                .filter(|file| file.placement == FilePlacement::InterpreterReplacement)
            {
                let resolved = inputs.resolve_path(&replacement.path)?;
                let original = inputs
                    .files()
                    .iter()
                    .find(|file| file.resolved_path == resolved && file.role == InputRole::Loader)
                    .context("original interpreter object missing")?;
                if !additions.files.iter().any(|file| {
                    file.path.as_bytes() == STOCK_LOADER_PATH
                        && file.placement == FilePlacement::Additional
                        && file.executable
                        && file.identity == original.identity
                }) {
                    bail!("bootstrap replacement lacks the exact independently held stock loader");
                }
            }
            let namespace = std::fs::metadata("/proc/self/ns/mnt")?;
            let parent_namespace = (namespace.dev(), namespace.ino());
            // This owner-selected directory must remain visible through the
            // common mount plan. PinnedMountSource reopens/checks the actual
            // child path; covered or replaced source paths are refusals.
            if !staging_parent.is_absolute() {
                bail!("declared root staging parent must be absolute");
            }
            let stage = tempfile::Builder::new()
                .prefix("hermit-declared-root-")
                .tempdir_in(staging_parent)?;
            let stage_parent = File::open(
                stage
                    .path()
                    .parent()
                    .context("root staging parent missing")?,
            )?;
            let stage_name = CString::new(stage.path().file_name().unwrap().as_bytes())?;
            let stage_pin =
                PinnedMountSource::open(stage.path()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let stage_meta = std::fs::metadata(stage.path())?;
            let stage_identity = (stage_meta.dev(), stage_meta.ino());
            Ok(Self {
                inputs,
                additions,
                stage,
                stage_parent: Some(stage_parent),
                stage_name,
                stage_pin,
                parent_namespace,
                stage_identity,
                configured: false,
                materialized: false,
            })
        }

        pub(crate) fn runtime_files(&self) -> &[RuntimeFile] {
            &self.additions.files
        }

        /// Add only root mounts to the existing common Container. PID/UTS,
        /// network, affinity, signals, cleanup and launch remain its existing
        /// owners. The checked staging bind precedes the fresh tmpfs cover.
        pub(crate) fn configure(&mut self, container: &mut Container) -> Result<()> {
            if self.configured {
                bail!("declared root configured twice");
            }
            container.mount(Mount::bind_pinned(&self.stage_pin, self.stage.path()));
            container.mount(
                Mount::tmpfs(self.stage.path())
                    .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV)
                    .data("mode=0755,size=384m"),
            );
            container.mount(
                Mount::tmpfs(self.stage.path().join("tmp"))
                    .touch_target()
                    .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV | MountFlags::MS_NOEXEC)
                    .data("mode=1777,size=64m"),
            );
            for (kind, source, _, _) in &self.additions.endpoints {
                container.mount(
                    Mount::bind_pinned(source, self.stage.path().join(&kind.path()[1..]))
                        .readonly()
                        .flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV | MountFlags::MS_NOEXEC)
                        .touch_target(),
                );
            }
            self.configured = true;
            Ok(())
        }

        /// Materialize the static graph in the actual common Container init,
        /// before coordinator workers. Current-task proc files are deliberately
        /// deferred to the actual guest Command child.
        ///
        /// # Safety
        /// The existing Container must have executed this exact mount plan in
        /// a private mount namespace with a private descriptor table. The caller
        /// must exclude external writers to the held staging parent/name during
        /// setup, retain the parent guard through reap, and close/retire every
        /// other outside-root descriptor before guest entry. The prepared root
        /// remains writable only until the one trusted actual guest operation;
        /// no untrusted child may run during this interval. This receipt does
        /// not establish those launch/writer/birth premises on its own.
        pub(crate) unsafe fn materialize(&mut self) -> Result<PreparedDeclaredRoot> {
            if !self.configured || self.materialized {
                bail!("declared root setup order or reuse");
            }
            self.materialized = true; // any partial setup is terminal for this child
            let namespace = std::fs::metadata("/proc/self/ns/mnt")?;
            if unsafe { libc::getpid() } <= 0
                || unsafe { libc::syscall(libc::SYS_gettid) }
                    != i64::from(unsafe { libc::getpid() })
            {
                bail!("common root materialization requires the actual current main task");
            }
            if (namespace.dev(), namespace.ino()) == self.parent_namespace {
                bail!("declared root was not installed in a fresh child mount namespace");
            }
            let held_parent = self
                .stage_parent
                .as_ref()
                .context("child staging descriptor retired")?;
            // Inherited descriptors can refer to a pre-namespace mount even
            // after a lexical path is covered. Resolve the current parent and
            // check the same held object before opening the child tmpfs.
            let parent_path = CString::new(
                self.stage
                    .path()
                    .parent()
                    .context("staging parent missing")?
                    .as_os_str()
                    .as_bytes(),
            )?;
            let parent_fd = unsafe {
                libc::open(
                    parent_path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if parent_fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let parent = unsafe { File::from_raw_fd(parent_fd) };
            let held = held_parent.metadata()?;
            let actual = parent.metadata()?;
            if (held.dev(), held.ino()) != (actual.dev(), actual.ino()) {
                bail!("common mounts covered or replaced the declared staging parent");
            }
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    self.stage_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let root = unsafe { File::from_raw_fd(fd) };
            let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(fd, fs.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let root_meta = root.metadata()?;
            if unsafe { fs.assume_init() }.f_type != libc::TMPFS_MAGIC
                || (root_meta.dev(), root_meta.ino()) == self.stage_identity
            {
                bail!("declared root is not the new child tmpfs");
            }
            self.inputs.recheck()?;
            for (kind, _, device, inode) in &self.additions.endpoints {
                let target = root_relative(&root, kind.path().as_bytes(), libc::O_PATH)?;
                let actual = target.metadata()?;
                use std::os::unix::fs::FileTypeExt;
                if actual.dev() != *device
                    || actual.ino() != *inode
                    || !actual.file_type().is_socket()
                {
                    bail!("bound protected endpoint changed from its parent-held object");
                }
            }
            let mut copies = Vec::new();
            for file in self.inputs.files() {
                if self.additions.files.iter().any(|replacement| {
                    replacement.placement == FilePlacement::InterpreterReplacement
                        && self.inputs.resolve_path(&replacement.path).ok().as_ref()
                            == Some(&file.resolved_path)
                }) {
                    continue;
                }
                copies.push(RootCopy {
                    path: file.resolved_path.clone(),
                    source: File::from(file.descriptor().try_clone_to_owned()?),
                    executable: file.role != InputRole::Data,
                    expected: file.identity,
                });
            }
            for file in &self.additions.files {
                copies.push(RootCopy {
                    path: self.inputs.resolve_path(&file.path)?,
                    source: file.file.try_clone()?,
                    executable: file.executable,
                    expected: file.identity,
                });
            }
            let copies = copy_root_groups(&root, copies)?;
            // Every hardlink has been created before any path becomes a file
            // mount. No writable copy FD remains when these mounts are made.
            let mut backings = BTreeMap::new();
            for copy in copies {
                let path = copy.request.path.clone();
                let backing = bind_root_copy(&root, copy)?;
                if backings.insert(path, backing).is_some() {
                    bail!("duplicate readonly root placement");
                }
            }
            // Hold the actual common proc mount, but do not bind init's task.
            // The guest operation resolves numeric leaves only after its real
            // PID exists; it never accepts a supplied PID.
            let proc_root = super::open_path(Path::new("/proc"))?;
            let mut proc_fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(proc_root.as_raw_fd(), proc_fs.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if unsafe { proc_fs.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
                bail!("common proc source is not procfs");
            }
            let proc_mount = observed_mount_id(proc_root.as_fd())?;
            let namespace_fd = super::open_path(Path::new("/proc/self/ns/mnt"))?;
            for node in ["null", "zero", "full", "random", "urandom"] {
                let source = super::open_path(Path::new(&format!("/dev/{node}")))?;
                bind_fd(
                    &root,
                    &GuestPath::new(format!("/dev/{node}").into_bytes())?,
                    source.as_fd(),
                    false,
                    None,
                )?;
            }
            mkdir_parents(&root, b"/run/nscd/empty")?;
            for alias in self.inputs.aliases() {
                create_link(&root, &alias.path, &alias.target)?;
            }
            // The static graph is complete. The root stays writable only for
            // trusted same-namespace guest setup, which creates exact numeric
            // proc endpoints and then makes it read-only before entry/ACK.
            let identity = root.metadata()?;
            let mount_id = observed_mount_id(root.as_fd())?;
            self.stage_pin
                .retire()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            for (_, source, _, _) in &self.additions.endpoints {
                source.retire().map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            self.stage_parent.take(); // child only; parent guard remains live
            self.materialized = true;
            Ok(PreparedDeclaredRoot {
                inputs: self.inputs.clone(),
                backings,
                root,
                proc_root,
                namespace_fd,
                device: identity.dev(),
                inode: identity.ino(),
                mount_id,
                proc_mount,
                setup_pid: unsafe { libc::getpid() },
                namespace: (namespace.dev(), namespace.ino()),
                guest_prepared: false,
            })
        }
    }

    struct RootCopy {
        path: GuestPath,
        source: File,
        expected: CapturedIdentity,
        executable: bool,
    }

    struct CopiedRootFile {
        request: RootCopy,
        identity: CapturedIdentity,
        links: u64,
    }

    /// A retained source-to-named-copy owner, not an immutable-root ACK. The
    /// guest must still freeze the root and the installer must join that actual
    /// root/namespace/birth independently. Clones retain these exact files and
    /// path bindings through reaping; scalar identities cannot construct it.
    #[derive(Clone)]
    pub(crate) struct ReadonlyRootBacking(Arc<ReadonlyRootBackingOwner>);

    struct ReadonlyRootBackingOwner {
        source: File,
        expected: CapturedIdentity,
        source_mode: u32,
        backing: File,
        identity: CapturedIdentity,
        mount_id: u64,
        flags: libc::c_ulong,
        executable: bool,
        links: u64,
        root: File,
        root_identity: (u64, u64),
        root_mount: u64,
        namespace: File,
        namespace_identity: (u64, u64),
        path: GuestPath,
    }

    impl ReadonlyRootBacking {
        pub(crate) fn source_identity(&self) -> CapturedIdentity {
            self.0.expected
        }
        pub(crate) fn identity(&self) -> CapturedIdentity {
            self.0.identity
        }
        #[cfg(test)]
        pub(crate) fn mount_id(&self) -> u64 {
            self.0.mount_id
        }
        pub(crate) fn descriptor(&self) -> BorrowedFd<'_> {
            self.0.backing.as_fd()
        }
        pub(crate) fn executable(&self) -> bool {
            self.0.executable
        }
        pub(crate) fn verify(&self) -> Result<()> {
            let owner = &self.0;
            let root_meta = owner.root.metadata()?;
            let namespace = owner.namespace.metadata()?;
            let current_namespace = std::fs::metadata("/proc/thread-self/ns/mnt")?;
            let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(owner.root.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if (root_meta.dev(), root_meta.ino()) != owner.root_identity
                || (namespace.dev(), namespace.ino()) != owner.namespace_identity
                || (current_namespace.dev(), current_namespace.ino()) != owner.namespace_identity
                || observed_mount_id(owner.root.as_fd())? != owner.root_mount
                || unsafe { fs.assume_init() }.f_type != libc::TMPFS_MAGIC
                || checked_file_identity(&owner.source, owner.executable, true)? != owner.expected
                || owner.source.metadata()?.mode() != owner.source_mode
            {
                bail!("retained root backing source or root changed");
            }
            // This walk neither creates paths nor follows a substituted parent
            // or leaf symlink. Also inspect the descriptor itself: a pathname
            // re-open is not a replacement for the retained actual owner.
            let current = open_root_file(&owner.root, owner.path.as_bytes())?;
            for file in [&owner.backing, &current] {
                if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE
                    != libc::O_RDONLY
                    || checked_file_identity(file, owner.executable, false)? != owner.identity
                    || file.metadata()?.nlink() != owner.links
                    || observed_mount_id(file.as_fd())? != owner.mount_id
                    || raw_statvfs(file.as_raw_fd())?.f_flag != owner.flags
                {
                    bail!("readonly root backing bytes, path or mount changed");
                }
            }
            let required = libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV;
            if owner.flags & required != required
                || (owner.flags & libc::ST_NOEXEC != 0) == owner.executable
            {
                bail!("readonly root backing role policy differs");
            }
            Ok(())
        }
    }

    #[cfg(test)]
    impl ReadonlyRootBackingOwner {
        fn try_clone_for_test(&self) -> Result<Self> {
            Ok(Self {
                source: self.source.try_clone()?,
                expected: self.expected,
                source_mode: self.source_mode,
                backing: self.backing.try_clone()?,
                identity: self.identity,
                mount_id: self.mount_id,
                flags: self.flags,
                executable: self.executable,
                links: self.links,
                root: self.root.try_clone()?,
                root_identity: self.root_identity,
                root_mount: self.root_mount,
                namespace: self.namespace.try_clone()?,
                namespace_identity: self.namespace_identity,
                path: self.path.clone(),
            })
        }
    }

    fn checked_file_identity(
        file: &File,
        executable: bool,
        sealed: bool,
    ) -> Result<CapturedIdentity> {
        let before = file.metadata()?;
        let mode = if executable { 0o555 } else { 0o444 };
        if !before.is_file()
            || before.len() > 64 * 1024 * 1024
            || before.mode() & 0o6000 != 0
            || (before.mode() & 0o111 != 0) != executable
            || (!sealed && before.mode() & 0o7777 != mode)
            || (sealed && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) } != SEALS)
        {
            bail!("root copy file kind, size, mode or source seals differ");
        }
        let mut hash = Sha256::new();
        let mut bytes = [0u8; 64 * 1024];
        let mut offset = 0;
        while offset < before.len() {
            let count = usize::try_from((before.len() - offset).min(bytes.len() as u64))?;
            file.read_exact_at(&mut bytes[..count], offset)?;
            hash.update(&bytes[..count]);
            offset += count as u64; // bounded by the checked file length
        }
        if file.read_at(&mut bytes[..1], before.len())? != 0 {
            bail!("root copy file grew during readback");
        }
        let after = file.metadata()?;
        if (
            before.dev(),
            before.ino(),
            before.len(),
            before.mode(),
            before.nlink(),
        ) != (
            after.dev(),
            after.ino(),
            after.len(),
            after.mode(),
            after.nlink(),
        ) || (sealed && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) } != SEALS)
        {
            bail!("root copy file metadata changed during readback");
        }
        Ok(CapturedIdentity {
            device: after.dev(),
            inode: after.ino(),
            size: after.len(),
            digest: hash.finalize().into(),
        })
    }

    fn path_leaf(path: &[u8]) -> Result<CString> {
        Ok(CString::new(
            path.rsplit(|byte| *byte == b'/')
                .next()
                .context("missing root leaf")?,
        )?)
    }

    fn open_root_file(root: &File, path: &[u8]) -> Result<File> {
        open_root_file_with_flags(root, path, libc::O_RDONLY)
    }

    fn open_root_file_with_flags(root: &File, path: &[u8], flags: i32) -> Result<File> {
        let mut parent = root.try_clone()?;
        let parts: Vec<_> = path[1..].split(|byte| *byte == b'/').collect();
        for part in &parts[..parts.len() - 1] {
            let component = CString::new(*part)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    component.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            parent = unsafe { File::from_raw_fd(fd) };
        }
        let leaf = path_leaf(path)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_new_root_file(root: &File, path: &[u8], mode: libc::mode_t) -> Result<File> {
        let parent = mkdir_parents(root, path)?;
        let leaf = path_leaf(path)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        // Set the final exact mode independently of the inherited umask.
        if unsafe { libc::fchmod(fd, mode) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(file)
    }

    fn copy_root_groups(root: &File, requests: Vec<RootCopy>) -> Result<Vec<CopiedRootFile>> {
        let mut groups: BTreeMap<(u64, u64), Vec<RootCopy>> = BTreeMap::new();
        let mut names = BTreeSet::new();
        for request in requests {
            if !names.insert(request.path.clone())
                || checked_file_identity(&request.source, request.executable, true)?
                    != request.expected
            {
                bail!("duplicate root path or changed sealed copy source");
            }
            let key = (request.expected.device, request.expected.inode);
            let group = groups.entry(key).or_default();
            if let Some(first) = group.first()
                && (first.expected != request.expected
                    || first.executable != request.executable
                    || first.source.metadata()?.mode() != request.source.metadata()?.mode())
            {
                bail!("same-source root placements disagree about bytes or role");
            }
            group.push(request);
        }
        let mut copies = Vec::new();
        for group in groups.into_values() {
            let first = &group[0];
            let mode = if first.executable { 0o555 } else { 0o444 };
            let writable = open_new_root_file(root, first.path.as_bytes(), mode)?;
            let mut bytes = [0u8; 64 * 1024];
            let mut offset = 0;
            while offset < first.expected.size {
                let count =
                    usize::try_from((first.expected.size - offset).min(bytes.len() as u64))?;
                first.source.read_exact_at(&mut bytes[..count], offset)?;
                writable.write_all_at(&bytes[..count], offset)?;
                offset += count as u64;
            }
            let readback = open_root_file(root, first.path.as_bytes())?;
            let before_close = checked_file_identity(&readback, first.executable, false)?;
            if before_close.size != first.expected.size
                || before_close.digest != first.expected.digest
                || checked_file_identity(&first.source, first.executable, true)? != first.expected
            {
                bail!("root copy differs before writer retirement");
            }
            drop(writable); // no write FD or shared mapping escapes this scope
            let after_close = checked_file_identity(&readback, first.executable, false)?;
            if after_close != before_close {
                bail!("root copy changed at writer retirement");
            }
            let primary_parent = mkdir_parents(root, first.path.as_bytes())?;
            let primary_leaf = path_leaf(first.path.as_bytes())?;
            for other in &group[1..] {
                let parent = mkdir_parents(root, other.path.as_bytes())?;
                let leaf = path_leaf(other.path.as_bytes())?;
                if unsafe {
                    libc::linkat(
                        primary_parent.as_raw_fd(),
                        primary_leaf.as_ptr(),
                        parent.as_raw_fd(),
                        leaf.as_ptr(),
                        0,
                    )
                } != 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            let links = u64::try_from(group.len())?;
            for request in group {
                let file = open_root_file(root, request.path.as_bytes())?;
                if checked_file_identity(&file, request.executable, false)? != after_close
                    || file.metadata()?.nlink() != links
                    || checked_file_identity(&request.source, request.executable, true)?
                        != request.expected
                {
                    bail!("root hardlink or sealed source changed before binding");
                }
                copies.push(CopiedRootFile {
                    request,
                    identity: after_close,
                    links,
                });
            }
        }
        Ok(copies)
    }

    fn bind_root_copy(root: &File, copy: CopiedRootFile) -> Result<ReadonlyRootBacking> {
        let request = copy.request;
        let parent = mkdir_parents(root, request.path.as_bytes())?;
        let leaf = path_leaf(request.path.as_bytes())?;
        let source = open_root_file(root, request.path.as_bytes())?;
        if checked_file_identity(&source, request.executable, false)? != copy.identity
            || source.metadata()?.nlink() != copy.links
        {
            bail!("root copy changed before self bind");
        }
        let source_flags = raw_statvfs(source.as_raw_fd())?.f_flag;
        if source_flags & libc::ST_RDONLY != 0 || source_flags & libc::ST_NOEXEC != 0 {
            bail!("new root copy is not on the fresh writable executable tmpfs");
        }
        let from = CString::new(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
        let mut target = format!("/proc/self/fd/{}/", parent.as_raw_fd()).into_bytes();
        target.extend_from_slice(leaf.as_bytes());
        let target = CString::new(target)?;
        if unsafe {
            libc::mount(
                from.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut mount_flags =
            libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV;
        let mut expected_flags = source_flags | libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV;
        if !request.executable {
            mount_flags |= libc::MS_NOEXEC;
            expected_flags |= libc::ST_NOEXEC;
        }
        // Preserve actual source atime policy; these libc ST and MS constants
        // are different namespaces and cannot be cast interchangeably.
        for (observed, flag) in [
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
            (ROOT_ST_RELATIME, libc::MS_RELATIME),
        ] {
            if source_flags & observed != 0 {
                mount_flags |= flag;
            }
        }
        if unsafe {
            libc::mount(
                std::ptr::null(),
                target.as_ptr(),
                std::ptr::null(),
                mount_flags,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let backing = open_root_file(root, request.path.as_bytes())?;
        let metadata = root.metadata()?;
        let namespace = File::open("/proc/thread-self/ns/mnt")?;
        let namespace_metadata = namespace.metadata()?;
        let owner = ReadonlyRootBacking(Arc::new(ReadonlyRootBackingOwner {
            source_mode: request.source.metadata()?.mode(),
            source: request.source,
            expected: request.expected,
            identity: copy.identity,
            mount_id: observed_mount_id(backing.as_fd())?,
            flags: expected_flags,
            backing,
            executable: request.executable,
            links: copy.links,
            root: root.try_clone()?,
            root_identity: (metadata.dev(), metadata.ino()),
            root_mount: observed_mount_id(root.as_fd())?,
            namespace,
            namespace_identity: (namespace_metadata.dev(), namespace_metadata.ino()),
            path: request.path,
        }));
        owner.verify()?;
        Ok(owner)
    }

    /// Static graph observed in the common coordinator namespace. This is not
    /// the guest root receipt: no guest PID, proc binding or entry is claimed.
    pub(crate) struct PreparedDeclaredRoot {
        inputs: Arc<HeldDynamicInputs>,
        backings: BTreeMap<GuestPath, ReadonlyRootBacking>,
        root: File,
        proc_root: File,
        namespace_fd: File,
        device: u64,
        inode: u64,
        mount_id: u64,
        proc_mount: u64,
        setup_pid: i32,
        namespace: (u64, u64),
        guest_prepared: bool,
    }
    impl PreparedDeclaredRoot {
        pub(crate) fn inputs(&self) -> &Arc<HeldDynamicInputs> {
            &self.inputs
        }
        /// Only an actually materialized resolved name and its retained sealed
        /// source may select a receipt. A digest/path supplied by a request is
        /// not a source-to-copy admission.
        pub(crate) fn backing(
            &self,
            path: &GuestPath,
            expected: CapturedIdentity,
        ) -> Result<&ReadonlyRootBacking> {
            let backing = self
                .backings
                .get(path)
                .context("unregistered root backing path")?;
            if backing.source_identity() != expected {
                bail!("root backing does not belong to the retained source");
            }
            backing.verify()?;
            Ok(backing)
        }
        pub(crate) fn descriptor(&self) -> BorrowedFd<'_> {
            self.root.as_fd()
        }
        pub(crate) fn device(&self) -> u64 {
            self.device
        }
        pub(crate) fn inode(&self) -> u64 {
            self.inode
        }
        pub(crate) fn mount_id(&self) -> u64 {
            self.mount_id
        }
        pub(crate) fn namespace(&self) -> (u64, u64) {
            self.namespace
        }

        /// Prebuild exactly one guest operation before coordinator workers.
        /// `cwd` is the original Command's exact effective absolute cwd, not
        /// the runner's cwd. Its empty directories are part of the closed root;
        /// this data operation never attests original-directory permissions.
        /// The parent retains this root and all held inputs until actual reap.
        pub(crate) fn prepare_guest_setup(&mut self, cwd: &Path) -> Result<GuestDeclaredRootSetup> {
            if self.guest_prepared {
                bail!("guest root setup prepared twice");
            }
            self.guest_prepared = true;
            let cwd_bytes = cwd.as_os_str().as_bytes();
            let mut working_directory = [0u8; 4096];
            if cwd_bytes != b"/" {
                let path = GuestPath::new(cwd_bytes.to_vec())?;
                let resolved = self.inputs.resolve_path(&path)?;
                let mut directory = resolved.as_bytes().to_vec();
                directory.extend_from_slice(b"/.cwd-endpoint");
                // mkdir_parents creates/checks only the containing directory;
                // no placeholder file is inserted into the declared root.
                mkdir_parents(&self.root, &directory)?;
            }
            working_directory[..cwd_bytes.len()].copy_from_slice(cwd_bytes);
            Ok(GuestDeclaredRootSetup {
                root: Some(self.root.try_clone()?),
                proc_root: Some(self.proc_root.try_clone()?),
                namespace_fd: Some(self.namespace_fd.try_clone()?),
                device: self.device,
                inode: self.inode,
                mount_id: self.mount_id,
                proc_mount: self.proc_mount,
                setup_pid: self.setup_pid,
                namespace: self.namespace,
                working_directory,
                attempted: false,
            })
        }
    }

    /// Only fixed fields and owned descriptors: the child operation has no
    /// allocation, formatting, Rust TLS, mutex, callback or heap-owned drop.
    /// One actual guest spawn may consume it; a forked copy is not authority.
    pub(crate) struct GuestDeclaredRootSetup {
        root: Option<File>,
        proc_root: Option<File>,
        namespace_fd: Option<File>,
        device: u64,
        inode: u64,
        mount_id: u64,
        proc_mount: u64,
        setup_pid: i32,
        namespace: (u64, u64),
        working_directory: [u8; 4096],
        attempted: bool,
    }
    impl GuestDeclaredRootSetup {
        /// Bind the actual guest task's proc leaves, seal the root and enter it.
        /// All paths are fixed stack buffers; errors retain raw OS errno.
        ///
        /// # Safety
        /// Run only in the existing Command's real post-fork/pre-exec child,
        /// with the exact common mount plan and private FD table. The trusted
        /// coordinator must exclude root/mount writers, retain the setup and
        /// input owners through physical reap, and consume this token in only
        /// one spawn. The launcher must transfer the observed root FD/identity,
        /// join it to an actual watched birth and obtain the raw startup ACK,
        /// retire all other setup/outside-root FDs, and install its qualified
        /// filter before original exec. Every error is terminal for that child.
        /// This performs filesystem setup only, never NativeExecProof/admission.
        pub(crate) unsafe fn bind_and_enter(
            &mut self,
        ) -> std::io::Result<MaterializedDeclaredRoot> {
            if self.attempted {
                return Err(raw_refusal());
            }
            self.attempted = true;
            let root = self.root.as_ref().ok_or_else(raw_refusal)?.as_raw_fd();
            let proc_root = self.proc_root.as_ref().ok_or_else(raw_refusal)?.as_raw_fd();
            let namespace_fd = self
                .namespace_fd
                .as_ref()
                .ok_or_else(raw_refusal)?
                .as_raw_fd();
            let pid = unsafe { libc::getpid() };
            if pid <= 0
                || pid == self.setup_pid
                || unsafe { libc::syscall(libc::SYS_gettid) } != i64::from(pid)
            {
                return Err(raw_refusal());
            }
            let namespace = raw_stat(namespace_fd)?;
            if (namespace.st_dev, namespace.st_ino) != self.namespace {
                return Err(raw_refusal());
            }
            let current_namespace = unsafe {
                libc::openat(
                    proc_root,
                    c"self/ns/mnt".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC,
                )
            };
            if current_namespace < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let current_namespace = unsafe { File::from_raw_fd(current_namespace) };
            let current = raw_stat(current_namespace.as_raw_fd())?;
            if (current.st_dev, current.st_ino) != self.namespace {
                return Err(raw_refusal());
            }
            drop(current_namespace);
            let root_stat = raw_stat(root)?;
            let root_view = raw_statvfs(root)?;
            if (root_stat.st_dev, root_stat.st_ino) != (self.device, self.inode)
                || raw_mount_id(root)? != self.mount_id
                || root_view.f_flag & libc::ST_RDONLY != 0
                || raw_mount_id(proc_root)? != self.proc_mount
            {
                return Err(raw_refusal());
            }
            let mut proc_fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(proc_root, proc_fs.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { proc_fs.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
                return Err(raw_refusal());
            }
            let mut number = RawPath::new();
            number.number(pid as u32)?;
            let mut self_target = [0u8; 32];
            let length = unsafe {
                libc::readlinkat(
                    proc_root,
                    c"self".as_ptr(),
                    self_target.as_mut_ptr().cast(),
                    self_target.len(),
                )
            };
            if length < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if length as usize != number.len
                || self_target[..length as usize] != number.bytes[..number.len]
            {
                return Err(raw_refusal());
            }
            raw_mkdir(root, c"proc".as_ptr(), true)?;
            raw_mkdir(root, number.prefixed(b"proc/")?.as_ptr(), false)?;
            let mut task = RawPath::new();
            task.push(b"proc/")?;
            task.push(number.as_bytes())?;
            task.push(b"/task")?;
            raw_mkdir(root, task.as_ptr(), false)?;
            task.push(b"/")?;
            task.push(number.as_bytes())?;
            raw_mkdir(root, task.as_ptr(), false)?;
            for leaf in [
                b"maps".as_slice(),
                b"smaps",
                b"status",
                b"auxv",
                b"comm",
                b"fd",
            ] {
                let mut source = RawPath::new();
                source.push(number.as_bytes())?;
                source.push(b"/")?;
                source.push(leaf)?;
                let mut target = source.prefixed(b"proc/")?;
                raw_bind_proc(
                    root,
                    proc_root,
                    &source,
                    &target,
                    leaf == b"fd",
                    self.proc_mount,
                )?;
                target = RawPath::new();
                target.push(task.as_bytes())?;
                target.push(b"/")?;
                target.push(leaf)?;
                raw_bind_proc(
                    root,
                    proc_root,
                    &source,
                    &target,
                    leaf == b"fd",
                    self.proc_mount,
                )?;
            }
            if unsafe { libc::symlinkat(number.as_ptr(), root, c"proc/self".as_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut thread = RawPath::new();
            thread.push(number.as_bytes())?;
            thread.push(b"/task/")?;
            thread.push(number.as_bytes())?;
            if unsafe { libc::symlinkat(thread.as_ptr(), root, c"proc/thread-self".as_ptr()) } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let root_path = RawPath::descriptor(root)?;
            if unsafe {
                libc::mount(
                    std::ptr::null(),
                    root_path.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
                    std::ptr::null(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if raw_statvfs(root)?.f_flag & libc::ST_RDONLY == 0
                || raw_mount_id(root)? != self.mount_id
            {
                return Err(raw_refusal());
            }
            // Validate the namespace immediately before entry. Sharing it with
            // the coordinator is intended; a changed namespace is a refusal.
            let actual_ns = unsafe {
                libc::openat(
                    proc_root,
                    c"self/ns/mnt".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC,
                )
            };
            if actual_ns < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let actual_ns = unsafe { File::from_raw_fd(actual_ns) };
            let actual = raw_stat(actual_ns.as_raw_fd())?;
            if (actual.st_dev, actual.st_ino) != self.namespace {
                return Err(raw_refusal());
            }
            drop(actual_ns);
            if unsafe { libc::fchdir(root) } != 0
                || unsafe { libc::chroot(c".".as_ptr()) } != 0
                || unsafe { libc::chdir(self.working_directory.as_ptr().cast()) } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // Close only these child's inherited setup descriptors. Parent
            // copies retain ownership; root itself is supplied to the raw hook.
            self.proc_root.take();
            self.namespace_fd.take();
            Ok(MaterializedDeclaredRoot {
                root: self.root.take().ok_or_else(raw_refusal)?,
                device: self.device,
                inode: self.inode,
                mount_id: self.mount_id,
                visible_pid: pid,
                namespace: self.namespace,
            })
        }
    }

    /// Actual same-guest root identity after proc binding and chroot. Transfer
    /// the held FD itself with the bounded startup protocol; supplied scalars
    /// alone never authorize a launch. All accessors are allocation-free.
    pub(crate) struct MaterializedDeclaredRoot {
        root: File,
        device: u64,
        inode: u64,
        mount_id: u64,
        visible_pid: i32,
        namespace: (u64, u64),
    }
    impl MaterializedDeclaredRoot {
        pub(crate) fn device(&self) -> u64 {
            self.device
        }
        pub(crate) fn inode(&self) -> u64 {
            self.inode
        }
        pub(crate) fn mount_id(&self) -> u64 {
            self.mount_id
        }
        pub(crate) fn visible_pid(&self) -> i32 {
            self.visible_pid
        }
        pub(crate) fn namespace(&self) -> (u64, u64) {
            self.namespace
        }
        pub(crate) fn descriptor(&self) -> BorrowedFd<'_> {
            self.root.as_fd()
        }
    }

    fn raw_refusal() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EINVAL)
    }
    fn raw_stat(fd: i32) -> std::io::Result<libc::stat> {
        let mut value = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, value.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { value.assume_init() })
    }
    fn raw_statvfs(fd: i32) -> std::io::Result<libc::statvfs> {
        let mut value = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(fd, value.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { value.assume_init() })
    }
    fn raw_mount_id(fd: i32) -> std::io::Result<u64> {
        let mut value = std::mem::MaybeUninit::<libc::statx>::zeroed();
        if unsafe {
            libc::statx(
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_MNT_ID,
                value.as_mut_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let value = unsafe { value.assume_init() };
        if value.stx_mask & libc::STATX_MNT_ID == 0 || value.stx_mnt_id == 0 {
            return Err(raw_refusal());
        }
        Ok(value.stx_mnt_id)
    }
    /// Small bounded C paths for kernel-derived PID/FD numbers, not user data.
    struct RawPath {
        bytes: [u8; 128],
        len: usize,
    }
    impl RawPath {
        fn new() -> Self {
            Self {
                bytes: [0; 128],
                len: 0,
            }
        }
        fn as_ptr(&self) -> *const libc::c_char {
            self.bytes.as_ptr().cast()
        }
        fn as_bytes(&self) -> &[u8] {
            &self.bytes[..self.len]
        }
        fn push(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            if self.len + bytes.len() >= self.bytes.len() || bytes.contains(&0) {
                return Err(raw_refusal());
            }
            self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
            self.bytes[self.len] = 0;
            Ok(())
        }
        fn number(&mut self, mut value: u32) -> std::io::Result<()> {
            let mut digits = [0u8; 10];
            let mut start = digits.len();
            loop {
                start -= 1;
                digits[start] = b'0' + (value % 10) as u8;
                value /= 10;
                if value == 0 {
                    break;
                }
            }
            self.push(&digits[start..])
        }
        fn prefixed(&self, prefix: &[u8]) -> std::io::Result<Self> {
            let mut result = Self::new();
            result.push(prefix)?;
            result.push(self.as_bytes())?;
            Ok(result)
        }
        fn descriptor(fd: i32) -> std::io::Result<Self> {
            if fd < 0 {
                return Err(raw_refusal());
            }
            let mut result = Self::new();
            result.push(b"/proc/self/fd/")?;
            result.number(fd as u32)?;
            Ok(result)
        }
    }
    fn raw_mkdir(
        root: i32,
        path: *const libc::c_char,
        allow_existing: bool,
    ) -> std::io::Result<()> {
        if unsafe { libc::mkdirat(root, path, 0o755) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !allow_existing || error.raw_os_error() != Some(libc::EEXIST) {
            return Err(error);
        }
        let fd = unsafe {
            libc::openat(
                root,
                path,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        drop(unsafe { File::from_raw_fd(fd) });
        Ok(())
    }
    fn raw_bind_proc(
        root: i32,
        proc_root: i32,
        source_path: &RawPath,
        target_path: &RawPath,
        directory: bool,
        mount_id: u64,
    ) -> std::io::Result<()> {
        let source = unsafe {
            libc::openat(
                proc_root,
                source_path.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if source < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let source = unsafe { File::from_raw_fd(source) };
        let metadata = raw_stat(source.as_raw_fd())?;
        if raw_mount_id(source.as_raw_fd())? != mount_id
            || (metadata.st_mode & libc::S_IFMT)
                != if directory {
                    libc::S_IFDIR
                } else {
                    libc::S_IFREG
                }
        {
            return Err(raw_refusal());
        }
        if directory {
            raw_mkdir(root, target_path.as_ptr(), false)?;
        } else {
            let target = unsafe {
                libc::openat(
                    root,
                    target_path.as_ptr(),
                    libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_WRONLY
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o444,
                )
            };
            if target < 0 {
                return Err(std::io::Error::last_os_error());
            }
            drop(unsafe { File::from_raw_fd(target) });
        }
        let from = RawPath::descriptor(source.as_raw_fd())?;
        let mut to = RawPath::descriptor(root)?;
        to.push(b"/")?;
        to.push(target_path.as_bytes())?;
        if unsafe {
            libc::mount(
                from.as_ptr(),
                to.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let source_flags = raw_statvfs(source.as_raw_fd())?.f_flag;
        let mut flags = libc::MS_BIND
            | libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC;
        for (probe, flag) in [
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        ] {
            if source_flags & probe != 0 {
                flags |= flag;
            }
        }
        if unsafe {
            libc::mount(
                std::ptr::null(),
                to.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let target = unsafe {
            libc::openat(
                root,
                target_path.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if target < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let target = unsafe { File::from_raw_fd(target) };
        let actual = raw_stat(target.as_raw_fd())?;
        let required = libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC;
        if (actual.st_dev, actual.st_ino) != (metadata.st_dev, metadata.st_ino)
            || raw_statvfs(target.as_raw_fd())?.f_flag & required != required
        {
            return Err(raw_refusal());
        }
        Ok(())
    }

    fn observed_mount_id(descriptor: BorrowedFd<'_>) -> Result<u64> {
        let mut observed = std::mem::MaybeUninit::<libc::statx>::zeroed();
        if unsafe {
            libc::statx(
                descriptor.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_MNT_ID,
                observed.as_mut_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let observed = unsafe { observed.assume_init() };
        if observed.stx_mask & libc::STATX_MNT_ID == 0 || observed.stx_mnt_id == 0 {
            bail!("kernel did not report an actual mount identity");
        }
        Ok(observed.stx_mnt_id)
    }

    fn root_relative(root: &File, path: &[u8], flags: i32) -> Result<File> {
        // Paths are validated GuestPath spellings, and parent resolution never
        // follows graph symlinks while inspecting setup-created endpoints.
        let parent = mkdir_parents(root, path)?;
        let name = CString::new(path.rsplit(|byte| *byte == b'/').next().unwrap())?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn mkdir_parents(root: &File, path: &[u8]) -> Result<File> {
        let mut parent = root.try_clone()?;
        let parts: Vec<_> = path[1..].split(|byte| *byte == b'/').collect();
        for part in &parts[..parts.len() - 1] {
            let name = CString::new(*part)?;
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0
                && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST)
            {
                return Err(std::io::Error::last_os_error().into());
            }
            let next = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            parent = unsafe { File::from_raw_fd(next) };
        }
        Ok(parent)
    }

    fn create_link(root: &File, path: &GuestPath, target: &[u8]) -> Result<()> {
        let parent = mkdir_parents(root, path.as_bytes())?;
        let name = CString::new(path.as_bytes().rsplit(|byte| *byte == b'/').next().unwrap())?;
        let target = CString::new(target)?;
        if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn bind_fd(
        root: &File,
        path: &GuestPath,
        source: BorrowedFd<'_>,
        executable: bool,
        expected: Option<CapturedIdentity>,
    ) -> Result<()> {
        let metadata = File::from(source.try_clone_to_owned()?).metadata()?;
        let parent = mkdir_parents(root, path.as_bytes())?;
        let name = CString::new(path.as_bytes().rsplit(|byte| *byte == b'/').next().unwrap())?;
        if metadata.is_dir() {
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o555) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        } else {
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_WRONLY
                        | libc::O_CLOEXEC
                        | libc::O_NOFOLLOW,
                    0o444,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            drop(unsafe { File::from_raw_fd(fd) });
        }
        let from = CString::new(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
        let mut target = format!("/proc/self/fd/{}/", parent.as_raw_fd()).into_bytes();
        target.extend_from_slice(name.as_bytes());
        let target = CString::new(target)?;
        if unsafe {
            libc::mount(
                from.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut source_view = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(source.as_raw_fd(), source_view.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let source_flags = unsafe { source_view.assume_init() }.f_flag;
        // Character devices need their device semantics; the root itself stays
        // nodev and only these explicit child mounts can expose supported nodes.
        use std::os::unix::fs::FileTypeExt;
        let mut flags = libc::MS_BIND
            | libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | if metadata.file_type().is_char_device() {
                0
            } else {
                libc::MS_NODEV
            }
            | if executable { 0 } else { libc::MS_NOEXEC };
        for (probe, flag) in [
            (libc::ST_NOSUID, libc::MS_NOSUID),
            (libc::ST_NODEV, libc::MS_NODEV),
            (libc::ST_NOEXEC, libc::MS_NOEXEC),
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        ] {
            if source_flags & probe != 0 {
                flags |= flag;
            }
        }
        if executable && flags & libc::MS_NOEXEC != 0 {
            bail!("executable held source is on a noexec mount");
        }
        if unsafe {
            libc::mount(
                std::ptr::null(),
                target.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let actual = unsafe { File::from_raw_fd(fd) };
        let actual_meta = actual.metadata()?;
        let mut actual_view = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(actual.as_raw_fd(), actual_view.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let actual_flags = unsafe { actual_view.assume_init() }.f_flag;
        if actual_flags & libc::ST_RDONLY == 0
            || (actual_flags & libc::ST_NOEXEC != 0) == executable
        {
            bail!("bound root object mount policy differs");
        }
        if actual_meta.dev() != metadata.dev() || actual_meta.ino() != metadata.ino() {
            bail!("bound root object identity changed");
        }
        if let Some(expected) = expected
            && (actual_meta.dev() != expected.device
                || actual_meta.ino() != expected.inode
                || actual_meta.len() != expected.size
                || unsafe { libc::fcntl(source.as_raw_fd(), libc::F_GET_SEALS) } != SEALS)
        {
            bail!("bound sealed object changed");
        }
        Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::super::super::native_exec_inputs::OpenedGuestRoot;
        use super::*;
        use crate::app::container_clone::CheckedClone;

        fn requested_copy(path: &[u8], source: &File, executable: bool) -> RootCopy {
            let source_identity = checked_file_identity(source, executable, true).unwrap();
            RootCopy {
                path: GuestPath::new(path.to_vec()).unwrap(),
                source: source.try_clone().unwrap(),
                expected: source_identity,
                executable,
            }
        }

        #[test]
        fn readonly_root_copy_checks_real_seals_bytes_and_conflicting_roles() {
            let source = super::super::super::native_exec_inputs::seal_bytes(
                b"captured copy",
                InputRole::Data,
            )
            .unwrap();
            let root_dir = tempfile::tempdir().unwrap();
            let root = File::open(root_dir.path()).unwrap();
            let request = requested_copy(b"/input", &source, false);
            let expected = request.expected;
            let copied = copy_root_groups(&root, vec![request]).unwrap();
            let copy = open_root_file(&root, b"/input").unwrap();
            let identity = checked_file_identity(&copy, false, false).unwrap();
            assert_eq!(identity.size, expected.size);
            assert_eq!(identity.digest, expected.digest);
            assert_ne!(
                (identity.device, identity.inode),
                (expected.device, expected.inode)
            );
            assert_eq!(copied.len(), 1);
            assert_eq!(
                unsafe { libc::fcntl(source.as_raw_fd(), libc::F_GET_SEALS) },
                SEALS
            );
            assert_eq!(
                source.write_at(b"X", 0).unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            let mut wrong = requested_copy(b"/other", &source, false);
            wrong.expected.digest[0] ^= 1;
            assert!(copy_root_groups(&root, vec![wrong]).is_err());
            let mut wrong = requested_copy(b"/role", &source, false);
            wrong.executable = true;
            assert!(copy_root_groups(&root, vec![wrong]).is_err());
            let ordinary = tempfile::tempfile().unwrap();
            ordinary.write_all_at(b"captured copy", 0).unwrap();
            assert!(checked_file_identity(&ordinary, false, true).is_err());
            copy.write_at(b"X", 0).unwrap_err(); // actual retained copy is O_RDONLY
            assert_eq!(unsafe { libc::fchmod(copy.as_raw_fd(), 0o644) }, 0);
            let writable = File::options()
                .write(true)
                .open(root_dir.path().join("input"))
                .unwrap();
            writable.write_all_at(b"X", 0).unwrap();
            assert_eq!(unsafe { libc::fchmod(copy.as_raw_fd(), 0o444) }, 0);
            assert_ne!(
                checked_file_identity(&copy, false, false).unwrap().digest,
                expected.digest
            );
        }

        #[test]
        fn actual_readonly_root_backings_group_aliases_and_refuse_changed_owners() {
            if crate::app::test_isolation::rerun_alone() {
                return;
            }
            let inputs = data_inputs();
            let source =
                super::super::super::native_exec_inputs::seal_bytes(b"same bytes", InputRole::Data)
                    .unwrap();
            let distinct =
                super::super::super::native_exec_inputs::seal_bytes(b"same bytes", InputRole::Data)
                    .unwrap();
            let code = super::super::super::native_exec_inputs::seal_bytes(
                b"executable bytes",
                InputRole::Executable,
            )
            .unwrap();
            let mut additions = DeclaredRootAdditions::default();
            for (path, file) in [
                (b"/a".as_slice(), &source),
                (b"/b", &source),
                (b"/c", &distinct),
            ] {
                additions
                    .add_file(
                        RuntimeFile::new(
                            GuestPath::new(path.to_vec()).unwrap(),
                            file.as_fd(),
                            false,
                            FilePlacement::Additional,
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
            additions
                .add_file(
                    RuntimeFile::new(
                        GuestPath::new(b"/exec".to_vec()).unwrap(),
                        code.as_fd(),
                        true,
                        FilePlacement::Additional,
                    )
                    .unwrap(),
                )
                .unwrap();
            let expected = checked_file_identity(&source, false, true).unwrap();
            let mut plan = root_plan(inputs, additions).unwrap();
            let mut container = super::super::default_container(false).unwrap();
            plan.configure(&mut container).unwrap();
            let result: Result<(), String> = container
                .checked_run(|| {
                    let mut work = || -> Result<()> {
                        let prepared = unsafe { plan.materialize()? };
                        let a_path = GuestPath::new(b"/a".to_vec())?;
                        let a = prepared.backing(&a_path, expected)?.clone();
                        let b = prepared.backing(&GuestPath::new(b"/b".to_vec())?, expected)?;
                        let c = prepared.backing(
                            &GuestPath::new(b"/c".to_vec())?,
                            checked_file_identity(&distinct, false, true)?,
                        )?;
                        assert_eq!(a.identity(), b.identity());
                        assert_ne!(a.identity().inode, c.identity().inode);
                        assert_eq!(a.identity().digest, c.identity().digest);
                        assert_ne!(a.mount_id(), b.mount_id());
                        for backing in [&a, b, c] {
                            backing.verify()?;
                        }
                        // Exercise the same literal symlink helper used for
                        // declared aliases, without treating the alias itself
                        // as a separately registered source receipt.
                        let alias = GuestPath::new(b"/alias".to_vec())?;
                        create_link(&prepared.root, &alias, b"a")?;
                        let alias_fd = unsafe {
                            libc::openat(
                                prepared.root.as_raw_fd(),
                                c"alias".as_ptr(),
                                libc::O_RDONLY | libc::O_CLOEXEC,
                            )
                        };
                        if alias_fd < 0 {
                            return Err(std::io::Error::last_os_error().into());
                        }
                        let alias_file = unsafe { File::from_raw_fd(alias_fd) };
                        assert_eq!(
                            checked_file_identity(&alias_file, false, false)?,
                            a.identity()
                        );
                        assert!(prepared.backing(&alias, expected).is_err());
                        assert!(open_root_file(&prepared.root, b"/alias").is_err());
                        let executable = prepared.backing(
                            &GuestPath::new(b"/exec".to_vec())?,
                            checked_file_identity(&code, true, true)?,
                        )?;
                        executable.verify()?;
                        assert!(executable.executable());
                        assert_eq!(
                            raw_statvfs(executable.descriptor().as_raw_fd())?.f_flag
                                & libc::ST_NOEXEC,
                            0
                        );
                        let flags = raw_statvfs(a.descriptor().as_raw_fd())?.f_flag;
                        assert_eq!(
                            flags
                                & (libc::ST_RDONLY
                                    | libc::ST_NOSUID
                                    | libc::ST_NODEV
                                    | libc::ST_NOEXEC),
                            libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC
                        );
                        let mut wrong_source = expected;
                        wrong_source.inode ^= 1;
                        assert!(prepared.backing(&a_path, wrong_source).is_err());
                        assert!(
                            prepared
                                .backing(&GuestPath::new(b"/absent".to_vec())?, expected)
                                .is_err()
                        );
                        let readonly_write = a.0.backing.write_at(b"X", 0).unwrap_err();
                        assert_eq!(readonly_write.raw_os_error(), Some(libc::EBADF));
                        let mut wrong_mount = (*a.0).try_clone_for_test()?;
                        wrong_mount.mount_id ^= 1;
                        assert!(ReadonlyRootBacking(Arc::new(wrong_mount)).verify().is_err());
                        let mut wrong_namespace = (*a.0).try_clone_for_test()?;
                        wrong_namespace.namespace_identity.1 ^= 1;
                        assert!(
                            ReadonlyRootBacking(Arc::new(wrong_namespace))
                                .verify()
                                .is_err()
                        );
                        let parent = mkdir_parents(&prepared.root, b"/a")?;
                        let c_target =
                            CString::new(format!("/proc/self/fd/{}/c", parent.as_raw_fd()))?;
                        assert_eq!(
                            unsafe { libc::umount2(c_target.as_ptr(), libc::MNT_DETACH) },
                            0
                        );
                        assert_eq!(
                            unsafe { libc::unlinkat(parent.as_raw_fd(), c"c".as_ptr(), 0) },
                            0
                        );
                        let replacement = open_new_root_file(&prepared.root, b"/c", 0o444)?;
                        replacement.write_all_at(b"same bytes", 0)?;
                        drop(replacement);
                        assert!(c.verify().is_err()); // equal-byte replacement is a different owner
                        a.verify()?; // the separate same-source a/b group remains sound
                        let target =
                            CString::new(format!("/proc/self/fd/{}/a", parent.as_raw_fd()))?;
                        let mut atime_flags = 0;
                        for (observed, flag) in [
                            (libc::ST_NOATIME, libc::MS_NOATIME),
                            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
                            (ROOT_ST_RELATIME, libc::MS_RELATIME),
                        ] {
                            if flags & observed != 0 {
                                atime_flags |= flag;
                            }
                        }
                        let remount = |flags| -> Result<()> {
                            if unsafe {
                                libc::mount(
                                    std::ptr::null(),
                                    target.as_ptr(),
                                    std::ptr::null(),
                                    flags | atime_flags,
                                    std::ptr::null(),
                                )
                            } != 0
                            {
                                return Err(std::io::Error::last_os_error().into());
                            }
                            Ok(())
                        };
                        // Each refusal follows a real kernel policy/path mutation.
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_RDONLY
                                | libc::MS_NOSUID
                                | libc::MS_NODEV,
                        )?;
                        assert!(a.verify().is_err()); // missing noexec alone
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_RDONLY
                                | libc::MS_NOSUID
                                | libc::MS_NODEV
                                | libc::MS_NOEXEC,
                        )?;
                        a.verify()?;
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_NOSUID
                                | libc::MS_NODEV
                                | libc::MS_NOEXEC,
                        )?;
                        assert!(a.verify().is_err());
                        let writable =
                            open_root_file_with_flags(&prepared.root, b"/a", libc::O_WRONLY)?;
                        writable.write_all_at(b"X", 0)?;
                        drop(writable);
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_RDONLY
                                | libc::MS_NOSUID
                                | libc::MS_NODEV
                                | libc::MS_NOEXEC,
                        )?;
                        assert!(a.verify().is_err()); // corrupt destination survives restored policy
                        assert!(b.verify().is_err()); // physical a/b aliases share the changed bytes
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_NOSUID
                                | libc::MS_NODEV
                                | libc::MS_NOEXEC,
                        )?;
                        let writable =
                            open_root_file_with_flags(&prepared.root, b"/a", libc::O_WRONLY)?;
                        writable.set_len(1)?;
                        drop(writable);
                        remount(
                            libc::MS_BIND
                                | libc::MS_REMOUNT
                                | libc::MS_RDONLY
                                | libc::MS_NOSUID
                                | libc::MS_NODEV
                                | libc::MS_NOEXEC,
                        )?;
                        assert!(a.verify().is_err()); // actual truncation, separately restored mount policy
                        Ok(())
                    };
                    work().map_err(|error| format!("{error:#}"))
                })
                .unwrap();
            result.unwrap();
        }

        fn root_plan(
            inputs: Arc<HeldDynamicInputs>,
            mut additions: DeclaredRootAdditions,
        ) -> Result<DeclaredInputRoot> {
            if additions.common_group.is_none() {
                additions.capture_common_inputs()?;
            }
            DeclaredInputRoot::prepare(inputs, additions, &std::env::temp_dir())
        }

        fn data_inputs() -> Arc<HeldDynamicInputs> {
            let source = tempfile::tempdir().unwrap();
            std::fs::write(source.path().join("input"), b"sealed input").unwrap();
            let opened = OpenedGuestRoot::open(source.path()).unwrap();
            Arc::new(
                HeldDynamicInputs::capture_data_control(
                    &opened,
                    GuestPath::new(b"/input".to_vec()).unwrap(),
                )
                .unwrap(),
            )
        }

        #[test]
        fn verify_plans_retain_one_actual_common_group_owner() {
            let inputs = data_inputs();
            assert!(
                DeclaredInputRoot::prepare(
                    inputs.clone(),
                    DeclaredRootAdditions::default(),
                    &std::env::temp_dir(),
                )
                .is_err()
            );
            let mut additions = DeclaredRootAdditions::default();
            additions.capture_common_inputs().unwrap();
            assert!(additions.capture_common_inputs().is_err());
            let second_additions = additions.try_clone().unwrap();
            assert!(Arc::ptr_eq(
                additions.common_group.as_ref().unwrap(),
                second_additions.common_group.as_ref().unwrap(),
            ));
            let first =
                DeclaredInputRoot::prepare(inputs.clone(), additions, &std::env::temp_dir())
                    .unwrap();
            let second =
                DeclaredInputRoot::prepare(inputs, second_additions, &std::env::temp_dir())
                    .unwrap();
            let group = |plan: &DeclaredInputRoot| {
                plan.runtime_files()
                    .iter()
                    .find(|file| file.path().as_bytes() == b"/etc/group")
                    .unwrap()
                    .identity()
            };
            // Device/inode, size and SHA all match one actual sealed object;
            // equal generated text alone cannot satisfy this comparison.
            assert_eq!(group(&first), group(&second));
            assert_ne!(first.stage.path(), second.stage.path());
            assert_eq!(
                unsafe {
                    libc::fcntl(
                        first
                            .additions
                            .common_group
                            .as_ref()
                            .unwrap()
                            .descriptor()
                            .as_raw_fd(),
                        libc::F_GET_SEALS,
                    )
                },
                SEALS
            );
        }

        #[test]
        fn runtime_additions_require_real_seals_and_exact_executable_mode() {
            let ordinary = tempfile::NamedTempFile::new().unwrap();
            assert!(
                RuntimeFile::new(
                    GuestPath::new(b"/tool/config".to_vec()).unwrap(),
                    ordinary.as_file().as_fd(),
                    false,
                    FilePlacement::Additional
                )
                .is_err()
            );
            let sealed = super::super::super::native_exec_inputs::seal_bytes(
                b"runtime bytes",
                InputRole::Data,
            )
            .unwrap();
            assert!(
                RuntimeFile::new(
                    GuestPath::new(b"/tool/config".to_vec()).unwrap(),
                    sealed.as_fd(),
                    true,
                    FilePlacement::Additional
                )
                .is_err()
            );
            let actual = RuntimeFile::new(
                GuestPath::new(b"/tool/config".to_vec()).unwrap(),
                sealed.as_fd(),
                false,
                FilePlacement::Additional,
            )
            .unwrap();
            let cloned = actual.try_clone().unwrap();
            assert_eq!(actual.identity(), cloned.identity());
            assert_ne!(
                actual.descriptor().as_raw_fd(),
                cloned.descriptor().as_raw_fd()
            );
        }

        #[test]
        fn root_plan_refuses_duplicate_files_and_unenrolled_interpreter_replacement() {
            let inputs = data_inputs();
            let sealed = super::super::super::native_exec_inputs::seal_bytes(
                b"bootstrap",
                InputRole::Executable,
            )
            .unwrap();
            let replacement = RuntimeFile::new(
                GuestPath::new(b"/loader".to_vec()).unwrap(),
                sealed.as_fd(),
                true,
                FilePlacement::InterpreterReplacement,
            )
            .unwrap();
            let mut additions = DeclaredRootAdditions::default();
            additions.add_file(replacement).unwrap();
            assert!(root_plan(inputs.clone(), additions).is_err());
            let mut additions = DeclaredRootAdditions::default();
            additions
                .add_file(
                    RuntimeFile::new(
                        GuestPath::new(b"/input".to_vec()).unwrap(),
                        sealed.as_fd(),
                        true,
                        FilePlacement::Additional,
                    )
                    .unwrap(),
                )
                .unwrap();
            assert!(root_plan(inputs, additions).is_err());
        }

        #[test]
        fn root_setup_refuses_parent_materialization_and_duplicate_configuration() {
            fn requires_send_sync<T: Send + Sync>() {}
            requires_send_sync::<GuestDeclaredRootSetup>();
            let mut plan = root_plan(data_inputs(), DeclaredRootAdditions::default()).unwrap();
            let mut container = super::super::default_container(false).unwrap();
            assert!(unsafe { plan.materialize() }.is_err());
            plan.configure(&mut container).unwrap();
            assert!(plan.configure(&mut container).is_err());
            // The host staging directory has not been covered by the actual
            // child tmpfs. Data/configuration alone cannot manufacture a root.
            assert!(unsafe { plan.materialize() }.is_err());
            assert!(unsafe { plan.materialize() }.is_err());
        }

        #[test]
        fn actual_native_endpoints_survive_declared_root_mount_namespace() {
            use std::os::unix::fs::FileTypeExt;
            use std::os::unix::net::UnixListener;

            if crate::app::test_isolation::rerun_alone() {
                return;
            }
            use super::super::super::native_exec_run::NativeEndpoints;

            fn socket_view(path: &Path) -> (u64, u64, u32, libc::c_ulong) {
                let path = CString::new(path.as_os_str().as_bytes()).unwrap();
                let raw = unsafe {
                    libc::open(
                        path.as_ptr(),
                        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                assert!(
                    raw >= 0,
                    "socket open failed: {}",
                    std::io::Error::last_os_error()
                );
                let fd = unsafe { File::from_raw_fd(raw) };
                let metadata = fd.metadata().unwrap();
                assert!(metadata.file_type().is_socket());
                let mut view = std::mem::MaybeUninit::<libc::statvfs>::uninit();
                assert_eq!(
                    unsafe { libc::fstatvfs(fd.as_raw_fd(), view.as_mut_ptr()) },
                    0
                );
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.mode() & libc::S_IFMT,
                    unsafe { view.assume_init() }.f_flag,
                )
            }

            // Use actual endpoint binding and root planning. The long lexical
            // source path cannot be an AF_UNIX bind spelling; the real binder
            // must retain its short procfd spelling without using it as a
            // child-namespace mount source. No native Tool or memfd file bind
            // is exercised: this control stops at the actual setup boundary.
            let backing = tempfile::Builder::new()
                .prefix(&format!("native-endpoint-{}", "x".repeat(120)))
                .tempdir()
                .unwrap();
            let endpoints = NativeEndpoints::bind(backing.path()).unwrap();
            let socket_directory = std::fs::read_dir(backing.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .as_bytes()
                        .starts_with(b"native-sockets-")
                })
                .unwrap();
            let rpc = socket_directory.join("rpc.sock");
            let unix_address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            assert!(rpc.as_os_str().as_bytes().len() >= unix_address.sun_path.len());
            let short_stats = reverie_inguest::initial_image_stats::initial_image_stats_endpoint(
                Path::new("/run/rpc.sock"),
            )
            .unwrap();
            let stats = socket_directory.join(short_stats.file_name().unwrap());
            let sources = [
                (Endpoint::Rpc, rpc.clone()),
                (Endpoint::Statistics, stats),
                (Endpoint::Provision, socket_directory.join("provision.sock")),
            ];
            let mut additions = DeclaredRootAdditions::default();
            additions.capture_common_inputs().unwrap();
            endpoints.add_to(&mut additions).unwrap();
            assert_eq!(additions.endpoints.len(), 3);
            let expected = sources.map(|(kind, source)| {
                let identity = socket_view(&source);
                let (_, _, device, inode) = additions
                    .endpoints
                    .iter()
                    .find(|(candidate, _, _, _)| *candidate == kind)
                    .unwrap();
                assert_eq!((identity.0, identity.1), (*device, *inode));
                (kind, identity)
            });
            let inputs = data_inputs();
            let mut plan = DeclaredInputRoot::prepare(
                inputs.clone(),
                additions.try_clone().unwrap(),
                backing.path(),
            )
            .unwrap();
            let namespace = std::fs::metadata("/proc/self/ns/mnt").unwrap();
            let parent_namespace = (namespace.dev(), namespace.ino());
            let mut container = super::super::default_container(false).unwrap();
            plan.configure(&mut container).unwrap();
            container
                .checked_run(|| {
                    let namespace = std::fs::metadata("/proc/self/ns/mnt").unwrap();
                    assert_ne!((namespace.dev(), namespace.ino()), parent_namespace);
                    for (kind, source) in expected {
                        let actual = socket_view(&plan.stage.path().join(&kind.path()[1..]));
                        assert_eq!(
                            (actual.0, actual.1, actual.2),
                            (source.0, source.1, source.2)
                        );
                        assert_eq!(
                            actual.3,
                            source.3
                                | libc::ST_RDONLY
                                | libc::ST_NOSUID
                                | libc::ST_NODEV
                                | libc::ST_NOEXEC,
                        );
                    }
                    for (_, pin, _, _) in &plan.additions.endpoints {
                        pin.retire().unwrap();
                    }
                    plan.stage_pin.retire().unwrap();
                })
                .unwrap();
            // Actual wait/reap has completed. A new socket at the same lexical
            // name must still be refused before the child workload, rather
            // than gaining admission from the retained directory alone.
            let mut replaced =
                DeclaredInputRoot::prepare(inputs, additions, backing.path()).unwrap();
            std::fs::rename(&rpc, socket_directory.join("held-rpc.sock")).unwrap();
            let directory = File::open(&socket_directory).unwrap();
            let short_rpc = format!("/proc/self/fd/{}/rpc.sock", directory.as_raw_fd());
            let _replacement = UnixListener::bind(&short_rpc).unwrap();
            let mut container = super::super::default_container(false).unwrap();
            replaced.configure(&mut container).unwrap();
            match container
                .checked_run(|| -> () { panic!("replacement endpoint reached workload") })
            {
                Err(reverie::process::RunError::Spawn(error)) => {
                    assert_eq!(error.context(), reverie::process::Context::Mount);
                    assert_eq!(
                        std::io::Error::from(error).raw_os_error(),
                        Some(libc::ESTALE)
                    );
                }
                other => panic!("expected exact endpoint replacement refusal, received {other:?}"),
            }
            drop(endpoints);
        }

        #[test]
        fn actual_common_container_materializes_readonly_data_and_same_task_proc() {
            if crate::app::test_isolation::rerun_alone() {
                return;
            }
            // Filesystem component only: no Tool installation/native filter,
            // InstalledExecDomain or native exec success is represented here.
            // Init builds the graph; a real forked guest child binds its proc.
            let inputs = data_inputs();
            let mut plan = root_plan(inputs.clone(), DeclaredRootAdditions::default()).unwrap();
            let mut container = super::super::default_container(false).unwrap();
            plan.configure(&mut container).unwrap();
            let result: Result<(i32, i32, [u8; 8]), String> = container
                .checked_run(|| {
                    let mut work = || -> Result<_> {
                        let mut prepared = unsafe { plan.materialize()? };
                        assert_ne!(prepared.mount_id(), 0);
                        let setup_pid = unsafe { libc::getpid() };
                        let mut guest = prepared.prepare_guest_setup(Path::new("/work"))?;
                        assert!(prepared.prepare_guest_setup(Path::new("/work")).is_err());
                        let mut pair = [-1; 2];
                        if unsafe { libc::pipe2(pair.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                            return Err(std::io::Error::last_os_error().into());
                        }
                        let read = unsafe { File::from_raw_fd(pair[0]) };
                        let write = unsafe { File::from_raw_fd(pair[1]) };
                        let pid = unsafe { libc::fork() };
                        if pid < 0 {
                            return Err(std::io::Error::last_os_error().into());
                        }
                        if pid == 0 {
                            // The production operation itself uses no allocation.
                            // Raw fixture observations execute only after it returns.
                            let mut check = || -> std::io::Result<()> {
                                let receipt = unsafe { guest.bind_and_enter()? };
                                if receipt.visible_pid() != unsafe { libc::getpid() }
                                    || receipt.visible_pid() == setup_pid
                                    || receipt.namespace() != prepared.namespace()
                                    || receipt.device() != prepared.device()
                                    || receipt.inode() != prepared.inode()
                                    || receipt.mount_id() != prepared.mount_id()
                                {
                                    return Err(raw_refusal());
                                }
                                assert_eq!(
                                    unsafe { guest.bind_and_enter() }
                                        .err()
                                        .unwrap()
                                        .raw_os_error(),
                                    Some(libc::EINVAL)
                                );
                                let mut actual_cwd = [0u8; 32];
                                if unsafe {
                                    libc::getcwd(actual_cwd.as_mut_ptr().cast(), actual_cwd.len())
                                }
                                .is_null()
                                    || &actual_cwd[..6] != b"/work\0"
                                {
                                    return Err(raw_refusal());
                                }
                                let input = unsafe {
                                    libc::open(c"/input".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
                                };
                                if input < 0 {
                                    return Err(std::io::Error::last_os_error());
                                }
                                let input = unsafe { File::from_raw_fd(input) };
                                let mut bytes = [0; 32];
                                let n = unsafe {
                                    libc::read(
                                        input.as_raw_fd(),
                                        bytes.as_mut_ptr().cast(),
                                        bytes.len(),
                                    )
                                };
                                if n != 12 || &bytes[..12] != b"sealed input" {
                                    return Err(raw_refusal());
                                }
                                let denied = unsafe {
                                    libc::open(c"/input".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC)
                                };
                                if denied >= 0 {
                                    unsafe {
                                        libc::close(denied);
                                    }
                                    return Err(raw_refusal());
                                }
                                if std::io::Error::last_os_error().raw_os_error()
                                    != Some(libc::EROFS)
                                {
                                    return Err(raw_refusal());
                                }
                                let scratch = unsafe {
                                    libc::open(
                                        c"/tmp/scratch".as_ptr(),
                                        libc::O_WRONLY
                                            | libc::O_CREAT
                                            | libc::O_EXCL
                                            | libc::O_CLOEXEC,
                                        0o600,
                                    )
                                };
                                if scratch < 0 {
                                    return Err(std::io::Error::last_os_error());
                                }
                                let scratch = unsafe { File::from_raw_fd(scratch) };
                                if unsafe {
                                    libc::write(scratch.as_raw_fd(), b"scratch".as_ptr().cast(), 7)
                                } != 7
                                {
                                    return Err(raw_refusal());
                                }
                                let status = unsafe {
                                    libc::open(
                                        c"/proc/self/status".as_ptr(),
                                        libc::O_RDONLY | libc::O_CLOEXEC,
                                    )
                                };
                                if status < 0 {
                                    return Err(std::io::Error::last_os_error());
                                }
                                let status = unsafe { File::from_raw_fd(status) };
                                let mut text = [0u8; 4096];
                                let n = unsafe {
                                    libc::read(
                                        status.as_raw_fd(),
                                        text.as_mut_ptr().cast(),
                                        text.len(),
                                    )
                                };
                                if n <= 0 {
                                    return Err(raw_refusal());
                                }
                                let mut expected = RawPath::new();
                                expected.push(b"Pid:\t")?;
                                expected.number(receipt.visible_pid() as u32)?;
                                expected.push(b"\n")?;
                                if !text[..n as usize]
                                    .windows(expected.len)
                                    .any(|row| row == expected.as_bytes())
                                {
                                    return Err(raw_refusal());
                                }
                                for alias in [c"/proc/self/status", c"/proc/thread-self/status"] {
                                    let fd = unsafe {
                                        libc::open(alias.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
                                    };
                                    if fd < 0 {
                                        return Err(std::io::Error::last_os_error());
                                    }
                                    drop(unsafe { File::from_raw_fd(fd) });
                                }
                                let missing = unsafe {
                                    libc::open(
                                        c"/usr/bin/unlisted".as_ptr(),
                                        libc::O_RDONLY | libc::O_CLOEXEC,
                                    )
                                };
                                if missing >= 0 {
                                    unsafe {
                                        libc::close(missing);
                                    }
                                    return Err(raw_refusal());
                                }
                                if std::io::Error::last_os_error().raw_os_error()
                                    != Some(libc::ENOENT)
                                {
                                    return Err(raw_refusal());
                                }
                                let mut packet = [0u8; 8];
                                packet[..4].copy_from_slice(&receipt.visible_pid().to_ne_bytes());
                                packet[4..].copy_from_slice(b"PASS");
                                if unsafe {
                                    libc::write(
                                        write.as_raw_fd(),
                                        packet.as_ptr().cast(),
                                        packet.len(),
                                    )
                                } != packet.len() as isize
                                {
                                    return Err(raw_refusal());
                                }
                                Ok(())
                            };
                            let code = if check().is_ok() { 0 } else { 96 };
                            unsafe {
                                libc::_exit(code);
                            }
                        }
                        drop(write);
                        let mut status = 0;
                        if unsafe { libc::waitpid(pid, &mut status, 0) } != pid || status != 0 {
                            bail!("actual guest root child {pid} failed: wait={status:#x}");
                        }
                        let mut packet = [0u8; 8];
                        use std::io::Read;
                        (&read).read_exact(&mut packet)?;
                        Ok((setup_pid, pid, packet))
                    };
                    work().map_err(|error| format!("{error:#}"))
                })
                .unwrap();
            let (setup_pid, pid, packet) = result.unwrap();
            assert_eq!(setup_pid, 1);
            assert!(pid > setup_pid);
            assert_eq!(i32::from_ne_bytes(packet[..4].try_into().unwrap()), pid);
            assert_eq!(&packet[4..], b"PASS");
            inputs.recheck().unwrap();
        }
    }
}

/// A [`default_container`] hardened with the deterministic identity mounts
/// (frozen `/etc/group`, hidden nscd cache) that `run` mode applies. Replay
/// uses this so guest NSS resolution matches `run` and does not reach
/// nondeterministic host identity state. The returned [`IdentityGuard`] must be
/// held until after `Container::run` returns.
pub(super) fn deterministic_container() -> Result<(Container, IdentityGuard), Error> {
    let mut container = default_container(true)?;
    let (mounts, identity_guard) = identity_hardening_mounts(None)?;
    container.mounts(mounts.iter().map(|planned| planned.mount.clone()));
    Ok((container, identity_guard))
}

/// Tie the container's init process to the lifetime of the `hermit` process
/// that created it.
///
/// [`Container::run`] forks the process that carries the guest into a fresh PID
/// namespace, so that process is PID 1 *of that namespace*. Linux gives a
/// namespace init the same protection it gives the system init: a signal whose
/// disposition is `SIG_DFL` is discarded rather than delivered, even when the
/// sender is in an ancestor namespace. Only `SIGKILL` and `SIGSTOP` from an
/// ancestor still get through.
///
/// That is why an external deadline could not end a hung run. `timeout N`
/// sends `SIGTERM` to the process group; the outer `hermit` process obeys it
/// and dies, the init process discards it, `timeout` sees its own direct child
/// gone and exits 124 without ever escalating, and the init process is
/// reparented to host PID 1 and keeps running. `timeout --kill-after` does not
/// help, because the escalation is conditioned on that already-dead direct
/// child. Three runs survived this way for more than 45 hours and filled the
/// filesystem.
///
/// `PR_SET_PDEATHSIG` closes that hole from inside: when the thread that forked
/// this process exits, the kernel sends us `SIGKILL`, which is precisely one of
/// the two signals a namespace init cannot ignore. Every existing caller keeps
/// working and no exit code changes, which is why this lives here rather than
/// in each of the ~20 scripts that wrap `hermit` in `timeout`.
///
/// Reverie uses the same idiom for exec'd untraced members in
/// `safeptrace/src/notifier.rs`.
///
/// If the parent died between the fork and this call, no death signal will
/// ever arrive, so the callers check right after it whether the parent is
/// already gone. A parent that crossed `--max-log-bytes` set the shared
/// crossing bit before it exited 123 (`exit_if_log_cap_already_crossed`, which
/// carries the ordering argument). A parent that died for any other reason in
/// the window (killed from outside, OOM, a crash) is seen through the pidfd it
/// opened for itself before it forked (`exit_if_parent_already_gone`). The
/// usual `getppid()` guard is unavailable here, because inside a new PID
/// namespace the out-of-namespace parent is not mapped and `getppid()` reports
/// 0 whether or not it is alive. Under load that window, container setup
/// between the clone and this call, was long enough for an outright SIGKILL of
/// the hermit CLI to land in it: 2 of 180 runs of
/// `container_init_dies_with_the_hermit_process_that_forked_it` on 4 loaded
/// CPUs (2026-10-16), each leaving the init and its guest running.
fn arm_parent_death_signal() -> Result<(), Error> {
    // SAFETY: `PR_SET_PDEATHSIG` only sets the calling thread's parent-death
    // signal attribute. It reads and writes no caller memory, and the remaining
    // arguments are ignored for this option.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } == -1 {
        return Err(std::io::Error::last_os_error()).context(
            "Failed to arm the container init parent-death signal \
             (prctl(PR_SET_PDEATHSIG, SIGKILL)); refusing to start a guest that \
             an expiring deadline could not then kill",
        );
    }
    Ok(())
}

/// The signals whose default action is to terminate the process and which a
/// supervisor, a shell, or a terminal actually sends when it wants a run to
/// stop. Every one of them is discarded by the kernel while the container init
/// leaves it at `SIG_DFL`, so all three are dead letters today: `SIGTERM` from
/// a deadline, `SIGINT` from Ctrl-C, and `SIGHUP` when the owning terminal or
/// agent session goes away.
const CONTAINER_INIT_STOP_SIGNALS: [Signal; 3] = [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP];

/// Terminate the container init on a stop signal.
///
/// The exit code is the conventional `128 + signo` a shell reports for a
/// process killed by that signal, rather than a genuine signalled wait status,
/// because a namespace init cannot produce the latter. The usual way to honour
/// a signal faithfully -- restore `SIG_DFL`, unblock, re-raise -- is measurably
/// unavailable here: a plain process dies from that sequence with
/// `WIFSIGNALED` set, but a namespace init survives it, because a self-sent
/// signal does not come from an ancestor namespace and so is discarded exactly
/// like the original. Reporting `128 + signo` is the closest honest
/// approximation available.
///
/// Exiting is a complete teardown, not just this process leaving: the kernel
/// `SIGKILL`s every remaining member of a PID namespace whose init exits, so
/// the guest goes with it instead of being orphaned into a namespace with no
/// init.
extern "C" fn on_container_init_stop_signal(signal: libc::c_int) {
    // SAFETY: `_exit` is async-signal-safe and is the only thing this handler
    // does. It deliberately skips destructors: there is nothing in this process
    // whose cleanup is worth blocking a requested shutdown on, and the
    // caller-side guards live in the parent process.
    unsafe { libc::_exit(128 + signal) }
}

/// Make the container init answer the signals a supervisor actually sends.
///
/// [`arm_parent_death_signal`] handles the case where the `hermit` process
/// dies. This handles the case where it does not: a `SIGTERM` aimed at the run
/// itself, a Ctrl-C, or a `SIGHUP` when the session ends. The kernel discards
/// those only while the disposition is `SIG_DFL`; installing any handler at all
/// is what makes them deliverable to a namespace init, so this both restores
/// the expected behaviour and gives hermit a place to shut a run down on
/// purpose rather than being shot.
///
/// The inherited signal mask matters as much as the disposition. A blocked
/// signal stays pending forever and the handler never runs, which would leave
/// the same silent no-op with a handler installed to suggest otherwise, so the
/// mask is cleared for these three. `record_start.rs` learned the same lesson
/// about `SIGALRM`.
///
/// This runs only after Reverie has set up the container. Until then the init
/// relies on the [`ContainerInitStopSignalBridge`] it inherited at clone.
fn install_container_init_stop_handlers() -> Result<(), Error> {
    let action = SigAction::new(
        SigHandler::Handler(on_container_init_stop_signal),
        SaFlags::empty(),
        SigSet::empty(),
    );

    let mut unblock = SigSet::empty();
    for signal in CONTAINER_INIT_STOP_SIGNALS {
        // SAFETY: the handler performs only `_exit`, which is
        // async-signal-safe, and the action outlives the call.
        unsafe { sigaction(signal, &action) }
            .with_context(|| format!("Failed to install the container init {signal} handler"))?;
        unblock.add(signal);
    }

    unblock
        .thread_unblock()
        .context("Failed to unblock the container init stop signals")?;

    Ok(())
}

/// The pid of the process that installed a [`ContainerInitStopSignalBridge`].
///
/// [`bridge_container_init_stop_signal`] compares it with `getpid()` to tell
/// the `hermit` process, which installed the bridge, apart from a container init
/// that inherited it at clone. A container init with its own PID namespace sees
/// itself as PID 1, and one without sees its own host PID, so neither matches
/// unless the `hermit` process is itself PID 1; see
/// [`ContainerInitStopSignalBridge::install`] for that case.
static STOP_SIGNAL_BRIDGE_HOLDER: AtomicI32 = AtomicI32::new(0);

/// The stop-signal disposition the `hermit` process holds while it clones a
/// container init. See [`ContainerInitStopSignalBridge`].
///
/// In the container init this is [`on_container_init_stop_signal`]: exit
/// `128 + signo`, and so take the namespace down with it.
///
/// In the `hermit` process it reproduces `SIG_DFL`. It restores the default
/// disposition, unblocks the signal and raises it again, so the process dies
/// from the signal with the same wait status it would have had without the
/// bridge. If the `hermit` process is itself a namespace init, the kernel
/// discards the raised signal exactly as it would have discarded the original,
/// and the handler returns.
extern "C" fn bridge_container_init_stop_signal(signal: libc::c_int) {
    // SAFETY: getpid(2) is async-signal-safe, and so is a lock-free atomic load.
    if unsafe { libc::getpid() } != STOP_SIGNAL_BRIDGE_HOLDER.load(Ordering::Relaxed) {
        // Does not return.
        on_container_init_stop_signal(signal);
    }
    // SAFETY: sigaction(2), sigemptyset(3), sigaddset(3), sigprocmask(2) and
    // raise(3) are async-signal-safe, and every pointer passed refers to a local
    // that outlives the call.
    unsafe {
        let mut default: libc::sigaction = std::mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(signal, &default, std::ptr::null_mut());
        let mut unblock: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut unblock);
        libc::sigaddset(&mut unblock, signal);
        libc::sigprocmask(libc::SIG_UNBLOCK, &unblock, std::ptr::null_mut());
        libc::raise(signal);
    }
}

/// The action currently installed for `signal`, read without changing it.
fn current_signal_action(signal: Signal) -> Result<libc::sigaction, Error> {
    // SAFETY: a null new action makes sigaction(2) a pure query, and `current`
    // is a correctly sized out-parameter that is read only on success.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(signal as libc::c_int, std::ptr::null(), &mut current) } == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Failed to read the {signal} disposition"));
    }
    Ok(current)
}

/// Stop signals aimed at a container init before it arms its own handlers.
///
/// [`install_container_init_stop_handlers`] runs as the first statement of the
/// container closure. Reverie calls that closure only after it has set up the
/// container: identity maps, mounts, the root change and the new `/proc`. The
/// container init is a PID-namespace init from the moment `clone` returns, and
/// it is visible in `/proc` from then on. For that whole setup window it has
/// whatever disposition it inherited from `hermit`, which is normally
/// `SIG_DFL`, so a `SIGTERM`, `SIGINT` or `SIGHUP` aimed at it is discarded by
/// the kernel at send time. The handler installed a moment later cannot recover
/// a signal that was never queued, so the run keeps going as if nobody had
/// asked it to stop.
///
/// Measured before this guard existed, with a probe that signalled each run's
/// init as soon as it appeared in `/proc`: 12 of 60 signals were sent while
/// `/proc` still showed no handler, and 9 of those 12 were lost (the init was
/// still running 3 seconds later). None of the other 48 was lost. With the guard
/// in place, none of 60 was lost. The integration test
/// `container_init_honours_signals_aimed_at_it_directly` failed this way 6 times
/// in one batch of 360 runs on a loaded host, and none in another.
///
/// No hermit code runs in the container init before Reverie's setup, so the
/// disposition has to be in place when it is created. This guard installs
/// [`bridge_container_init_stop_signal`] in the `hermit` process around the
/// clone, and the new init inherits it. Reverie's setup leaves these
/// dispositions alone: it clears the signal mask and resets only `SIGPIPE`.
/// The container init then replaces the bridge with its own handler.
///
/// Only `SIG_DFL` dispositions are bridged. The bridge reproduces the default
/// action in the `hermit` process exactly, but it cannot reproduce `SIG_IGN`
/// without turning an ignored signal into an interrupted system call, and a
/// handler someone installed deliberately is not ours to replace. A stop signal
/// that `hermit` itself ignores, such as `SIGHUP` under `nohup`, therefore
/// stays discarded until the container init arms.
///
/// Holding a mask instead of a handler would not work. The container init would
/// queue a blocked signal, but Reverie's setup unblocks everything before the
/// handler exists, and the kernel then discards a signal that is still at
/// `SIG_DFL` or `SIG_IGN`. Blocking the signals would also defer a `SIGTERM`
/// aimed at `hermit` itself for the whole run.
#[must_use = "the bridge is removed when this guard is dropped"]
pub(super) struct ContainerInitStopSignalBridge {
    /// Which entries of [`CONTAINER_INIT_STOP_SIGNALS`] this guard bridged.
    bridged: [bool; CONTAINER_INIT_STOP_SIGNALS.len()],
    /// The exact `sa_sigaction` value this guard installed. Drop compares the
    /// current action with this value rather than taking the function's
    /// address again, because Rust does not promise that one function has only
    /// one address.
    handler: libc::sighandler_t,
}

impl ContainerInitStopSignalBridge {
    /// Bridge every stop signal that is currently at `SIG_DFL`.
    ///
    /// Call this in the thread that clones the container init, immediately
    /// before the clone. The query and the install are not one atomic step, so
    /// this relies on the requirement Container already places on its caller:
    /// no other thread is running, or only one that takes no lock, allocates
    /// nothing and leaves signal dispositions alone, as the memory budget's
    /// watchdog of analyze and bisect does (`analyze/memory.rs`).
    pub(super) fn install() -> Result<Self, Error> {
        let handler: extern "C" fn(libc::c_int) = bridge_container_init_stop_signal;
        let mut guard = Self {
            bridged: [false; CONTAINER_INIT_STOP_SIGNALS.len()],
            handler: handler as libc::sighandler_t,
        };
        // SAFETY: getpid(2) has no preconditions.
        let holder = unsafe { libc::getpid() };
        if holder == 1 {
            // The container init with its own PID namespace would also see
            // itself as PID 1, so the bridge could not tell the two processes
            // apart. The bridge stays out of the way here, and the container
            // init behaves as it did before the bridge existed. A `hermit` that
            // is PID 1 is a namespace init, so the kernel discards these signals
            // for it in any case.
            return Ok(guard);
        }
        STOP_SIGNAL_BRIDGE_HOLDER.store(holder, Ordering::Relaxed);

        // SAFETY: an all-zero sigaction is a valid value.
        let mut bridge: libc::sigaction = unsafe { std::mem::zeroed() };
        bridge.sa_sigaction = guard.handler;
        bridge.sa_flags = libc::SA_RESTART;
        // SAFETY: sigemptyset(3) and sigaddset(3) only write the mask they are
        // given, which is a field of the local above.
        unsafe {
            libc::sigemptyset(&mut bridge.sa_mask);
            for signal in CONTAINER_INIT_STOP_SIGNALS {
                libc::sigaddset(&mut bridge.sa_mask, signal as libc::c_int);
            }
        }
        for (index, signal) in CONTAINER_INIT_STOP_SIGNALS.into_iter().enumerate() {
            if current_signal_action(signal)?.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            // SAFETY: in the container init the handler performs only `_exit`.
            // In this process it performs only the async-signal-safe calls
            // listed in its body. `bridge` outlives the call.
            if unsafe { libc::sigaction(signal as libc::c_int, &bridge, std::ptr::null_mut()) }
                == -1
            {
                return Err(std::io::Error::last_os_error()).with_context(|| {
                    format!("Failed to install the container init {signal} bridge")
                });
            }
            guard.bridged[index] = true;
        }
        Ok(guard)
    }
}

impl Drop for ContainerInitStopSignalBridge {
    fn drop(&mut self) {
        let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        for (index, signal) in CONTAINER_INIT_STOP_SIGNALS.into_iter().enumerate() {
            if !self.bridged[index] {
                continue;
            }
            // Undo only our own bridge. The handler may already have restored
            // `SIG_DFL`, and any other action was installed after us on purpose.
            let still_bridged = current_signal_action(signal)
                .is_ok_and(|current| current.sa_sigaction == self.handler);
            if still_bridged {
                // SAFETY: restoring the default action installs no handler.
                let _ = unsafe { sigaction(signal, &default) };
            }
        }
    }
}

/// Test-only: hold a freshly cloned container init before it arms its guards,
/// so a test can aim a stop signal at an init that does not yet have its own
/// handlers.
///
/// Without this the window is well under a millisecond to a few milliseconds of
/// container setup, and an integration test lands in it only by chance: 6 times
/// in one batch of 360 runs on a loaded host, and none in another.
/// [`CONTAINER_INIT_ARMING_STALL`] is longer than any budget that test
/// waits for, so a signal sent within those budgets is necessarily sent, and
/// acted on, before the container init installed anything itself.
///
/// This is keyed off an environment variable rather than `cfg(test)` for the
/// same reason as `run_timeout::stall_the_unwind_if_asked`: the bridge lives in
/// the shipped binary and must be exercised there. The variable is read in the
/// container init from the `hermit` process's environment, never from the
/// guest's.
pub(super) fn stall_container_init_before_arming_if_asked() {
    if std::env::var_os(CONTAINER_INIT_ARMING_STALL_ENV).as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    // Rename the thread for the length of the stall, so the test can see that
    // the init really is waiting here, rather than inferring it from timing or
    // passing against a binary that ignores the variable.
    let mut name = [0u8; 16];
    // SAFETY: PR_GET_NAME writes at most 16 bytes, including the terminator,
    // into `name`; PR_SET_NAME reads a NUL-terminated string of at most 16.
    unsafe {
        libc::prctl(libc::PR_GET_NAME, name.as_mut_ptr());
        libc::prctl(libc::PR_SET_NAME, c"unarmed-init".as_ptr());
    }
    // The stall ends early if the parent exits, so a test can place the
    // parent's death in this window without waiting out the whole stall.
    wait_for_parent_exit(CONTAINER_INIT_ARMING_STALL);
    // SAFETY: as above; `name` is still NUL-terminated.
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
}

/// A pidfd for this hermit process, opened in `main` before anything can fork,
/// with the device and inode it had then. Every container init this process
/// forks inherits the descriptor (it is closed only at exec), so the init can
/// tell whether the process that forked it is still alive: a pidfd becomes
/// readable once its process has exited. `None` when the kernel has no
/// `pidfd_open` (before Linux 5.3); the death signal is then all there is.
static PARENT_PIDFD: OnceLock<Option<(OwnedFd, u64, u64)>> = OnceLock::new();

/// Open [`PARENT_PIDFD`]. Called from `main` before anything can fork.
pub(super) fn open_parent_pidfd_for_container_inits() {
    PARENT_PIDFD.get_or_init(|| {
        // SAFETY: `pidfd_open` takes a pid and flags and touches no caller
        // memory. The descriptor it returns is close-on-exec.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` was just returned by `pidfd_open` and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        let (dev, ino) = fd_identity(fd.as_raw_fd())?;
        Some((fd, dev, ino))
    });
}

/// The device and inode of `fd`, by `fstat`, which is async-signal-safe.
fn fd_identity(fd: libc::c_int) -> Option<(u64, u64)> {
    // SAFETY: an all-zero `stat` is a valid value for `fstat` to overwrite.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `stat` is a valid, writable `struct stat`.
    (unsafe { libc::fstat(fd, &mut stat) } == 0).then_some((stat.st_dev, stat.st_ino))
}

/// The inherited [`PARENT_PIDFD`], if this process still holds that very file.
fn inherited_parent_pidfd() -> Option<libc::c_int> {
    let (fd, dev, ino) = PARENT_PIDFD.get()?.as_ref()?;
    let fd = fd.as_raw_fd();
    (fd_identity(fd) == Some((*dev, *ino))).then_some(fd)
}

/// Wait up to `timeout` for the process that forked this one to exit, and say
/// whether it has. Without an inherited pidfd it cannot tell: it waits the
/// whole `timeout` and says no. Async-signal-safe: `fstat`, `poll` and
/// `nanosleep` only.
fn wait_for_parent_exit(timeout: std::time::Duration) -> bool {
    let Some(fd) = inherited_parent_pidfd() else {
        let pause = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        // SAFETY: `pause` is a valid `timespec`; the remainder is not wanted.
        unsafe { libc::nanosleep(&pause, std::ptr::null_mut()) };
        return false;
    };
    let mut ready = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid `pollfd`.
    (unsafe { libc::poll(&mut ready, 1, millis) } == 1) && ready.revents & libc::POLLIN != 0
}

/// Exit now if the hermit process that forked this container init has already
/// exited. Called right after `prctl(PR_SET_PDEATHSIG)`: a parent that died
/// before that call will never deliver the signal, and nothing else would end
/// this init or the guest it is about to start. The exit status is the
/// `128 + SIGKILL` a shell reports for the death signal that never came; a
/// namespace init cannot be killed by a signal it sends itself.
///
/// Async-signal-safe (`fstat`, `poll`, `_exit`), so it is sound in `pre_exec`.
pub(super) fn exit_if_parent_already_gone() {
    if wait_for_parent_exit(std::time::Duration::ZERO) {
        // SAFETY: `_exit` has no preconditions and is async-signal-safe.
        unsafe { libc::_exit(128 + libc::SIGKILL) }
    }
}

/// See [`stall_container_init_before_arming_if_asked`].
pub(super) const CONTAINER_INIT_ARMING_STALL_ENV: &str =
    "HERMIT_INTERNAL_STALL_CONTAINER_INIT_BEFORE_ARMING";

/// See [`stall_container_init_before_arming_if_asked`]. The integration test
/// `container_init_honours_signals_sent_before_it_arms` copies this value and
/// the thread name the stall sets.
pub(super) const CONTAINER_INIT_ARMING_STALL: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Set inside a container init by [`exit_init_after_publication`].
static EXIT_AFTER_PUBLICATION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Called by work running in a container init that leaves a thread behind (a
/// detached stdin reader that may stay blocked): the init exits as soon as its
/// result is published instead of waiting for that thread, with the status
/// the init returns anyway. Each init is its own process, so this never
/// affects the caller.
pub(super) fn exit_init_after_publication() {
    EXIT_AFTER_PUBLICATION.store(true, Ordering::Release);
}

/// Whether [`exit_init_after_publication`] was called in this process.
pub(super) fn exits_init_after_publication() -> bool {
    EXIT_AFTER_PUBLICATION.load(Ordering::Acquire)
}

/// Arm both container-init guards. Call this as the FIRST statement inside any
/// `Container::run` closure that is not going through [`with_container`].
///
/// Why this is public rather than folded into [`with_container`]: `hermit record`
/// -- every spelling, including `record --verify` -- calls [`Container::run`]
/// directly at six sites in `record_start.rs` and never goes through
/// `with_container`. Those containers come from `recording_container()` ->
/// `configured_container()` -> `default_container(true)`, which unshares
/// `Namespace::PID`, so each one is a namespace init with exactly the bug the
/// guards exist to fix. An adversarial review of the original change caught this:
/// the claim that "all entry points funnel through `with_container`" was FALSE,
/// and `record --verify` is precisely the long-running command an external
/// deadline most needs to be able to end.
///
/// The structurally better home for this is reverie's `Container::run`, before
/// `setup()`, which would also close the rest of the fork-to-prctl window (the
/// part `--max-log-bytes` opens is closed here, by the check right after the
/// `prctl`). That is a reverie-side change plus a pin bump; this closes the six
/// sites now.
pub(super) fn arm_container_init_guards() -> Result<(), SerializableError> {
    arm_parent_death_signal().map_err(SerializableError::from)?;
    // A parent that died before the `prctl` above will never send its death
    // signal; nothing would end this init, so end it here.
    exit_if_parent_already_gone();
    // Right after the death signal and before anything can start a guest: a
    // parent that crossed --max-log-bytes and exited 123 before the `prctl`
    // above will never send it, so stop here instead.
    super::tracing::exit_if_log_cap_already_crossed();
    install_container_init_stop_handlers().map_err(SerializableError::from)?;
    // Last, before anything can start a guest: a stop signal the parent took
    // before it forked this init reached no init, so act on it here.
    exit_if_stop_requested();
    Ok(())
}

/// The stop signal (SIGTERM, SIGINT or SIGHUP) that the `hermit` process has
/// taken and acts on itself, or 0. `hermit analyze`'s handler sets it
/// (`analyze::stop`) and passes the signal on to the container init of the
/// run in progress, but a signal that arrives before that init is forked
/// reaches no init. The init then copies this value at the fork and exits at
/// [`exit_if_stop_requested`] instead of starting its guest. A signal that
/// is pending when the fork starts is handled before the child is created
/// (`copy_process`,
/// <https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.9#n2201>),
/// so the child copies it, and one that arrives during the fork is handled
/// after it, when the child is there to be signalled.
static STOP_REQUESTED: AtomicI32 = AtomicI32::new(0);

/// Record `signal` in [`STOP_REQUESTED`] unless a signal is recorded
/// already. Async-signal-safe.
pub(super) fn request_stop(signal: libc::c_int) {
    let _ = STOP_REQUESTED.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
}

/// The first stop signal [`request_stop`] recorded in this process, or in the
/// process that forked it before the fork.
pub(super) fn stop_requested() -> Option<libc::c_int> {
    match STOP_REQUESTED.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// Exit 128 + signo, as the container init's own stop handler does
/// ([`on_container_init_stop_signal`]), if a stop signal is recorded.
/// Async-signal-safe.
pub(super) fn exit_if_stop_requested() {
    if let Some(signal) = stop_requested() {
        // SAFETY: `_exit` has no preconditions and is async-signal-safe.
        unsafe { libc::_exit(128 + signal) }
    }
}

/// The `run --namespace-only` counterpart of [`arm_container_init_guards`], run
/// from Reverie's `pre_exec` in the forked child that then execs the guest as
/// PID 1 of its namespace. Only the death signal is armed; see the launch
/// site in `run.rs` for why the stop handlers are not.
///
/// It runs between fork and exec, so it must stay async-signal-safe: `prctl`,
/// `poll` and `fstat` on the inherited pidfd, one atomic read-modify-write,
/// `_exit` and the error value only.
pub(super) fn arm_namespace_only_guest() -> Result<(), reverie::Errno> {
    // SAFETY: as in `arm_parent_death_signal`: it reads and writes no caller
    // memory.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } == -1 {
        return Err(reverie::Errno::last());
    }
    exit_if_parent_already_gone();
    // In this mode the parent is the only hermit process and holds the log
    // subscriber, so it is the likeliest crosser: see
    // `exit_if_log_cap_already_crossed`.
    super::tracing::exit_if_log_cap_already_crossed();
    Ok(())
}

/// The i386 syscall number of `kill`, reached by `int $0x80` from any process.
const I386_KILL: i32 = 37;
/// `AUDIT_ARCH_I386`, the architecture seccomp reports for an i386 syscall.
const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// The seccomp filter for a `--namespace-only` guest: every `kill` stops for
/// [`police_group_kills`], and so does every i386 syscall (the filter cannot
/// single out the i386 `kill`; without a rule the filter would kill a process
/// that makes one); every other syscall runs untouched. On a kernel with the
/// x32 ABI enabled, an x32 `kill` is not seen.
pub(super) fn group_kill_filter() -> reverie::process::seccomp::Filter {
    use reverie::process::seccomp::Action;
    use reverie::process::seccomp::TargetArch;
    reverie::process::seccomp::FilterBuilder::new()
        .default_action(Action::Allow)
        .syscall(reverie::syscalls::Sysno::kill, Action::Notify)
        .alternate_arch(TargetArch::x86, Action::Notify)
        .build()
}

/// Whether a seccomp notification is a `kill`: the x86_64 one, or the i386 one.
fn is_kill(nr: i32, arch: u32) -> bool {
    if arch == AUDIT_ARCH_I386 {
        nr == I386_KILL
    } else {
        nr == libc::SYS_kill as i32
    }
}

/// Whether to refuse a guest's `kill` with these arguments: a signal to the
/// caller's own process group (`pid` 0, `sig` a valid signal number; the
/// kernel answers an invalid one with EINVAL) while that group is
/// Hermit's (`caller_group`, read from `/proc`; `None` when it could not be).
///
/// Under `--namespace-only` the guest shares Hermit's process group, and
/// nothing else intercepts it, so such a `kill(0, sig)` would reach Hermit, the
/// rest of Hermit's pipeline and, run without job control, the shell, make or
/// test runner that started it (https://github.com/rrnewton/hermit/issues/4065).
/// No other form can reach outside: inside its PID namespace the guest cannot
/// name Hermit's group (`getpgrp` reads 0 there), so `kill(-pgid)` and
/// `kill(-1)` stay in the namespace. A guest process that leads a group of its
/// own keeps its `kill(0)`.
pub(super) fn refuses_group_kill(
    args: [u64; 6],
    caller_group: Option<i32>,
    hermit_group: i32,
) -> bool {
    args[0] as i32 == 0
        && (1..=libc::SIGRTMAX()).contains(&(args[1] as i32))
        && caller_group.is_none_or(|group| group == hermit_group)
}

/// The process group of host `pid`, from `/proc/<pid>/stat`, or `None`.
fn process_group(pid: u32) -> Option<i32> {
    parse_process_group(&fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// Read a stat line as raw bytes (the command name may hold arbitrary,
/// including non-UTF-8, bytes and parentheses), and parse the process
/// group: fields resume after the last ')', as state, ppid, pgrp.
fn parse_process_group(stat: &[u8]) -> Option<i32> {
    let tail = &stat[stat.iter().rposition(|byte| *byte == b')')? + 1..];
    let tail = std::str::from_utf8(tail).ok()?;
    let pgrp = tail.split_whitespace().nth(2)?;
    pgrp.parse().ok()
}

/// Install [`group_kill_filter`] in the forked `--namespace-only` guest and
/// send its listener to Hermit over `socket` ([`receive_group_kill_listener`]).
///
/// Run from Reverie's `pre_exec`, after its mounts and `chdir`. Hermit
/// installs the filter here, not through Reverie's own seccomp support, whose
/// parent waits without end for a listener that a child failing earlier in its
/// setup (a missing `--workdir`) never publishes. A child that fails before
/// this point closes its end of `socket` as it exits, and Reverie reports its
/// error. The guest's copy of the listener is closed before it returns, so the
/// guest cannot answer its own notifications.
///
/// It sets no `no_new_privs`, which the guest would see: the guest is root of
/// its own user namespace (`map_root`), and that capability is what installing
/// a filter without `no_new_privs` requires. The filter is still visible to
/// the guest (`Seccomp: 2` in `/proc/self/status`), a seccomp listener of its
/// own fails with EBUSY, and a Hermit run inside it refuses the inherited
/// filter; the `--namespace-only` help and the user guide say so.
///
/// It runs between fork and exec, so it must stay async-signal-safe:
/// `seccomp`, `sendmsg` and `close`. The filter stops only `kill`, so these
/// calls run untouched after it is installed.
pub(super) fn install_group_kill_filter(
    filter: &reverie::process::seccomp::Filter,
    socket: i32,
) -> Result<(), reverie::Errno> {
    let listener = match filter.load_and_listen() {
        Ok(listener) => listener,
        Err(errno) => {
            // Tell Hermit which step failed (`group_kill_filter_failure`):
            // Reverie reports only that a `pre_exec` callback failed.
            let raw = errno.into_raw().to_le_bytes();
            let record = [GROUP_KILL_FILTER_FAILED, raw[0], raw[1], raw[2], raw[3]];
            // SAFETY: `send` reads the five bytes of a local.
            unsafe { libc::send(socket, record.as_ptr().cast(), record.len(), 0) };
            return Err(errno);
        }
    };
    let fd = listener.as_raw_fd();
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = [0u64; 4];
    // SAFETY: an all-zero msghdr is a valid empty message.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: CMSG_SPACE only computes a size.
    message.msg_controllen =
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as usize;
    // SAFETY: the control buffer holds one header and one descriptor
    // (CMSG_SPACE(4) is 24 of its 32 bytes), and the message points only at
    // locals that outlive the call.
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as usize;
        std::ptr::write(libc::CMSG_DATA(header).cast::<i32>(), fd);
        libc::sendmsg(socket, &message, 0)
    };
    if sent != 1 {
        return Err(reverie::Errno::last());
    }
    drop(listener);
    Ok(())
}

/// The first byte of the record [`install_group_kill_filter`] sends when the
/// filter cannot be installed, followed by the errno, little-endian.
const GROUP_KILL_FILTER_FAILED: u8 = b'F';

/// The errno with which the guest failed to install [`group_kill_filter`],
/// when that is why its launch failed: read from the record
/// [`install_group_kill_filter`] sent over `socket`. `None` when the launch
/// failed for another reason, before the filter was attempted.
pub(super) fn group_kill_filter_failure(socket: &OwnedFd) -> Option<i32> {
    let mut record = [0u8; 8];
    // SAFETY: `recv` writes at most the buffer's length into a local.
    let received = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            record.as_mut_ptr().cast(),
            record.len(),
            libc::MSG_DONTWAIT,
        )
    };
    (received == 5 && record[0] == GROUP_KILL_FILTER_FAILED)
        .then(|| i32::from_le_bytes([record[1], record[2], record[3], record[4]]))
}

/// The listener [`install_group_kill_filter`] sent over `socket`, once the
/// guest has started: the message is already queued, so this does not wait.
pub(super) fn receive_group_kill_listener(socket: &OwnedFd) -> std::io::Result<OwnedFd> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = [0u64; 4];
    // SAFETY: as in `install_group_kill_filter`.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = std::mem::size_of_val(&control);
    // SAFETY: the message points only at locals that outlive the call.
    let received = unsafe {
        libc::recvmsg(
            socket.as_raw_fd(),
            &mut message,
            libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
        )
    };
    if received != 1 {
        return Err(if received < 0 {
            std::io::Error::last_os_error()
        } else {
            std::io::Error::other("the guest sent no seccomp listener")
        });
    }
    // SAFETY: the kernel filled the control buffer; a header with SCM_RIGHTS
    // carries one descriptor, now owned here.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null()
            || (*header).cmsg_level != libc::SOL_SOCKET
            || (*header).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(std::io::Error::other(
                "the guest's message carried no seccomp listener",
            ));
        }
        Ok(OwnedFd::from_raw_fd(std::ptr::read(
            libc::CMSG_DATA(header).cast::<i32>(),
        )))
    }
}

/// Answer the `--namespace-only` guest's `kill` calls on `listener` until no
/// task the filter covers is left ([`group_kill_filter`]) or `stop` becomes
/// readable: refuse with EPERM the ones [`refuses_group_kill`] names, saying
/// so on Hermit's stderr, and let every other one run as issued.
pub(super) fn police_group_kills(listener: OwnedFd, stop: OwnedFd) {
    use reverie::process::seccomp::SECCOMP_IOCTL_NOTIF_ID_VALID;
    use reverie::process::seccomp::SECCOMP_IOCTL_NOTIF_RECV;
    use reverie::process::seccomp::SECCOMP_IOCTL_NOTIF_SEND;
    use reverie::process::seccomp::SECCOMP_USER_NOTIF_FLAG_CONTINUE;
    use reverie::process::seccomp::seccomp_notif;
    use reverie::process::seccomp::seccomp_notif_resp;
    // SAFETY: getpgrp reads no memory.
    let hermit_group = unsafe { libc::getpgrp() };
    let fd = listener.as_raw_fd();
    loop {
        let mut ready = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two pollfds that live across the call.
        if unsafe { libc::poll(ready.as_mut_ptr(), 2, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // Every later guest `kill` then fails with ENOSYS.
            tracing::warn!(
                "hermit stopped answering the --namespace-only guest's kill calls: polling \
                 their seccomp listener failed ({error}); each one now fails with ENOSYS \
                 (https://github.com/rrnewton/hermit/issues/4065)"
            );
            return;
        }
        if ready[1].revents != 0 || ready[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return;
        }
        if ready[0].revents & libc::POLLIN == 0 {
            continue;
        }
        // SAFETY: the kernel requires a zeroed notification, which it fills.
        let mut notification: seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        if unsafe { libc::ioctl(fd, SECCOMP_IOCTL_NOTIF_RECV as _, &mut notification) } < 0 {
            // ENOENT: the caller died after the listener became readable.
            continue;
        }
        let args = notification.data.args;
        let refuse = is_kill(notification.data.nr, notification.data.arch)
            && refuses_group_kill(args, process_group(notification.pid), hermit_group);
        // The caller may have died while its group was read.
        // SAFETY: the ioctl reads the id it is given.
        if unsafe { libc::ioctl(fd, SECCOMP_IOCTL_NOTIF_ID_VALID as _, &notification.id) } < 0 {
            continue;
        }
        let response = if refuse {
            tracing::warn!(
                "hermit refused the guest's kill(0, {}) from pid {} under --namespace-only \
                 with EPERM: its process group is Hermit's, so the signal would reach Hermit and \
                 the processes that started it, where Linux would deliver it \
                 (https://github.com/rrnewton/hermit/issues/4065)",
                args[1] as i32,
                notification.pid,
            );
            seccomp_notif_resp {
                id: notification.id,
                val: 0,
                error: -libc::EPERM,
                flags: 0,
            }
        } else {
            seccomp_notif_resp {
                id: notification.id,
                val: 0,
                error: 0,
                flags: SECCOMP_USER_NOTIF_FLAG_CONTINUE,
            }
        };
        // SAFETY: the ioctl reads the response it is given.
        unsafe { libc::ioctl(fd, SECCOMP_IOCTL_NOTIF_SEND as _, &response) };
    }
}

/// Where the most recent panic inside the container child happened.
///
/// `catch_unwind` hands back the panic PAYLOAD but not the LOCATION, and the
/// location is the more useful half of a divergence report. A panic hook is the
/// only place the location is available, so record it there and read it back
/// after the unwind.
static PANIC_LOCATION: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn panic_location() -> &'static Mutex<Option<String>> {
    PANIC_LOCATION.get_or_init(|| Mutex::new(None))
}

/// Install the location-recording hook, once, in the container child.
///
/// The previous hook is still called, so the ordinary `thread '...' panicked
/// at ...` report continues to reach stderr; this only ADDS a machine-readable
/// copy of the location.
fn install_panic_location_hook() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if let Some(location) = info.location() {
                let recorded = format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                );
                if let Ok(mut slot) = panic_location().lock() {
                    *slot = Some(recorded);
                }
            }
            previous(info);
        }));
    });
}

fn take_panic_location() -> String {
    panic_location()
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .unwrap_or_else(|| "<unknown location>".to_string())
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<panic payload was not a string>".to_string()
    }
}

/// Run `f`, converting a panic into an ordinary error.
///
/// WHY THIS EXISTS. The container child's entry point is `extern "C"` (see
/// `reverie_process::clone::clone_with_stack`) and is therefore NOUNWIND. A
/// panic that reaches it hits `panic_cannot_unwind` and ABORTS, and the parent
/// reports that abort as `Signaled(SIGSEGV, true)` -- indistinguishable from a
/// genuine memory fault, with the cause carried nowhere except stderr. That has
/// already sent one investigation hunting a bad dereference that did not exist.
/// Catching the unwind HERE, in Hermit's own closure, means the panic never
/// reaches the nounwind frame and instead travels the result channel
/// `Container::run` already provides.
///
/// This deliberately does NOT change how a REAL fault behaves: `catch_unwind`
/// cannot catch `SIGSEGV`, so a genuine memory fault in the child still aborts
/// and is still reported as a signal. Keeping those two outcomes
/// distinguishable is the point of the change, so both directions are covered
/// by tests.
/// Deliberate fault injection for the two-directional test below. INERT unless
/// `HERMIT_TEST_CONTAINER_CHILD_FAULT` is set, so it cannot fire in normal use.
///
/// Both arms are required, and the SECOND is the one that gives the test its
/// force: if a real fault stopped reporting as a signal after this change, the
/// change would have made a genuine memory error indistinguishable from a
/// caught panic, which is the same blindness in the other direction.
/// ⚠️ AND IT TAKES THE CALL SITE, BECAUSE A FAULT THAT CANNOT BE AIMED CANNOT
/// TEST MORE THAN THE FIRST SITE IT REACHES. `record` enters a container at six
/// sites; with only `HERMIT_TEST_CONTAINER_CHILD_FAULT` set, the FIRST child to
/// run faults and every later stage is never entered. Two of the six -- the
/// replay stages of `--verify` and `--verify-with-gdbex` -- are therefore
/// unreachable by any test, so their classification was asserted rather than
/// measured. `HERMIT_TEST_CONTAINER_CHILD_FAULT_SITE` names which one to hit.
///
/// A LABEL RATHER THAN AN OCCURRENCE INDEX, deliberately. An index is positional:
/// it silently retargets the moment a call site is added, removed or reordered,
/// and the test keeps passing while aiming somewhere else. A label is identity,
/// and identity is the thing whose absence made these two sites untestable. An
/// occurrence counter also cannot be process-local -- each `run_guarded` forks a
/// fresh child and this runs in the CHILD, so a static counter resets to zero
/// every time.
///
/// Unset `..._SITE` keeps the previous behaviour exactly: fault at whichever site
/// is reached first. Existing callers and tests are unaffected.
///
/// `block` is not a fault of its own: the child announces the site on stderr
/// and waits there until something outside kills it. That gives a test a
/// fixed point at which to kill a container child from outside, instead of
/// racing a stage that may already have finished.
fn inject_test_fault(site: &str) {
    if std::env::var("HERMIT_TEST_CONTAINER_CHILD_FAULT_SITE").is_ok_and(|want| want != site) {
        return;
    }
    match std::env::var("HERMIT_TEST_CONTAINER_CHILD_FAULT")
        .ok()
        .as_deref()
    {
        Some("panic") => {
            panic!("deliberate container-child panic for fault-injection testing at site {site}")
        }
        Some("segv") => {
            // A genuine memory fault, NOT a panic. catch_unwind must not touch this.
            unsafe { std::ptr::null_mut::<u8>().write_volatile(1) };
        }
        Some("block") => {
            eprintln!("hermit: test fault: container child blocked at site {site}");
            loop {
                std::thread::park();
            }
        }
        _ => {}
    }
}

/// Returns a [`SerializableError`] rather than a bare [`Error`] so the CLASS
/// survives: a caught panic is tagged HERE, at the only point that still knows
/// one happened, and the tag then crosses the process boundary with the message.
#[cfg(test)]
fn catch_child_panic<F, T>(f: &mut F) -> Result<T, SerializableError>
where
    F: FnMut() -> Result<T, Error>,
{
    install_panic_location_hook();
    match panic::catch_unwind(panic::AssertUnwindSafe(|| {
        inject_test_fault("with_container");
        f()
    })) {
        Ok(result) => result.map_err(SerializableError::from),
        Err(payload) => {
            let location = take_panic_location();
            Err(SerializableError::from(anyhow!(
                "panic in container child at {location}: {}",
                panic_message(&*payload)
            ))
            .into_panic())
        }
    }
}

/// Same child panic boundary with the original explicit call-site fault label.
pub(super) fn catch_child_panic_at<F, T>(
    site: &'static str,
    mut f: F,
) -> Result<T, SerializableError>
where
    F: FnMut() -> Result<T, Error>,
{
    install_panic_location_hook();
    match panic::catch_unwind(panic::AssertUnwindSafe(|| {
        inject_test_fault(site);
        f()
    })) {
        Ok(result) => result.map_err(SerializableError::from),
        Err(payload) => Err(SerializableError::from(anyhow!(
            "panic in container child at {}: {}",
            take_panic_location(),
            panic_message(&*payload)
        ))
        .into_panic()),
    }
}

/// The container child exited with a status IT DID NOT CHOOSE.
///
/// ⚠️ THIS TYPE EXISTS BECAUSE THE STATUS USED TO BE THROWN AWAY HERE, and the
/// information was never missing — only discarded. reverie reports the child's
/// real status as a typed `RunError::ExitStatus(ExitStatus)`; `with_container`
/// then wrote `.context("Sandbox container exited unexpectedly")?`, which turns
/// that typed value into an opaque `anyhow::Error` whose exit code survives only
/// inside Display prose. Nothing downstream could branch on it without parsing
/// English, so a tracer panic (container child dies with Rust's 101) and an
/// ordinary CLI error — a bad flag, an unwritable log path — became the same
/// thing one layer up.
///
/// Carrying it as a downcastable type is the whole fix: no new plumbing, no new
/// channel, just stopping the discard. `main` recovers it with
/// `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct ContainerChildExit(pub ExitStatus);

impl std::fmt::Display for ContainerChildExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keep the human text the caller already saw. This type changes what is
        // MACHINE-readable, not what an operator reads.
        write!(f, "Sandbox container exited unexpectedly: {:?}", self.0)
    }
}

impl std::error::Error for ContainerChildExit {}

/// Hermit DELIBERATELY refused the run; the child exited a status hermit CHOSE.
///
/// ⚠️ THIS IS THE INVERSE OF [`ContainerChildExit`], AND SEPARATING THEM IS THE
/// WHOLE POINT. That type means "the child died of something no handler caught".
/// This one means "a fail-closed policy stopped the run on purpose". They are
/// the same observation at this boundary — a container child that exited — and
/// they demand opposite responses: file a bug against hermit, versus read the
/// refusal hermit just printed and change the program or the flags.
///
/// Before this, a policy refusal arrived as `ContainerChildExit(Exited(1))` and
/// surfaced as `HERMIT_INTERNAL_FAILURE class=container-child-exit`, exit 125 —
/// a correct refusal reported as an accident, sending the reader to look for a
/// defect in a shutdown path that behaved as designed.
///
/// The status is the only channel across the fork boundary, so
/// `HERMIT_POLICY_REFUSAL_EXIT` is what carries the distinction. It is safe to
/// key on: an ordinary guest exit does NOT arrive here — it is returned as a
/// value through the `Ok(Ok(..))` arm, which is why `hermit run -- sh -c 'exit
/// 122'` still reports 122 with no failure marker.
#[derive(Debug)]
// A unit struct on purpose: the status is `HERMIT_POLICY_REFUSAL_EXIT` by
// construction -- it is what the match arm keys on -- so carrying a copy would
// be a second place for it to be wrong.
pub struct PolicyRefusal;

impl std::fmt::Display for PolicyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Hermit refused the run: a fail-closed policy stopped it before completion. \
             This is not a hermit failure; the refusal reason is above."
        )
    }
}

impl std::error::Error for PolicyRefusal {}

/// The container child exited [`HERMIT_INTERNAL_FAILURE_EXIT`] for a fault of
/// Hermit's own in its run's choice protocol, and left the note that says so
/// (`choice_internal_note`). Context on the [`ContainerChildExit`] it
/// explains, which keeps the child's status; the class line adds
/// `cause=choice-internal`.
#[derive(Debug)]
pub struct ChoiceInternalFault;

impl std::fmt::Display for ChoiceInternalFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Hermit failed: a fault of its own in the run's choice protocol ended the run. \
             The fault is reported above; report it as a Hermit bug."
        )
    }
}

impl std::error::Error for ChoiceInternalFault {}

/// The container child was terminated by a signal, reported as `128 + signo`.
///
/// Reattaches "a `--timeout` deadline fired" on the PARENT side of the
/// container boundary, where `hermit::GuestTimedOut` no longer exists as a type.
///
/// Carries no number, unlike [`SignalDeath`]: the seconds are already in the
/// child's message and re-parsing them out of English is exactly what
/// `FailureKind` exists to avoid.
#[derive(Debug)]
pub struct RunTimeoutMarker;

impl std::fmt::Display for RunTimeoutMarker {
    /// ⚠️ IT DOES NOT SAY "SEE THE REASON ABOVE", AND AN EARLIER VERSION DID.
    /// [`PolicyRefusal`] can say that truthfully because detcore logs the
    /// refusal before exiting, so the reason really is earlier on stderr. Here
    /// the child's message arrives as a CAUSE, which `display_error` prints
    /// BELOW this line -- measured: the chain reads "Error: ... above" followed
    /// by "> Guest exceeded the --timeout bound of 3 seconds". Pointing the
    /// reader the wrong way is worse than not pointing at all.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the --timeout bound fired")
    }
}

impl std::error::Error for RunTimeoutMarker {}

/// The container child exited [`hermit::HERMIT_LOG_CAP_EXIT`]: hermit's own
/// log output crossed `--max-log-bytes` and the writer that crossed it ended
/// the run. Before exiting, the child attempts one message with the bound and
/// byte count, and only if the writes admitted before the crossing finish
/// within the drain bound; it writes without waiting for its sink, so even an
/// attempted message is best effort and can be missing (see `CappedWriter` in
/// `tracing.rs`). This carries no number for the same reason
/// [`RunTimeoutMarker`] does not.
#[derive(Debug)]
pub struct LogCapExceeded;

impl std::fmt::Display for LogCapExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hermit's log output exceeded --max-log-bytes and the run was aborted; \
             lower the log verbosity or raise --max-log-bytes"
        )
    }
}

impl std::error::Error for LogCapExceeded {}

/// The run ended with a scheduler terminal outcome
/// ([`detcore::TerminalOutcome`]), reported across the container boundary:
/// Detcore's scheduler found every remaining guest thread blocked with no
/// wake it models (its "Deadlock detected" report), or the run's virtual clock
/// passed `--virtual-timeout` (its "Virtual timeout" report), and ended the
/// run. The child either finished the run and reported the outcome through
/// its result channel, or exited the outcome's status.
///
/// ⚠️ NEITHER IS A GUEST RESULT, and neither is a [`ContainerChildExit`]. That
/// type means "the child died with a status it did not pick"; this status was
/// picked. A deadlock is a deadlock under Hermit's model: it says no wake
/// Hermit models can reach a remaining thread, which is a native hang only when
/// the model is complete for the program; past modeling gaps produced exactly
/// this report (see [`detcore_model::HERMIT_GUEST_DEADLOCK_EXIT`]). A virtual
/// timeout is a bound Hermit imposed for the caller, as `--timeout`'s is, in
/// virtual time: the guest did not finish, so it has no result.
///
/// Carries the outcome, and the count of the skid-overshoot refusal reported
/// beside it in the same run, if there was one (`None` otherwise): the report
/// itself is already on stderr, written by the child before it ended. A late
/// precise timer event moves a preemption point, so beside one the outcome
/// may be timing-made, and its text then says so instead of calling it a
/// native hang or a hermit bug. The refusal's own text is kept above it, as
/// context ([`classify_container_result`]).
#[derive(Debug)]
pub struct SchedulerOutcome(pub detcore::TerminalOutcome, pub Option<u64>);

impl std::fmt::Display for SchedulerOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.0, self.1) {
            (detcore::TerminalOutcome::GuestDeadlock, Some(reports)) => write!(
                f,
                "Deadlock under Hermit's model: no remaining thread can be woken by anything \
                 Hermit models; the deadlock report is above. This is not a guest result. The \
                 same run reported {reports} late precise timer event(s) (the \
                 HERMIT_SKID_OVERSHOOT refusal above), which moved a preemption point, so this \
                 deadlock may come from that timing rather than from the program or from \
                 Hermit's model: it is not evidence of a hermit bug. Run it again; a deadlock \
                 that recurs without a late event is the one to investigate."
            ),
            (detcore::TerminalOutcome::VirtualTimeout { bound_ns }, Some(reports)) => write!(
                f,
                "The run's virtual clock passed --virtual-timeout={bound_ns} (virtual \
                 nanoseconds since the run began), so hermit stopped the guest there; the report \
                 above names the turn. The same run reported {reports} late precise timer \
                 event(s) (the HERMIT_SKID_OVERSHOOT refusal above), which moved a preemption \
                 point, so this point is not established as the same on every host and in every \
                 run. Run it again."
            ),
            (detcore::TerminalOutcome::GuestDeadlock, None) => write!(
                f,
                "Deadlock under Hermit's model: no remaining thread can be woken by anything \
                 Hermit models; the deadlock report is above. This is not a guest result. It is \
                 a native hang only if Hermit models every wake the program relies on: if the \
                 program does not hang natively, report it as a hermit bug."
            ),
            (detcore::TerminalOutcome::VirtualTimeout { bound_ns }, None) => write!(
                f,
                "The run's virtual clock passed --virtual-timeout={bound_ns} (virtual \
                 nanoseconds since the run began), so hermit stopped the guest there, at the same \
                 point of the same schedule on every host and in every run; the report above \
                 names the turn. This is the bound working: not a guest result and not a hermit \
                 failure. Raise --virtual-timeout to let the guest run longer, or use --timeout \
                 to bound wall-clock time instead."
            ),
        }
    }
}

impl std::error::Error for SchedulerOutcome {}

/// Carries the signal, unlike [`PolicyRefusal`], because there is more than one
/// and the number is the whole content of the report.
#[derive(Debug)]
pub struct SignalDeath(pub i32);

impl std::fmt::Display for SignalDeath {
    /// ⚠️ IT DOES NOT SAY WHERE THE SIGNAL CAME FROM, AND AN EARLIER VERSION DID.
    /// It read "the run was stopped from outside", which hermit cannot know:
    /// `handle_signal_event` carries no origin, so a guest that signals ITSELF
    /// produces the identical report. Measured --
    /// `hermit run --sigint-instakill -- /bin/sh -c 'kill -INT $$'` exits 130 and
    /// printed that the run was stopped externally, when nothing external
    /// happened. agent(hermit-005)'s codex lane found it.
    ///
    /// That is the same defect this whole change exists to remove: a report
    /// asserting something the system has no channel to observe. What hermit
    /// DOES know is that the container died of a signal rather than of a hermit
    /// decision, and that is now all it claims.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Hermit's container was terminated by signal {}. This is not a hermit \
             failure and not a refusal: hermit did not choose to stop this run.",
            self.0
        )
    }
}

impl std::error::Error for SignalDeath {}

/// The container child PANICKED, and the panic was caught and reported.
///
/// Distinct from [`ContainerChildExit`], which is the child dying of something
/// no handler caught. Both are "the tracer broke"; neither is an ordinary CLI
/// error, and before this they were all three the same thing.
#[derive(Debug)]
pub struct ContainerChildPanic(pub Error);

impl std::fmt::Display for ContainerChildPanic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ContainerChildPanic {}

/// What a container child that exited [`HERMIT_DEADLINE_EXIT`] stopped for,
/// given the outcome its scheduler noted before exiting, if any: a virtual
/// timeout with its note, otherwise `--timeout`'s deadline.
fn deadline_exit(note: Option<detcore::TerminalOutcome>) -> Error {
    match note {
        Some(outcome @ detcore::TerminalOutcome::VirtualTimeout { .. }) => {
            Error::new(SchedulerOutcome(outcome, None))
        }
        _ => Error::new(RunTimeoutMarker),
    }
}

/// What a container child that exited `HERMIT_POLICY_REFUSAL_EXIT` refused,
/// given the late precise timer events its scheduler noted before refusing a
/// replay, if any: those events' skid-overshoot refusal, which a run that
/// finishes after a late event reports too, otherwise the refusal it printed.
fn policy_refusal_exit(late_events: Option<u64>) -> Error {
    match late_events {
        Some(late_events) => {
            Error::new(PolicyRefusal).context(hermit::SkidOvershootError::new(late_events))
        }
        None => Error::new(PolicyRefusal),
    }
}

/// A container child that exited `status` for a fault of Hermit's own in its
/// run's choice protocol, as its note says (`choice_internal_note`): the
/// child's exit, with the cause as context.
pub(super) fn choice_internal_exit(status: ExitStatus) -> Error {
    Error::new(ContainerChildExit(status)).context(ChoiceInternalFault)
}

/// Preserve the primary class from a settled container result. The owned CLI
/// adapter also calls this for its strict error-only failed-child channel.
pub fn classify_container_result<T>(
    ran: Result<Result<T, SerializableError>, RunError>,
) -> Result<T, Error> {
    match ran {
        // The child ran and REPORTED something. Whether that was a caught panic
        // or an error it chose to return is exactly what `kind` preserves; both
        // used to arrive as indistinguishable prose.
        Ok(Ok(value)) => Ok(value),
        Ok(Err(reported)) => {
            let kind = reported.kind();
            let skid_overshoot_reports = reported.skid_overshoot_reports();
            let error = Error::from(reported);
            Err(match kind {
                FailureKind::Panic => Error::new(ContainerChildPanic(error)),
                // ⚠️ A REFUSAL REPORTED THROUGH THE ERROR CHANNEL IS STILL A
                // REFUSAL. `hermit record` reaches the same fail-closed policy
                // as `hermit run` but is configured to return a typed error
                // instead of shutting the container down, so it never produces
                // the exit status the run path keys on. Without this arm the two
                // spellings of one policy reported 122 and 125 respectively --
                // "hermit refused" and "hermit broke" -- for the same decision.
                //
                // ⚠️ THE CAUSE IS KEPT AS CONTEXT, NOT REPLACED. `PolicyRefusal`
                // says "the refusal reason is above", which is true on the run
                // path because detcore logs it before exiting. Here the reason
                // -- WHICH syscall -- exists only inside this error, so
                // `Error::new(PolicyRefusal)` would discard the one diagnostic
                // the operator needs while claiming it was printed. Attaching it
                // as context keeps the downcast working and the chain intact.
                FailureKind::PolicyRefusal => error.context(PolicyRefusal),
                FailureKind::SkidOvershoot { count } => error
                    .context(SkidOvershootError::new(count))
                    .context(PolicyRefusal),
                // The reasons were printed by the child; the marker keeps the
                // refusal's exit status and class line.
                FailureKind::DeterminismLoss => error
                    .context(hermit::DeterminismLossMarker)
                    .context(PolicyRefusal),
                // ⚠️ THE LIMIT IS RE-DERIVED, NOT RE-PARSED. `kind` says a
                // deadline fired; the seconds live only in the message the
                // child wrote, and `RunTimeoutMarker` deliberately carries no
                // number rather than scraping one back out of English. The
                // message itself is still printed as the error chain, so the
                // operator sees the bound; only the machine-readable class is
                // reconstructed here.
                FailureKind::RunTimeout => error.context(RunTimeoutMarker),
                // The same terminal outcome (a deadlock under Hermit's model or
                // a virtual timeout) as the status arms below, reported once the
                // child had unwound the guest and finished the run; the report
                // is above either way.
                FailureKind::TerminalOutcome(outcome) => match skid_overshoot_reports {
                    None => Error::new(SchedulerOutcome(outcome, None)),
                    // ⚠️ BESIDE A SKID REFUSAL THE CHILD'S CHAIN IS KEPT, AS
                    // TEXT. The child refused the run for its late precise
                    // timer event, with the outcome beneath as the run's
                    // class; that refusal is the outcome's context here too,
                    // as the BackendRunFailure arm keeps its message. It is
                    // never re-typed as `SkidOvershootError`: the parent's
                    // classification and the verify path test that type
                    // first, which would undo the outcome's class. The count
                    // also tells the outcome's text not to call it a native
                    // hang or a hermit bug.
                    Some(reports) => Error::new(SchedulerOutcome(outcome, Some(reports)))
                        .context(format!("{error:#}")),
                },
                // The marker goes UNDER the child's message, as it was in the
                // child: the first `Error:` line keeps naming the failure.
                FailureKind::BackendRunFailure => {
                    Error::new(hermit::BackendRunFailure).context(format!("{error:#}"))
                }
                // Re-attach the marker under the child's message, as in the
                // child, so the launcher's setup retry can downcast for it
                // (`hermit::is_setup_detached`) without parsing prose.
                FailureKind::SetupDetached => {
                    Error::new(hermit::SetupDetached).context(format!("{error:#}"))
                }
                // A named replay divergence: the child printed its ERROR line
                // and unwound the replay. It is reported exactly as it was
                // when the divergence ended the child with exit status 125:
                // that status, the same verification outcome, and the
                // `container-child-exit` class line and "exited unexpectedly"
                // message, which still read so although the child reported
                // the divergence. The child's message repeats the ERROR line,
                // so it is not chained.
                FailureKind::NamedDivergence => Error::new(ContainerChildExit(ExitStatus::Exited(
                    hermit::HERMIT_INTERNAL_FAILURE_EXIT,
                ))),
                FailureKind::Error => error,
            })
        }
        // PRESERVED, not flattened: the child died with a status it did not pick.
        // A DELIBERATE refusal is separated from an unchosen death BEFORE the
        // catch-all below, because at this boundary they look identical: both
        // are a container child that exited. Only the status distinguishes
        // them, and only because `unrecoverable_shutdown` chose one that says
        // so.
        //
        // ⚠️ A LATE TIMER EVENT IN A REPLAY EXITS THE SAME STATUS. The
        // scheduler refuses a replayed schedule's callback checkpoint that a
        // late precise timer event pushed the thread past, and exits the child
        // 122 at once; its exit hook first leaves the late-event count in the
        // note (`replay_refusal_note`) the child shares with this process. The
        // note, not the status, makes it the late event's skid-overshoot
        // refusal rather than a refusal of the schedule.
        Err(RunError::ExitStatus(status))
            if status.code() == Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT) =>
        {
            Err(policy_refusal_exit(super::replay_refusal_note::take()))
        }
        // A DEADLINE HERMIT ITSELF ENFORCED, and it needs its own arm for exactly
        // the reason the refusal above does: the init chose this status on
        // purpose, and without an arm it falls through to `ContainerChildExit`
        // and is reported as "the child died with a status it did not pick" --
        // exit 125, `class=container-child-exit`, i.e. "hermit broke" for a
        // bound working as designed. Measured before this arm existed: the
        // `run --timeout` fallback exited the init 124 and the run reported 125.
        //
        // ⚠️ A VIRTUAL TIMEOUT EXITS THE SAME STATUS. A backend that cannot
        // unwind the guest exits the child 124 from its scheduler when the run's
        // virtual clock passes `--virtual-timeout`, and its exit hook leaves the
        // bound in the note (`terminal_outcome_note`) the child shares with
        // this process. The note, not the status, tells the two apart; without
        // one the deadline is `--timeout`'s, as it always was.
        Err(RunError::ExitStatus(status)) if status.code() == Some(HERMIT_DEADLINE_EXIT) => {
            Err(deadline_exit(super::terminal_outcome_note::take()))
        }
        // The --max-log-bytes cap, chosen by `CappedWriter` in the init. Same
        // reason as the deadline arm: without it a working bound reports 125.
        // From here this process must exit 123 within a fixed bound even if a
        // later diagnostic blocks on a stderr nobody reads.
        Err(RunError::ExitStatus(status)) if status.code() == Some(HERMIT_LOG_CAP_EXIT) => {
            super::tracing::bound_log_cap_exit();
            Err(Error::new(LogCapExceeded))
        }
        // A deadlock under Hermit's model, reported before exiting. Without
        // this arm it falls through to `ContainerChildExit` and reads as an
        // unchosen child exit instead of the scheduler's named verdict.
        Err(RunError::ExitStatus(status))
            if status.code() == Some(detcore_model::HERMIT_GUEST_DEADLOCK_EXIT) =>
        {
            Err(Error::new(SchedulerOutcome(
                detcore::TerminalOutcome::GuestDeadlock,
                None,
            )))
        }
        // A signal death, before the catch-all for the same reason the refusal arm
        // is: falling through would report a signal-terminated run as an
        // internal failure. `sigint_instakill` and `on_container_init_stop_signal`
        // both land here.
        Err(RunError::ExitStatus(status))
            if status
                .code()
                .and_then(detcore_model::signal_from_exit_status)
                .is_some() =>
        {
            let signal = status
                .code()
                .and_then(detcore_model::signal_from_exit_status)
                .expect("guard just matched");
            Err(Error::new(SignalDeath(signal)))
        }
        // A fault of Hermit's own in the run's choice protocol: the child's
        // choice session exits it 125 after leaving the note
        // (`choice_internal_note`), and the note, not the status, names the
        // cause. It stays the container child's exit with its status, and the
        // cause is context on it.
        Err(RunError::ExitStatus(status))
            if status.code() == Some(HERMIT_INTERNAL_FAILURE_EXIT)
                && super::choice_internal_note::take() =>
        {
            Err(choice_internal_exit(status))
        }
        Err(RunError::ExitStatus(status)) => Err(Error::new(ContainerChildExit(status))),
        // A spawn failure is a genuine CLI-side failure and keeps its prose.
        Err(error @ RunError::Spawn(_)) => {
            Err(Error::new(error).context("Sandbox container failed to spawn"))
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/common/readonly_proc.rs"]
mod readonly_proc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::container_clone::CheckedClone;

    /// The root check installs a fresh step as a tmpfs, so a fresh step
    /// agrees only with a tmpfs at its target: a mount of another type there
    /// (a procfs, say) is a different mount from the one the check modelled.
    #[test]
    fn a_fresh_plan_step_agrees_only_with_a_mount_of_its_type() {
        let plan = [PlanStep::Fresh(PathBuf::from("/x"))];
        assert!(
            plan_agrees_with(&plan, &[Mount::new("/x").fstype("proc")]).is_err(),
            "a procfs at a fresh step's target must not agree"
        );
        assert_eq!(plan_agrees_with(&plan, &[Mount::tmpfs("/x")]), Ok(()));
    }

    /// A target that walks into a fresh filesystem the model cannot see into
    /// (a procfs) and climbs back above it by `..` is refused at its first
    /// lookup below that filesystem: in the kernel, `p/self/root` is the
    /// task's root, so the walk could end anywhere, `/` included.
    #[test]
    fn a_target_that_climbs_out_of_an_opaque_filesystem_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let procfs = root.join("a/p");
        let target = procfs.join("self/root/../../..");
        let plan = vec![
            PlanStep::caller(
                "--mount",
                &procfs,
                &Mount::new(&procfs).fstype("proc"),
                None,
            ),
            PlanStep::caller("--mount", &target, &Mount::tmpfs(&target), None),
        ];
        let refused = refuse_mounts_landing_on_root(plan)
            .expect_err("refused")
            .to_string();
        assert!(
            refused.contains("its target")
                && refused.contains("a fresh filesystem it cannot see into"),
            "{refused}"
        );
    }

    /// A bind's source goes through the same checked resolution as a target,
    /// whatever the target: a source below a procfs is a view of the real
    /// tree in the kernel (`p/self/root` is `/`), not an empty fresh layer,
    /// so the bind is refused rather than modelled as one.
    #[test]
    fn a_bind_whose_source_lies_below_an_opaque_filesystem_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let procfs = root.join("x/p");
        let source = procfs.join("self/root");
        let landing = root.join("x/q");
        let below = landing.join("proc/self/root");
        let plan = vec![
            PlanStep::caller(
                "--mount",
                &procfs,
                &Mount::new(&procfs).fstype("proc"),
                None,
            ),
            PlanStep::caller("--bind", &landing, &Mount::bind(&source, &landing), None),
            PlanStep::caller("--mount", &below, &Mount::tmpfs(&below), None),
        ];
        let refused = refuse_mounts_landing_on_root(plan)
            .expect_err("refused")
            .to_string();
        assert!(
            refused.starts_with("--bind")
                && refused.contains("its source")
                && refused.contains("a fresh filesystem it cannot see into"),
            "{refused}"
        );
    }

    /// A synthetic host mount table, one row per `(id, parent id, mountpoint,
    /// fstype)`, in the order given, as `/proc/self/mountinfo` lists rows.
    fn host_rows(
        rows: &[(u64, u64, &str, &str)],
    ) -> Vec<detcore_model::container_mounts::ContainerMount> {
        let text: String = rows
            .iter()
            .map(|(id, parent, mountpoint, fstype)| {
                format!("{id} {parent} 0:{id} / {mountpoint} rw,relatime - {fstype} {fstype} rw\n")
            })
            .collect();
        detcore_model::container_mounts::parse_container_mounts(text.as_bytes())
            .expect("the synthetic rows parse")
    }

    /// The autofs mount in the way of a bind follows the kernel's mount tree,
    /// by mount and parent id, not the deepest mountpoint: a source lies on
    /// the mount its lookup reaches (a key mounted on an autofs mount takes
    /// the source off it; a mount stacked on another at one path is the one
    /// reached), and a bind copies only the mounts descending from that one
    /// (an autofs mount a later mount covers is not in the tree).
    #[test]
    fn the_autofs_mount_in_the_way_of_a_bind_is_found_in_the_kernels_mount_tree() {
        let rows = host_rows(&[
            (1, 0, "/", "xfs"),
            (3, 1, "/mnt/vol", "autofs"),
            (4, 3, "/mnt/vol/k", "nfs"),
            (5, 1, "/home", "autofs"),
            (6, 5, "/home/user", "xfs"),
            (7, 1, "/a/b", "autofs"),
            (8, 1, "/a", "tmpfs"),
            (9, 1, "/s", "autofs"),
            (10, 9, "/s", "tmpfs"),
            (11, 1, "/t", "tmpfs"),
            (12, 11, "/t", "autofs"),
        ]);
        type Verdict = Result<Option<AutofsInTheWay>, String>;
        let on = |path: &str| -> Verdict { Ok(Some(AutofsInTheWay::On(PathBuf::from(path)))) };
        let below =
            |path: &str| -> Verdict { Ok(Some(AutofsInTheWay::Below(PathBuf::from(path)))) };
        for (source, want) in [
            ("/mnt", below("/mnt/vol")),
            ("/mnt/vol", on("/mnt/vol")),
            ("/mnt/vol/x", on("/mnt/vol")),
            ("/mnt/vol/k", Ok(None)),
            ("/mnt/vol/k/sub", Ok(None)),
            ("/etc", Ok(None)),
            ("/home", on("/home")),
            ("/home/user/work", Ok(None)),
            ("/a", Ok(None)),
            ("/a/b", Ok(None)),
            ("/s", Ok(None)),
            ("/t", on("/t")),
            ("/", below("/home")),
        ] {
            let got =
                autofs_in_the_way(&rows, Path::new(source)).map_err(|error| error.to_string());
            assert_eq!(got, want, "source {source}");
        }
        let rootless = host_rows(&[(2, 1, "/mnt", "tmpfs"), (3, 2, "/mnt/a", "autofs")]);
        assert!(
            autofs_in_the_way(&rootless, Path::new("/mnt")).is_err(),
            "a table with an autofs row and no root must fail closed"
        );
    }

    /// With no autofs row in the table there is nothing in the way, whatever its root rows: the
    /// container then makes nothing unbindable, so no bind meets an unbindable mount.
    #[test]
    fn the_autofs_check_finds_nothing_in_the_way_when_no_row_is_autofs() {
        let rootless = host_rows(&[(2, 1, "/mnt", "tmpfs")]);
        assert_eq!(
            autofs_in_the_way(&rootless, Path::new("/mnt")).map_err(|error| error.to_string()),
            Ok(None)
        );
    }

    /// A row at `/` that is its own parent (as the kernel lists the root of a mount tree with no
    /// mount above it) is the table's root, and the autofs mount in the way is found from it.
    #[test]
    fn the_autofs_check_takes_a_root_row_that_is_its_own_parent() {
        let rows = host_rows(&[(1, 1, "/", "xfs"), (3, 1, "/mnt/vol", "autofs")]);
        type Verdict = Result<Option<AutofsInTheWay>, String>;
        let on = |path: &str| -> Verdict { Ok(Some(AutofsInTheWay::On(PathBuf::from(path)))) };
        let below =
            |path: &str| -> Verdict { Ok(Some(AutofsInTheWay::Below(PathBuf::from(path)))) };
        for (source, want) in [
            ("/mnt/vol/x", on("/mnt/vol")),
            ("/mnt", below("/mnt/vol")),
            ("/etc", Ok(None)),
        ] {
            let got =
                autofs_in_the_way(&rows, Path::new(source)).map_err(|error| error.to_string());
            assert_eq!(got, want, "source {source}");
        }
    }

    /// The autofs check judges each bind's source as the setup resolves it
    /// and as the host path behind it: through a link, through an earlier
    /// bind (the host directory it shows, not the guest path), and not on a
    /// fresh filesystem of the plan; a bind without `MS_REC` is held to the
    /// same rule.
    #[test]
    fn a_bind_whose_host_source_lies_on_or_holds_an_autofs_mount_is_refused_by_name() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        for dir in ["tree/auto", "tree/plain", "hostdir/sub", "mnt2/sub", "t"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("tree/auto"), root.join("link")).unwrap();
        let auto = root.join("tree/auto");
        let guest_autofs = root.join("mnt2/sub");
        let rows = host_rows(&[
            (1, 0, "/", "xfs"),
            (2, 1, auto.to_str().unwrap(), "autofs"),
            (3, 1, guest_autofs.to_str().unwrap(), "autofs"),
        ]);
        let target = root.join("t/x");
        let bind = |source: PathBuf| Mount::bind(source, &target).rprivate();
        let judge = |plan: Vec<PlanStep<'_>>| {
            refuse_binds_on_autofs(plan, &rows).map_err(|error| error.to_string())
        };
        let refused = |plan: Vec<PlanStep<'_>>, what: &str| {
            let refused = judge(plan).expect_err("refused");
            assert!(
                refused.starts_with("--bind source") && refused.contains(what),
                "{refused}"
            );
        };
        let holds = format!("holds the autofs mount at {},", auto.display());
        let lies_on = format!("lies on the autofs mount at {},", auto.display());
        refused(
            vec![PlanStep::caller(
                "--bind",
                &target,
                &bind(root.join("tree")),
                None,
            )],
            &holds,
        );
        refused(
            vec![PlanStep::caller(
                "--bind",
                &target,
                &bind(auto.clone()),
                None,
            )],
            &lies_on,
        );
        refused(
            vec![PlanStep::caller(
                "--bind",
                &target,
                &bind(root.join("link")),
                None,
            )],
            &lies_on,
        );
        refused(
            vec![PlanStep::caller(
                "--bind",
                &target,
                &Mount::bind(root.join("tree"), &target).flags(MountFlags::MS_PRIVATE),
                None,
            )],
            &holds,
        );
        assert_eq!(
            judge(vec![PlanStep::caller(
                "--bind",
                &target,
                &bind(root.join("tree/plain")),
                None
            )]),
            Ok(())
        );
        let fresh = root.join("t/f");
        assert_eq!(
            judge(vec![
                PlanStep::caller("--mount", &fresh, &Mount::tmpfs(&fresh), None),
                PlanStep::caller("--bind", &target, &bind(fresh.join("x")), None),
            ]),
            Ok(())
        );
        // The guest path `mnt2/sub` is an autofs mountpoint on the host, but
        // after a bind of `hostdir` at `mnt2` the source shows `hostdir/sub`.
        let landing = root.join("mnt2");
        assert_eq!(
            judge(vec![
                PlanStep::caller(
                    "--bind",
                    &landing,
                    &Mount::bind(root.join("hostdir"), &landing).rprivate(),
                    None
                ),
                PlanStep::caller("--bind", &target, &bind(guest_autofs.clone()), None),
            ]),
            Ok(())
        );
    }

    /// The refusal of `plan`, which must be refused with the "cannot tell"
    /// message: the plan's mounts are caller steps, each given at its own
    /// target.
    fn cannot_tell_refusal(plan: &[(&'static str, Mount)]) -> String {
        let steps = plan
            .iter()
            .map(|(spelling, mount)| PlanStep::caller(spelling, mount.get_target(), mount, None))
            .collect();
        let refused = refuse_mounts_landing_on_root(steps)
            .expect_err("refused")
            .to_string();
        assert!(
            refused.contains("cannot tell where this mount would land"),
            "{refused}"
        );
        refused
    }

    /// A procfs mounted over an earlier, deeper tmpfs covers it, so the
    /// earlier tmpfs must not answer for `p/self`: in the kernel `p/self` is
    /// the procfs's own link and `p/self/root` the task's root.
    #[test]
    fn a_mount_a_later_procfs_covers_does_not_answer_for_its_path() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let procfs = root.join("a/p");
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::tmpfs(procfs.join("self"))),
            ("--mount", Mount::new(&procfs).fstype("proc")),
            ("--mount", Mount::tmpfs(procfs.join("self/root"))),
        ]);
        let expected = format!(
            "runs through {}, an earlier mount that a later one covers",
            procfs.join("self").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A bind over an earlier, deeper tmpfs covers it, so a later target
    /// through the covered path resolves through the bind's source: here a
    /// link in the source to `/`, where the last bind would land.
    #[test]
    fn a_mount_a_later_bind_covers_does_not_answer_for_its_path() {
        let source = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", source.path().join("t")).unwrap();
        let other = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let landing = root.join("d/c");
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::tmpfs(landing.join("t"))),
            ("--bind", Mount::bind(source.path(), &landing).recursive()),
            (
                "--bind",
                Mount::bind(other.path(), landing.join("t")).recursive(),
            ),
        ]);
        let expected = format!(
            "runs through {}, an earlier mount that a later one covers",
            landing.join("t").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// The covered path is refused even when the target climbs back out of
    /// it by `..`, ending at the procfs's own mountpoint.
    #[test]
    fn a_target_that_climbs_out_through_a_covered_mount_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let procfs = root.join("p");
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::tmpfs(procfs.join("self"))),
            ("--mount", Mount::new(&procfs).fstype("proc")),
            ("--mount", Mount::tmpfs(procfs.join("self/root/../.."))),
        ]);
        let expected = format!(
            "runs through {}, an earlier mount that a later one covers",
            procfs.join("self").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A recursive bind copies the mounts below its source: a procfs at
    /// `a/p`, bound recursively from `a` to `b`, is also at `b/p` in the
    /// kernel, so a target through `b/p` is refused like one through `a/p`.
    #[test]
    fn a_target_through_a_recursive_binds_copy_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::new(root.join("a/p")).fstype("proc")),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("b/p/self/root/../.."))),
        ]);
        let expected = format!(
            "runs through {}, where a recursive bind copied the earlier mount at {}",
            root.join("b/p").display(),
            root.join("a/p").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// `plan`'s caller steps, each given at its own target, must be accepted.
    fn accepted(plan: &[(&'static str, Mount)]) {
        let steps = plan
            .iter()
            .map(|(spelling, mount)| PlanStep::caller(spelling, mount.get_target(), mount, None))
            .collect();
        refuse_mounts_landing_on_root(steps).unwrap_or_else(|error| panic!("{error:#}"));
    }

    /// Covering refuses only a lookup through the covered layer: a later
    /// mount elsewhere under the covering mount is accepted.
    #[test]
    fn a_later_mount_beside_a_covered_layer_is_accepted() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        accepted(&[
            ("--mount", Mount::tmpfs(root.join("x/a"))),
            ("--mount", Mount::tmpfs(root.join("x"))),
            ("--mount", Mount::tmpfs(root.join("x/b"))),
        ]);
    }

    /// A recursive bind marks copies only of the layers below its source: a
    /// source with none copies nothing, and a later mount beside a copy, not
    /// through it, is accepted.
    #[test]
    fn a_recursive_bind_refuses_only_lookups_through_its_copies() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        accepted(&[
            ("--mount", Mount::tmpfs(root.join("q"))),
            (
                "--bind",
                Mount::bind(root.join("s"), root.join("m")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("m/z"))),
            ("--mount", Mount::tmpfs(root.join("a/t"))),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("b/u"))),
        ]);
    }

    /// A bind without `MS_REC` (`--mount type=bind` with bind-propagation
    /// shared, slave or private) copies no mount below its source, so a
    /// later lookup below its mountpoint is not refused for a copy.
    #[test]
    fn a_non_recursive_bind_copies_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        accepted(&[
            ("--mount", Mount::new(root.join("a/p")).fstype("proc")),
            ("--mount", Mount::bind(root.join("a"), root.join("b"))),
            ("--mount", Mount::tmpfs(root.join("b/p/x"))),
        ]);
    }

    /// A recursive bind copies the copies below its source as well: a procfs
    /// at `a/p`, bound recursively from `a` to `b` and then from `b` to `c`,
    /// is at `c/p` too in the kernel (`copy_tree` of `b` copies its copy of
    /// the procfs), so a target through `c/p` is refused for that copy, by
    /// the name of the procfs it copies.
    #[test]
    fn a_target_through_a_copy_of_a_recursive_binds_copy_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::new(root.join("a/p")).fstype("proc")),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            (
                "--bind",
                Mount::bind(root.join("b"), root.join("c")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("c/p/self/root/../.."))),
        ]);
        let expected = format!(
            "runs through {}, where a recursive bind copied the earlier mount at {}",
            root.join("c/p").display(),
            root.join("a/p").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A recursive bind of a path onto itself re-creates every mount below it
    /// at the same place (`copy_tree`), so it covers none of them: a later
    /// bind below the earlier tmpfs is accepted.
    #[test]
    fn a_recursive_bind_of_a_path_onto_itself_covers_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        accepted(&[
            ("--mount", Mount::tmpfs(root.join("d/t"))),
            (
                "--bind",
                Mount::bind(root.join("d"), root.join("d")).recursive(),
            ),
            (
                "--bind",
                Mount::bind(source.path(), root.join("d/t/u")).recursive(),
            ),
        ]);
    }

    /// A recursive bind of a path onto itself re-creates the copies below it
    /// as well: a procfs at `a/p`, bound recursively from `a` to `b`, is still
    /// at `b/p` after `b` is bound recursively onto itself, so a target
    /// through `b/p` is still refused for that copy.
    #[test]
    fn a_recursive_bind_of_a_path_onto_itself_keeps_the_copies_below_it() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::new(root.join("a/p")).fstype("proc")),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            (
                "--bind",
                Mount::bind(root.join("b"), root.join("b")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("b/p/self/root/../.."))),
        ]);
        let expected = format!(
            "runs through {}, where a recursive bind copied the earlier mount at {}",
            root.join("b/p").display(),
            root.join("a/p").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A recursive bind copies only the mounts its source shows: a tmpfs at
    /// `a/x` that a later tmpfs at `a` covers is not below the source's mount,
    /// so `b/x` lies in the later tmpfs (through its copy at `b`), and a later
    /// mount below it is accepted.
    #[test]
    fn a_recursive_bind_copies_no_layer_its_source_covers() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        accepted(&[
            ("--mount", Mount::tmpfs(root.join("a/x"))),
            ("--mount", Mount::tmpfs(root.join("a"))),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("b/x/y"))),
        ]);
    }

    /// The same as a copy of a recursive bind's copy, through a link instead
    /// of a procfs: a recursive bind at `a/x` of a directory whose `t` links
    /// to `/`, then recursive binds from `a` to `b` and from `b` to `c`. In
    /// the kernel `c/x` is the twice copied bind, so `c/x/t` is `/`: a target
    /// through `c/x` is refused for that copy, by the name of the bind it
    /// copies.
    #[test]
    fn a_target_through_a_copy_of_a_copied_bind_is_refused() {
        let source = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", source.path().join("t")).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = cannot_tell_refusal(&[
            (
                "--bind",
                Mount::bind(source.path(), root.join("a/x")).recursive(),
            ),
            (
                "--bind",
                Mount::bind(root.join("a"), root.join("b")).recursive(),
            ),
            (
                "--bind",
                Mount::bind(root.join("b"), root.join("c")).recursive(),
            ),
            ("--mount", Mount::tmpfs(root.join("c/x/t"))),
        ]);
        let expected = format!(
            "runs through {}, where a recursive bind copied the earlier mount at {}",
            root.join("c/x").display(),
            root.join("a/x").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A bind of a path onto itself without `MS_REC` shows the source's
    /// mount without the mounts below it, so it covers them: a later bind
    /// below the earlier tmpfs is refused for the covered tmpfs.
    #[test]
    fn a_plain_bind_of_a_path_onto_itself_covers_the_mounts_below_it() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        let refused = cannot_tell_refusal(&[
            ("--mount", Mount::tmpfs(root.join("d/t"))),
            ("--mount", Mount::bind(root.join("d"), root.join("d"))),
            (
                "--bind",
                Mount::bind(source.path(), root.join("d/t/u")).recursive(),
            ),
        ]);
        let expected = format!(
            "runs through {}, an earlier mount that a later one covers",
            root.join("d/t").display()
        );
        assert!(refused.contains(&expected), "{refused}");
    }

    /// A mount that is not a bind but carries the propagation flag `flag` is,
    /// in Linux, a propagation change of the mount at its target (`path_mount`
    /// takes the propagation flags before it makes a new mount): it makes no
    /// mount, and a shared or slave one would let later mounts propagate,
    /// which the check does not follow. So it must be refused.
    fn assert_propagation_change_refused(flag: MountFlags) {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = cannot_tell_refusal(&[("--mount", Mount::tmpfs(root.join("x")).flags(flag))]);
        assert!(
            refused.contains("is not a bind but carries a propagation flag"),
            "{flag:?}: {refused}"
        );
    }

    #[test]
    fn a_propagation_change_that_is_not_a_bind_is_refused() {
        assert_propagation_change_refused(MountFlags::MS_SHARED);
    }

    #[test]
    fn a_slave_propagation_change_that_is_not_a_bind_is_refused() {
        assert_propagation_change_refused(MountFlags::MS_SLAVE);
    }

    #[test]
    fn a_private_propagation_change_that_is_not_a_bind_is_refused() {
        assert_propagation_change_refused(MountFlags::MS_PRIVATE);
    }

    #[test]
    fn an_unbindable_propagation_change_that_is_not_a_bind_is_refused() {
        assert_propagation_change_refused(MountFlags::MS_UNBINDABLE);
    }

    /// A mount that carries `MS_MOVE`, and no flag `path_mount` tests before
    /// it, moves the mount at its source to its target in Linux: it makes no
    /// new mount, and the model cannot follow the move. So it is refused.
    #[test]
    fn a_move_of_a_mount_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused =
            cannot_tell_refusal(&[("--mount", Mount::rename(root.join("a"), root.join("b")))]);
        assert!(refused.contains("carries MS_MOVE"), "{refused}");
    }

    /// A mount that carries `MS_REMOUNT`, with or without `MS_BIND`, changes
    /// the options of the mount already at its target in Linux: it makes no
    /// mount. So it is refused, like every step that makes none.
    #[test]
    fn a_remount_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        for flags in [
            MountFlags::MS_REMOUNT,
            MountFlags::MS_REMOUNT | MountFlags::MS_BIND,
        ] {
            let refused =
                cannot_tell_refusal(&[("--mount", Mount::new(root.join("x")).flags(flags))]);
            assert!(
                refused.contains("carries MS_REMOUNT"),
                "{flags:?}: {refused}"
            );
        }
    }

    /// The text of the rule that refuses every mount at `/`.
    const ROOT_RULE: &str = "would not become the guest's root: Hermit refuses every mount at /";

    /// The refusal of `plan`, which must be refused by the rule for a mount
    /// at `/` ([`ROOT_RULE`]): the plan's mounts are caller steps, each given
    /// at its own target.
    fn root_refusal(plan: &[(&'static str, Mount)]) -> String {
        let steps = plan
            .iter()
            .map(|(spelling, mount)| PlanStep::caller(spelling, mount.get_target(), mount, None))
            .collect();
        let refused = refuse_mounts_landing_on_root(steps)
            .expect_err("refused")
            .to_string();
        assert!(refused.contains(ROOT_RULE), "{refused}");
        refused
    }

    /// A recursive bind of `/` at `/` is refused by name, and with it the
    /// plan [that bind; a tmpfs at `r/d`; a tmpfs at `/..` + `r/d/l`], where
    /// the host's `r/d/l` links to `/`. The bind stacks on the root a copy of
    /// the tree as it stands before the tmpfs, and a `..` that reaches `/`
    /// steps onto the topmost mount there (`follow_dotdot`, then
    /// `step_into`, in fs/namei.c): `/..` + `r/d/l` is then the copy's `l`, a
    /// link to `/`, so the last tmpfs would land on `/`.
    #[test]
    fn a_recursive_bind_of_the_root_over_itself_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        fs::create_dir(root.join("d")).unwrap();
        std::os::unix::fs::symlink("/", root.join("d/l")).unwrap();
        let refused = root_refusal(&[
            ("--bind", Mount::bind("/", "/").recursive()),
            ("--mount", Mount::tmpfs(root.join("d"))),
            (
                "--mount",
                Mount::tmpfs(format!("/..{}", root.join("d/l").display())),
            ),
        ]);
        assert!(
            refused.starts_with("--bind source / at target / "),
            "{refused}"
        );
    }

    /// A plain bind of `/` at `/` is refused by name too, and with it the
    /// plan [a tmpfs at `r/d`; that bind; a tmpfs at `/..` + `r/d/x`]: a `..`
    /// that reaches `/` steps onto the bind, which shows the root's own
    /// mount without the tmpfs, so the last tmpfs would not land in the tmpfs
    /// at `r/d`, where the guest's own lookups go.
    #[test]
    fn a_plain_bind_of_the_root_over_itself_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let refused = root_refusal(&[
            ("--mount", Mount::tmpfs(root.join("d"))),
            ("--mount", Mount::bind("/", "/")),
            (
                "--mount",
                Mount::tmpfs(format!("/..{}", root.join("d/x").display())),
            ),
        ]);
        assert!(
            refused.starts_with("--mount source / at target / "),
            "{refused}"
        );
    }

    /// The agreement helper's caller branch: a caller step agrees only with a
    /// later installed mount at the same target from the same source, so a
    /// plan whose caller step names another source or another target, or
    /// whose two caller steps come in the other order, does not agree.
    #[test]
    fn a_caller_plan_step_agrees_only_with_the_same_mount_in_order() {
        let a = Mount::bind("/src/a", "/dst/a");
        let b = Mount::bind("/src/b", "/dst/b");
        let installed = [a.clone(), b.clone()];
        let step = |mount: &Mount| PlanStep::caller("--bind", Path::new("/given"), mount, None);
        assert_eq!(plan_agrees_with(&[step(&a), step(&b)], &installed), Ok(()));
        assert!(
            plan_agrees_with(&[step(&Mount::bind("/src/other", "/dst/a"))], &installed).is_err(),
            "a caller step from another source must not agree"
        );
        assert!(
            plan_agrees_with(&[step(&Mount::bind("/src/a", "/dst/other"))], &installed).is_err(),
            "a caller step at another target must not agree"
        );
        assert!(
            plan_agrees_with(&[step(&b), step(&a)], &installed).is_err(),
            "caller steps in the other order must not agree"
        );
    }

    /// One resolution follows at most 40 symbolic links, as Linux's
    /// `MAXSYMLINKS`: a chain of 40 links resolves to its end, and a chain of
    /// 41 is refused with `ELOOP`.
    #[test]
    fn a_resolution_follows_forty_links_and_refuses_the_forty_first() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let end = root.join("end");
        fs::create_dir(&end).unwrap();
        // chain/link0 -> chain/link1 -> ... -> chain/link{length - 1} -> end
        let chain = |name: &str, length: usize| -> PathBuf {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            for index in 0..length {
                let target = if index + 1 == length {
                    end.clone()
                } else {
                    dir.join(format!("link{}", index + 1))
                };
                std::os::unix::fs::symlink(&target, dir.join(format!("link{index}"))).unwrap();
            }
            dir.join("link0")
        };
        let tree = InstallTimeTree::default();
        assert_eq!(tree.resolve_checked(&chain("forty", 40)).unwrap(), end);
        match tree.resolve_checked(&chain("forty-one", 41)) {
            Err(Unresolved::Lookup(error)) => assert_eq!(error.raw_os_error(), Some(libc::ELOOP)),
            other => panic!("41 links must be refused with ELOOP: {other:?}"),
        }
    }

    /// The `uid=` and `gid=` options go; every other option stays, in order.
    #[test]
    fn superblock_options_leave_out_the_owner() {
        assert_eq!(
            superblock_options_as_root(b"rw,uid=1000,gid=100,inode64,huge=within_size"),
            b"rw,inode64,huge=within_size"
        );
        assert_eq!(superblock_options_as_root(b"rw,mode=700"), b"rw,mode=700");
        assert_eq!(superblock_options_as_root(b"rw"), b"rw");
    }

    /// A bind of a filesystem root (kernel root `/`) is claimed by its
    /// source device; a fresh filesystem at the same target, with its own
    /// device, is not.
    #[test]
    fn fs_root_user_bind_is_claimed_by_source_device() {
        let bind = UserBind::new(Path::new("/guest/target"), None, Some(b"0:99".to_vec()))
            .expect("a plain absolute target is showable");
        let row = |id: u64, device: &[u8]| MountRow {
            id,
            device: device.to_vec(),
            root: b"/".to_vec(),
            mountpoint: b"/guest/target".to_vec(),
        };
        let rows = [row(1, b"0:99"), row(2, b"0:100")];
        let host_rows = [(b"/tmp".to_vec(), b"/".to_vec(), b"0:99".to_vec())];
        let claimed: Vec<u64> = bind
            .rows(&rows, &host_rows, true)
            .map(|row| row.id)
            .collect();
        assert_eq!(claimed, [1]);
        let unattributed = UserBind::new(Path::new("/guest/target"), None, None)
            .expect("a plain absolute target is showable");
        assert_eq!(unattributed.rows(&rows, &host_rows, true).count(), 0);
    }

    /// `source_device` records a device only for a source that is exactly
    /// a visible host filesystem root: not a subdirectory, not a sibling
    /// sharing a byte prefix, and not a stacked row whose visible root is
    /// a subdirectory.
    #[test]
    fn source_device_requires_an_exact_filesystem_root() {
        // The row rule is tested on synthetic bytes only, never by
        // canonicalizing real host paths, whose /tmp spelling varies by
        // host.
        let mut host_rows = vec![
            (b"/".to_vec(), b"/".to_vec(), b"0:1".to_vec()),
            (b"/tmp".to_vec(), b"/".to_vec(), b"0:99".to_vec()),
        ];
        assert_eq!(
            source_device_from_rows(b"/tmp", &host_rows),
            Some(b"0:99".to_vec())
        );
        assert_eq!(
            source_device_from_rows(b"/", &host_rows),
            Some(b"0:1".to_vec())
        );
        assert_eq!(source_device_from_rows(b"/tmp/sub", &host_rows), None);
        assert_eq!(source_device_from_rows(b"/tmpx", &host_rows), None);

        host_rows.push((b"/tmp".to_vec(), b"/sub".to_vec(), b"0:100".to_vec()));
        assert_eq!(source_device_from_rows(b"/tmp", &host_rows), None);

        // The method itself, on a real existing non-root directory: its
        // synthetic row is built from the same canonical spelling the
        // method computes, so this is green on hosts that spell temp
        // directories differently (and was red while an existing source
        // gained a trailing separator).
        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let mut method_guard = IdentityGuard::empty();
        method_guard.host_rows = vec![(
            mountinfo_escape_path(&canonical),
            b"/".to_vec(),
            b"0:101".to_vec(),
        )];
        assert_eq!(
            method_guard.source_device(Some(dir.path())),
            Some(b"0:101".to_vec())
        );

        // The method wrapper still resolves the one spelling that is
        // canonical on every host.
        let mut guard = IdentityGuard::empty();
        guard.host_rows = host_rows[..2].to_vec();
        assert_eq!(
            guard.source_device(Some(Path::new("/"))),
            Some(b"0:1".to_vec())
        );
        assert_eq!(guard.source_device(None), None);
    }

    /// A rewrite for a mount the snapshot lacks (a user bind's recursive copy
    /// whose host directory was removed, detaching it) is dropped; every
    /// other rewrite stays, in order (minibeads dh-dt0n).
    #[test]
    fn rewrites_of_snapshot_drop_a_mount_that_left_the_namespace() {
        let rewrite = |raw_mount_id| MountInfoRootRewrite {
            raw_mount_id,
            deterministic_root: b"/".to_vec(),
            raw_root_prefix: None,
            deterministic_root_prefix: None,
            raw_mountpoint_prefix: None,
            deterministic_mountpoint_prefix: None,
        };
        let kept = rewrites_of_snapshot(vec![rewrite(30), rewrite(40), rewrite(10)], &[10, 30, 1]);
        assert_eq!(
            kept.iter()
                .map(|rewrite| rewrite.raw_mount_id)
                .collect::<Vec<_>>(),
            [30, 10]
        );
    }

    /// Installing one mount of a plan compares a number of mountpoints set by
    /// the paths it resolves (their ancestors), never by how many mounts the
    /// plan installed before it. A plan holds one bind per entry of the
    /// staged `/etc` (hundreds on a typical host), so a lookup that compared
    /// every earlier mount made a launch quadratic in the plan's length. A
    /// count of comparisons, not time: the last of many sibling binds, shaped
    /// exactly like the first, may cost no more probes than the first did.
    #[test]
    fn installing_a_mount_costs_no_more_however_many_mounts_precede_it() {
        const SIBLINGS: usize = 256;
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let mut tree = InstallTimeTree::default();
        tree.install(&container_proc_mount());
        let probes = (0..SIBLINGS)
            .map(|index| {
                let name = format!("entry{index:04}");
                let before = tree.probes.get();
                tree.install(&Mount::bind(
                    root.join("host").join(&name),
                    root.join("stage").join(&name),
                ));
                tree.probes.get() - before
            })
            .collect::<Vec<_>>();
        let (first, last) = (probes[0], probes[SIBLINGS - 1]);
        assert!(first > 0, "the count observed no lookup: {probes:?}");
        assert!(
            last <= first,
            "installing bind {SIBLINGS} of {SIBLINGS} compared {last} mountpoints, \
             the first only {first}: a lookup's cost grows with the plan"
        );
    }

    /// [`InstallTimeTree`] resolves what a scan of every layer resolved (the
    /// lookup it replaced, kept here as the reference): for every path, the
    /// latest mount at the deepest mountpoint at or above it, or the host
    /// where there is none. Checked after each install of every order of a
    /// plan that exercises each rule: one mountpoint mounted three times,
    /// once spelled with a trailing slash (the latest wins), nested
    /// mountpoints installed in either order (the deeper wins even when
    /// installed first), `/` itself, a fresh filesystem over a host bind and
    /// under one, a bind whose source an earlier mount may cover, and paths
    /// that no mount, or only `/`, covers.
    #[test]
    fn install_time_tree_resolves_what_a_scan_of_every_layer_resolves() {
        fn scan(layers: &[(PathBuf, Backing)], path: &Path) -> Backing {
            let layer = layers
                .iter()
                .enumerate()
                .filter_map(|(index, (mountpoint, backing))| {
                    let rest = path.strip_prefix(mountpoint).ok()?;
                    Some((mountpoint.components().count(), index, rest, backing))
                })
                .max_by_key(|(depth, index, _, _)| (*depth, *index));
            match layer {
                None => Backing::Host(path.to_path_buf()),
                Some((_, _, rest, Backing::Host(source))) => {
                    Backing::Host(if rest.as_os_str().is_empty() {
                        source.clone()
                    } else {
                        source.join(rest)
                    })
                }
                Some((_, _, _, Backing::Fresh)) => Backing::Fresh,
                Some((_, _, _, Backing::Opaque)) => Backing::Opaque,
            }
        }
        fn orders(items: &[usize]) -> Vec<Vec<usize>> {
            if items.is_empty() {
                return vec![Vec::new()];
            }
            (0..items.len())
                .flat_map(|position| {
                    let mut rest = items.to_vec();
                    let first = rest.remove(position);
                    orders(&rest).into_iter().map(move |mut order| {
                        order.insert(0, first);
                        order
                    })
                })
                .collect()
        }
        // Nothing exists below `root`: no path the tree resolves crosses a
        // symbolic link, so each mount's mountpoint is its target as spelled.
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        let at = |rest: &str| root.join(rest);
        let plan = [
            Mount::bind(at("one"), at("a")),
            Mount::tmpfs(at("a/b")),
            Mount::bind(at("two"), at("a/")),
            Mount::bind(at("over-root"), "/"),
            Mount::bind(at("a/three"), at("a/b/c")),
            Mount::bind(at("four"), at("a")),
        ];
        let paths = [
            PathBuf::from("/"),
            PathBuf::from("/x"),
            at("a"),
            at("a/"),
            at("a/b"),
            at("a/b/c"),
            at("a/b/c/d"),
            at("a/bc"),
            at("ab"),
            at("a/x/y"),
            at("one/z"),
        ];
        let mut compared = 0;
        for order in orders(&(0..plan.len()).collect::<Vec<_>>()) {
            let mut tree = InstallTimeTree::default();
            let mut layers = Vec::new();
            for index in std::iter::once(None).chain(order.into_iter().map(Some)) {
                if let Some(index) = index {
                    let mount = &plan[index];
                    let mountpoint = mount.get_target().components().collect::<PathBuf>();
                    let backing = match mount.get_source().filter(|_| is_bind_mount(mount)) {
                        Some(source) => scan(&layers, source),
                        None => Backing::Fresh,
                    };
                    assert_eq!(tree.install(mount).0, Some(mountpoint.clone()));
                    layers.push((mountpoint, backing));
                }
                for path in &paths {
                    assert_eq!(
                        tree.backing_of(path),
                        scan(&layers, path),
                        "{path:?} over {layers:?}"
                    );
                    compared += 1;
                }
            }
        }
        assert_eq!(compared, 720 * 7 * paths.len());
    }

    /// Each installation's mountpoint is the one its target resolved to when
    /// the setup installed it, over the plan's earlier mounts: a bind at
    /// opt/x crosses the symbolic link x -> foo in the first bind at opt, so
    /// it is recorded at foo, and the later bind that replaces opt (whose x
    /// links to bar) changes nothing recorded (the provenance finding of
    /// round 2 of https://github.com/rrnewton/hermit/issues/4213, K3a). Only
    /// a recursive bind records its source, and a remount records nothing.
    #[test]
    fn installations_record_their_install_time_mountpoints() {
        let scratch = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(scratch.path()).unwrap();
        for dir in ["a", "c", "item", "foo", "bar", "opt"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("foo"), root.join("a/x")).unwrap();
        std::os::unix::fs::symlink(root.join("bar"), root.join("c/x")).unwrap();
        let plan = [
            PlannedMount::hermit(container_proc_mount()),
            PlannedMount::hermit(Mount::bind(root.join("a"), root.join("opt")).recursive()),
            PlannedMount::hermit(Mount::bind(root.join("item"), root.join("opt/x"))),
            PlannedMount::hermit(Mount::bind(root.join("c"), root.join("opt"))),
            PlannedMount::backend(
                Mount::new(root.join("opt"))
                    .flags(MountFlags::MS_BIND | MountFlags::MS_REMOUNT | MountFlags::MS_RDONLY),
            ),
        ];
        let installations = installations_of(&plan);
        let escaped = |path: &Path| vec![mountinfo_escape_path(path)];
        assert_eq!(installations[0].mountpoints, escaped(Path::new("/proc")));
        assert_eq!(installations[1].mountpoints, escaped(&root.join("opt")));
        assert_eq!(installations[1].sources, escaped(&root.join("a")));
        assert_eq!(installations[2].mountpoints, escaped(&root.join("foo")));
        assert!(
            installations[2].sources.is_empty(),
            "a plain bind copies nothing"
        );
        assert_eq!(installations[3].mountpoints, escaped(&root.join("opt")));
        assert!(
            installations[4].mountpoints.is_empty(),
            "a remount makes no row"
        );
        assert!(installations[4].backend);
        // After the replacement, the same target would resolve to bar.
        let mut tree = InstallTimeTree::default();
        for planned in &plan[..4] {
            tree.install(&planned.mount);
        }
        assert_eq!(tree.resolve(&root.join("opt/x")), root.join("bar"));
    }

    /// How long a signalled test child may take to exit before it counts as
    /// having ignored the signal. A child that honours it exits within
    /// microseconds; this only bounds the failing case.
    const STOP_SIGNAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

    /// Run `body` in a forked process, so that the process-wide signal
    /// dispositions and namespaces it changes cannot reach the test harness or
    /// any other test running beside it.
    fn in_isolated_process<T>(body: impl FnMut() -> Result<T, String>) -> T
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        Container::new()
            .checked_run(body)
            .expect("the isolated test process should run to completion")
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn set_default_stop_dispositions() -> Result<(), String> {
        let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        for signal in CONTAINER_INIT_STOP_SIGNALS {
            // SAFETY: the default action installs no handler.
            unsafe { sigaction(signal, &default) }.map_err(|error| format!("{signal}: {error}"))?;
        }
        Ok(())
    }

    /// Enter a new user and PID namespace, so that the next child this process
    /// forks is PID 1 of that namespace: a namespace init, like the container
    /// init, for which the kernel discards `SIG_DFL` signals from outside.
    fn enter_new_pid_namespace() -> Result<(), String> {
        // SAFETY: `unshare` touches no caller memory. This process is a fresh
        // fork and has one thread, as a new user namespace requires.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWPID) } == -1 {
            return Err(format!("unshare: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Fork a child that runs `prepare`, reports through a pipe that it has
    /// done so, and then waits for signals forever without installing any
    /// handler of its own. Returns the child's pid once it has reported.
    fn fork_waiting_child(prepare: fn() -> bool) -> Result<libc::pid_t, String> {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a correctly sized out-parameter.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
            return Err(format!("pipe: {}", io::Error::last_os_error()));
        }
        // SAFETY: the parent is single-threaded, and the child calls only
        // `prepare`, then async-signal-safe functions, and never returns.
        match unsafe { libc::fork() } {
            -1 => Err(format!("fork: {}", io::Error::last_os_error())),
            0 => unsafe {
                libc::close(fds[0]);
                if !prepare() {
                    libc::_exit(99);
                }
                libc::write(fds[1], [1u8].as_ptr().cast(), 1);
                libc::close(fds[1]);
                loop {
                    libc::pause();
                }
            },
            child => {
                let mut ready = 0u8;
                // SAFETY: both descriptors came from the pipe above, and
                // `ready` is a one-byte buffer that outlives the read.
                let read = unsafe {
                    libc::close(fds[1]);
                    let read = libc::read(fds[0], (&mut ready as *mut u8).cast(), 1);
                    libc::close(fds[0]);
                    read
                };
                if read != 1 {
                    return Err(format!(
                        "child {child} exited without reporting that it was ready, so its \
                         preparation failed"
                    ));
                }
                Ok(child)
            }
        }
    }

    /// Send `signal` to `child` and wait for it to exit. Returns its raw wait
    /// status, or `None` if it was still running [`STOP_SIGNAL_BUDGET`] later,
    /// in which case it is killed and reaped.
    fn signal_and_reap(child: libc::pid_t, signal: Signal) -> Result<Option<i32>, String> {
        // SAFETY: `kill` takes a pid and a signal number and touches no caller
        // memory. `child` is our own unreaped child.
        if unsafe { libc::kill(child, signal as libc::c_int) } == -1 {
            return Err(format!(
                "kill({child}, {signal}): {}",
                io::Error::last_os_error()
            ));
        }
        let deadline = std::time::Instant::now() + STOP_SIGNAL_BUDGET;
        loop {
            let mut status = 0;
            // SAFETY: `status` is a valid out-parameter for waitpid(2).
            match unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) } {
                reaped if reaped == child => return Ok(Some(status)),
                -1 => return Err(format!("waitpid({child}): {}", io::Error::last_os_error())),
                _ => {}
            }
            if std::time::Instant::now() >= deadline {
                // SAFETY: as above. SIGKILL reaches a namespace init from its
                // parent namespace, so the blocking wait returns.
                unsafe {
                    libc::kill(child, libc::SIGKILL);
                    libc::waitpid(child, &mut status, 0);
                }
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn describe_wait_status(status: Option<i32>) -> String {
        match status {
            None => format!("still running {STOP_SIGNAL_BUDGET:?} after the signal"),
            Some(status) if libc::WIFEXITED(status) => {
                format!("exited {}", libc::WEXITSTATUS(status))
            }
            Some(status) if libc::WIFSIGNALED(status) => {
                format!("killed by signal {}", libc::WTERMSIG(status))
            }
            Some(status) => format!("wait status {status:#x}"),
        }
    }

    /// The window the bridge closes, reproduced without timing: the namespace
    /// init is forked while the bridge is installed and never installs a
    /// handler of its own, so every signal here arrives before the init has
    /// armed anything. Without the bridge the kernel discards all three and the
    /// init is still running when the budget expires.
    #[test]
    fn a_namespace_init_honours_stop_signals_sent_before_it_arms() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        for signal in CONTAINER_INIT_STOP_SIGNALS {
            let status = in_isolated_process(|| {
                set_default_stop_dispositions()?;
                let _bridge = ContainerInitStopSignalBridge::install()
                    .map_err(|error| format!("{error:#}"))?;
                enter_new_pid_namespace()?;
                let init = fork_waiting_child(|| true)?;
                signal_and_reap(init, signal)
            });
            assert!(
                status.is_some_and(|status| libc::WIFEXITED(status)
                    && libc::WEXITSTATUS(status) == 128 + signal as i32),
                "{signal}: a namespace init that had not armed its own handlers should \
                 exit {}, as `on_container_init_stop_signal` does; it {}",
                128 + signal as i32,
                describe_wait_status(status)
            );
        }
    }

    /// The bridge must not change what a stop signal does to the process that
    /// holds it: the `hermit` process still dies from the signal itself, with
    /// the wait status `SIG_DFL` would have given it.
    #[test]
    fn the_process_holding_the_bridge_still_dies_from_stop_signals() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        fn hold_the_bridge() -> bool {
            if set_default_stop_dispositions().is_err() {
                return false;
            }
            match ContainerInitStopSignalBridge::install() {
                Ok(bridge) => {
                    std::mem::forget(bridge);
                    true
                }
                Err(_) => false,
            }
        }
        for signal in CONTAINER_INIT_STOP_SIGNALS {
            let status = in_isolated_process(|| {
                let holder = fork_waiting_child(hold_the_bridge)?;
                signal_and_reap(holder, signal)
            });
            assert!(
                status
                    .is_some_and(|status| libc::WIFSIGNALED(status)
                        && libc::WTERMSIG(status) == signal as i32),
                "{signal}: the process holding the bridge should be killed by {signal}; it {}",
                describe_wait_status(status)
            );
        }
    }

    /// Only `SIG_DFL` is bridged, and dropping the guard restores exactly
    /// what was there before.
    #[test]
    fn the_bridge_leaves_ignored_and_handled_signals_alone_and_restores_the_default() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        extern "C" fn someone_elses_handler(_signal: libc::c_int) {}
        let dispositions = in_isolated_process(|| {
            let read = || -> Result<Vec<libc::sighandler_t>, String> {
                CONTAINER_INIT_STOP_SIGNALS
                    .into_iter()
                    .map(|signal| {
                        current_signal_action(signal)
                            .map(|action| action.sa_sigaction)
                            .map_err(|error| format!("{error:#}"))
                    })
                    .collect()
            };
            let actions = [
                SigHandler::SigDfl,
                SigHandler::SigIgn,
                SigHandler::Handler(someone_elses_handler),
            ];
            for (signal, handler) in CONTAINER_INIT_STOP_SIGNALS.into_iter().zip(actions) {
                let action = SigAction::new(handler, SaFlags::empty(), SigSet::empty());
                // SAFETY: the handler does nothing, and it is never invoked.
                unsafe { sigaction(signal, &action) }
                    .map_err(|error| format!("{signal}: {error}"))?;
            }
            let before = read()?;
            let bridge =
                ContainerInitStopSignalBridge::install().map_err(|error| format!("{error:#}"))?;
            let during = read()?;
            let installed = bridge.handler;
            drop(bridge);
            Ok((before, during, read()?, installed))
        });
        // Compare the values the kernel reports rather than function addresses
        // taken here, which Rust does not promise are unique.
        let (before, during, after, installed) = dispositions;
        let other = before[2];
        assert_eq!(
            before[..2],
            [libc::SIG_DFL, libc::SIG_IGN],
            "SIGTERM starts at SIG_DFL and SIGINT at SIG_IGN"
        );
        assert!(
            ![libc::SIG_DFL, libc::SIG_IGN, installed].contains(&other),
            "SIGHUP starts at a handler that is not the bridge"
        );
        assert_eq!(
            during,
            vec![installed, libc::SIG_IGN, other],
            "only SIGTERM, the signal at SIG_DFL, is bridged while the guard is held"
        );
        assert_eq!(
            after, before,
            "dropping the guard restores every disposition it found"
        );
    }

    /// A `hermit` process that is itself PID 1 cannot be told apart from a
    /// container init with its own PID namespace, so the bridge stays out of
    /// the way rather than guessing which of the two it is running in.
    #[test]
    fn the_bridge_is_not_installed_by_a_process_that_is_pid_1() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        fn install_as_pid_1() -> bool {
            // SAFETY: getpid(2) has no preconditions.
            if unsafe { libc::getpid() } != 1 || set_default_stop_dispositions().is_err() {
                return false;
            }
            let Ok(bridge) = ContainerInitStopSignalBridge::install() else {
                return false;
            };
            let untouched = CONTAINER_INIT_STOP_SIGNALS.into_iter().all(|signal| {
                current_signal_action(signal)
                    .is_ok_and(|action| action.sa_sigaction == libc::SIG_DFL)
            });
            drop(bridge);
            untouched
        }
        // A child whose check fails exits before reporting, which fails here.
        in_isolated_process(|| {
            enter_new_pid_namespace()?;
            let init = fork_waiting_child(install_as_pid_1)?;
            signal_and_reap(init, Signal::SIGKILL).map(drop)
        });
    }

    /// Detcore's placeholder directory is a fresh tmpfs, read-only, holding
    /// nothing and unable to hold a set-user-ID, device or executable file,
    /// installed at procfs's own empty mount point right after the
    /// container's `/proc`, as plumbing the guest's mount table leaves out.
    #[test]
    fn the_placeholder_directory_is_a_hidden_empty_read_only_tmpfs() {
        let mount = directory_placeholder_mount(DIRECTORY_PLACEHOLDER);
        assert_eq!(
            mount,
            Mount::tmpfs("/proc/fs/nfsd")
                .source("hermit")
                .flags(
                    MountFlags::MS_RDONLY
                        | MountFlags::MS_NOSUID
                        | MountFlags::MS_NODEV
                        | MountFlags::MS_NOEXEC
                )
                .data("mode=0555,size=4k,nr_inodes=1")
        );
        let plan = [
            PlannedMount::hermit(container_proc_mount()),
            PlannedMount::placeholder(mount),
        ];
        let installations = installations_of(&plan);
        assert_eq!(
            installations[1].mountpoints,
            vec![mountinfo_escape_path(Path::new("/proc/fs/nfsd"))]
        );
        assert!(installations[1].sources.is_empty(), "a fresh filesystem");
        assert!(!installations[0].backend);
        assert!(installations[1].backend, "left out of the guest's table");
    }

    /// A later mount whose target resolves, when the setup installs it, to
    /// the placeholder directory's mountpoint or one above it covers the
    /// placeholder, by any spelling: `/proc` and `/proc/fs/nfsd/../..` do; a
    /// mount beside it, or on it from below, does not.
    #[test]
    fn a_later_mount_covers_the_placeholder_directory_by_any_spelling() {
        let plan = |target: &str| {
            vec![
                PlannedMount::hermit(container_proc_mount()),
                PlannedMount::placeholder(directory_placeholder_mount(DIRECTORY_PLACEHOLDER)),
                PlannedMount::hermit(Mount::tmpfs(target)),
            ]
        };
        for target in [
            "/",
            "/proc",
            "/proc/fs",
            "/proc/fs/nfsd",
            "/proc/fs/nfsd/../..",
            "/proc/./fs",
        ] {
            assert!(later_mount_covers(&plan(target), 1), "{target}");
        }
        for target in ["/tmp", "/proc/sys", "/procfs", "/proc/fs/nfsd/x"] {
            assert!(!later_mount_covers(&plan(target), 1), "{target}");
        }
    }

    /// Under an image root every row is the setup's and the table shows it,
    /// except the placeholder directory's, which it leaves out as plumbing:
    /// the guest's mount table is the image's own, and a descriptor on the
    /// placeholder reports `/proc`'s mount. A tmpfs of the image's elsewhere
    /// stays shown.
    #[test]
    fn an_image_roots_table_leaves_the_placeholder_directory_out() {
        let rows = detcore_model::container_mounts::parse_container_mounts(
            b"2201 1990 0:40 / / ro,noatime - btrfs /dev/md0 rw\n\
              2202 2201 0:41 / /proc rw,relatime - proc none rw\n\
              2203 2202 0:42 / /proc/fs/nfsd ro,nosuid,nodev,noexec,relatime - tmpfs hermit ro,size=4k\n\
              2204 2201 0:43 / /run rw,nosuid,nodev,relatime - tmpfs tmpfs rw\n\
              2205 2201 0:44 / /dev/pts rw,nosuid,noexec,relatime - devpts none rw\n",
        )
        .expect("the rows parse");
        let mut guard = IdentityGuard::empty();
        guard.set_image_root();
        guard.set_directory_placeholder(Some(PathBuf::from(DIRECTORY_PLACEHOLDER)));
        let table = guard
            .container_mount_table_of(rows.clone())
            .expect("an image root's table")
            .expect("an image root records its table");
        assert_eq!(
            table.shown_mount_ids(),
            std::collections::BTreeSet::from([2201, 2202, 2204, 2205])
        );
        assert_eq!(table.shown_mount_id(2203), 2202);
        // Without a placeholder directory every row is shown.
        guard.set_directory_placeholder(None);
        let table = guard
            .container_mount_table_of(rows)
            .expect("an image root's table")
            .expect("an image root records its table");
        assert_eq!(
            table.shown_mount_ids(),
            std::collections::BTreeSet::from([2201, 2202, 2203, 2204, 2205])
        );
    }

    /// What a process in a container with the placeholder directory finds
    /// there: its filesystem type, whether it is read-only, how many entries
    /// it holds, what a `mkdir` in it gets, and whether a procfs of its own
    /// still mounts.
    fn placeholder_directory_facts() -> Result<(i64, bool, usize, i32, i32), String> {
        let mut statfs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path is NUL-terminated and `statfs` is writable.
        if unsafe { libc::statfs(c"/proc/fs/nfsd".as_ptr(), statfs.as_mut_ptr()) } != 0 {
            return Err(format!("statfs: {}", io::Error::last_os_error()));
        }
        // SAFETY: statfs returned 0, so it initialized `statfs`.
        let statfs = unsafe { statfs.assume_init() };
        let mut statvfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: the path is NUL-terminated and `statvfs` is writable.
        if unsafe { libc::statvfs(c"/proc/fs/nfsd".as_ptr(), statvfs.as_mut_ptr()) } != 0 {
            return Err(format!("statvfs: {}", io::Error::last_os_error()));
        }
        // SAFETY: statvfs returned 0, so it initialized `statvfs`.
        let read_only = unsafe { statvfs.assume_init() }.f_flag & libc::ST_RDONLY != 0;
        let entries = fs::read_dir("/proc/fs/nfsd")
            .map_err(|error| error.to_string())?
            .count();
        // SAFETY: the path is NUL-terminated.
        let mkdir = unsafe { libc::mkdir(c"/proc/fs/nfsd/x".as_ptr(), 0o755) };
        let mkdir_errno = if mkdir == 0 {
            0
        } else {
            io::Error::last_os_error().raw_os_error().unwrap_or(0)
        };
        let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
        let target = std::ffi::CString::new(scratch.path().as_os_str().as_encoded_bytes())
            .map_err(|error| error.to_string())?;
        // SAFETY: every string is NUL-terminated; the data pointer may be null.
        let mounted = unsafe {
            libc::mount(
                c"proc".as_ptr(),
                target.as_ptr(),
                c"proc".as_ptr(),
                0,
                std::ptr::null(),
            )
        };
        let mount_errno = if mounted == 0 {
            // SAFETY: the path is NUL-terminated.
            unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
            0
        } else {
            io::Error::last_os_error().raw_os_error().unwrap_or(0)
        };
        Ok((statfs.f_type, read_only, entries, mkdir_errno, mount_errno))
    }

    /// The placeholder directory mounts in the container's user namespace,
    /// on its own procfs, and leaves the guest free to mount a procfs of its
    /// own, as procfs permits a submount on a permanently empty directory
    /// (`mnt_already_visible`).
    #[test]
    fn the_placeholder_directory_mounts_and_leaves_procfs_mountable() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let facts = Container::new()
            .checked_run(|| {
                let mut container = default_container(false).unwrap();
                container.mount(directory_placeholder_mount(DIRECTORY_PLACEHOLDER));
                container
                    .checked_run(placeholder_directory_facts)
                    .map_err(|error| format!("{error:?}"))?
            })
            .unwrap()
            .expect("the placeholder directory should mount over procfs's empty mount point");
        assert_eq!(
            facts,
            (0x0102_1994, true, 0, libc::EROFS, 0),
            "(f_type TMPFS_MAGIC, read-only, empty, mkdir EROFS, a procfs of its own mounts)"
        );
    }

    fn namespace_proc_contents() -> Result<(String, String), String> {
        Ok((
            fs::read_to_string("/proc/mounts").map_err(|error| error.to_string())?,
            fs::read_to_string("/proc/self/status").map_err(|error| error.to_string())?,
        ))
    }

    #[test]
    fn default_container_uses_readonly_proc_fallback() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        // The outer child confines the irreversible seccomp filter to this test.
        let (mounts, status) = Container::new()
            .checked_run(|| {
                readonly_proc::deny_writable_mounts().map_err(|error| error.to_string())?;
                default_container(false)
                    .unwrap()
                    .checked_run(namespace_proc_contents)
                    .map_err(|error| format!("{error:?}"))?
            })
            .unwrap()
            .expect("default container should retry its denied proc mount read-only");
        readonly_proc::assert_readonly_proc(&mounts, &status, 1);
    }

    #[test]
    fn image_container_uses_readonly_proc_fallback() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let rootfs = tempfile::tempdir().unwrap();
        let tmpfs = tempfile::tempdir().unwrap();
        for directory in ["proc", "tmp", "dev/pts"] {
            fs::create_dir_all(rootfs.path().join(directory)).unwrap();
        }
        for node in crate::app::image::DEV_BIND_TARGETS {
            File::create(rootfs.path().join("dev").join(node)).unwrap();
        }

        let (mounts, status) = Container::new()
            .checked_run(|| {
                readonly_proc::deny_writable_mounts().map_err(|error| error.to_string())?;
                let (mut container, _identity) = image_container(
                    rootfs.path(),
                    tmpfs.path(),
                    false,
                    None,
                    true,
                    true,
                    ImageContainerOpts {
                        bind_kvm: false,
                        workdir_binds: &[],
                        mounts: &[],
                    },
                )
                .map_err(|error| error.to_string())?;
                // This closure is already loaded, so the image needs no executable
                // or libraries. It reads the proc mount after entering the chroot.
                container
                    .checked_run(namespace_proc_contents)
                    .map_err(|error| format!("{error:?}"))?
            })
            .unwrap()
            .expect("image container should retry its denied proc mount read-only");
        readonly_proc::assert_readonly_proc(&mounts, &status, 1);
    }

    /// The image cache can live on a filesystem mounted `nosuid,nodev` outside
    /// Hermit's user namespace (a hardened `/tmp`, a CI sandbox's scratch
    /// tmpfs). The kernel locks those flags on the mount copied into Hermit's
    /// namespace, so the read-only remount of the image root must restate them.
    /// A remount that asks only for `MS_RDONLY` fails with EPERM and the image
    /// container never starts. This builds that filesystem in an outer user
    /// namespace, so the result does not depend on how the host mounted its
    /// temporary directory, and checks that the image root comes up read-only
    /// with both locked flags still present.
    #[test]
    fn image_container_accepts_a_rootfs_on_a_nosuid_nodev_filesystem() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        fn root_mount_flags() -> Result<(bool, bool, bool), String> {
            let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: the path is a valid NUL-terminated string and `stat` is a
            // correctly sized out-parameter that is read only on success.
            let rc = unsafe { libc::statvfs(c"/".as_ptr(), stat.as_mut_ptr()) };
            if rc != 0 {
                return Err(format!("statvfs /: {}", io::Error::last_os_error()));
            }
            // SAFETY: statvfs returned 0, so it initialized `stat`.
            let flags = unsafe { stat.assume_init() }.f_flag;
            Ok((
                flags & libc::ST_RDONLY != 0,
                flags & libc::ST_NOSUID != 0,
                flags & libc::ST_NODEV != 0,
            ))
        }

        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().to_owned();
        let flags = Container::new()
            .map_root()
            .mount(Mount::tmpfs(&base_path).flags(MountFlags::MS_NOSUID | MountFlags::MS_NODEV))
            .checked_run(move || -> Result<(bool, bool, bool), String> {
                let rootfs = base_path.join("rootfs");
                let tmpfs = base_path.join("scratch");
                for directory in ["proc", "tmp", "dev/pts"] {
                    fs::create_dir_all(rootfs.join(directory)).map_err(|e| e.to_string())?;
                }
                for node in crate::app::image::DEV_BIND_TARGETS {
                    File::create(rootfs.join("dev").join(node)).map_err(|e| e.to_string())?;
                }
                fs::create_dir(&tmpfs).map_err(|e| e.to_string())?;
                let (mut container, _identity) = image_container(
                    &rootfs,
                    &tmpfs,
                    false,
                    None,
                    true,
                    true,
                    ImageContainerOpts {
                        bind_kvm: false,
                        workdir_binds: &[],
                        mounts: &[],
                    },
                )
                .map_err(|error| error.to_string())?;
                container
                    .checked_run(root_mount_flags)
                    .map_err(|error| format!("{error:?}"))?
            })
            .expect("run the outer namespace holding the nosuid,nodev filesystem")
            .expect("an image root on a nosuid,nodev filesystem must mount read-only");
        assert_eq!(
            flags,
            (true, true, true),
            "image root (read-only, nosuid, nodev) flags inside the container"
        );
    }

    /// ⚠️ RECORD MODE REACHES THE SAME POLICY BY A DIFFERENT CHANNEL, and for
    /// one release the two channels disagreed about what happened.
    ///
    /// `hermit run` sets `shutdown_on_unsupported_syscall`, so a refusal calls
    /// `unrecoverable_shutdown` and the STATUS carries the meaning (122).
    /// `hermit record` sets `exit_on_unsupported_syscall` with
    /// `shutdown_on_unsupported_syscall: false` (metadata.rs), so it returns a
    /// typed `UnsupportedSyscallError` through Reverie and produces no status of
    /// its own -- arriving as an ordinary reported error, i.e. 125 and
    /// `class=container-child-exit`, "hermit broke", for a decision hermit made
    /// on purpose.
    ///
    /// Set the kind back to `FailureKind::Error` and this fails.
    #[test]
    fn a_refusal_reported_through_the_error_channel_is_still_a_refusal() {
        let refusal = SerializableError::from(anyhow::Error::new(
            detcore::UnsupportedSyscallError(reverie::syscalls::Sysno::kexec_load),
        ));
        assert_eq!(
            refusal.kind(),
            FailureKind::PolicyRefusal,
            "an UnsupportedSyscallError must be classified at the boundary, which is the \
             last place its TYPE still exists -- past it everything is strings"
        );

        let classified = classify_container_result::<()>(Ok(Err(refusal)))
            .expect_err("a refusal is not a success");
        assert!(
            classified.downcast_ref::<PolicyRefusal>().is_some(),
            "record mode must report the same class as run mode for the same policy"
        );
        assert!(
            classified.downcast_ref::<ContainerChildPanic>().is_none(),
            "a refusal is not a panic"
        );
        // ⚠️ THE CAUSE MUST SURVIVE. `PolicyRefusal` says the reason is above; on
        // this path the reason exists ONLY in this chain, so replacing the error
        // rather than contextualising it would delete the only diagnostic naming
        // WHICH syscall while still claiming it was printed.
        assert!(
            format!("{classified:#}").contains("kexec_load"),
            "the refused syscall must survive into the reported chain: {classified:#}"
        );

        // ⚠️ CONTROL: an ordinary reported error must NOT become a refusal, or
        // this arm would relabel every child-reported failure as deliberate.
        let ordinary = SerializableError::from(anyhow::anyhow!("something broke"));
        assert_eq!(ordinary.kind(), FailureKind::Error);
        let classified = classify_container_result::<()>(Ok(Err(ordinary)))
            .expect_err("an error is not a success");
        assert!(classified.downcast_ref::<PolicyRefusal>().is_none());
    }

    /// A container child that exits 125 after its choice session left the
    /// note (`choice_internal_note`) is the child's exit with the
    /// choice-internal cause as context, and a 125 that left no note is the
    /// bare child exit. The child is a fork that ends a real session through
    /// its internal-fault path, a second announcement before the first one's
    /// draw, whose exit hook (installed by `arm`) writes the shared note
    /// before the exit, as in a container child.
    #[test]
    fn a_child_exit_after_the_choice_fault_note_is_a_choice_internal_failure() {
        // The note and the session's exit hook belong to the whole process.
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        crate::app::choice_internal_note::arm().unwrap();
        let mut session = detcore::choice::ChoiceSession::new(
            Box::new(detcore::choice::TapeSource::new(Vec::new())),
            None,
        );
        let thread = detcore_model::pid::DetTid::from_raw(1);
        // SAFETY: glibc's fork, from a copy that runs only this test; the child
        // only drives the session to its exit.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork: {}", std::io::Error::last_os_error());
        if child == 0 {
            let _ = session.announce(thread, detcore::choice::ChoiceSite::Priority);
            let _ = session.announce(thread, detcore::choice::ChoiceSite::Priority);
            // SAFETY: not reached; the second announcement exits the process.
            unsafe { libc::_exit(0) };
        }
        let mut raw = 0;
        // SAFETY: waits for the child forked above.
        assert_eq!(unsafe { libc::waitpid(child, &mut raw, 0) }, child);
        let status = ExitStatus::from_raw(raw);
        assert_eq!(status.code(), Some(HERMIT_INTERNAL_FAILURE_EXIT));

        let classified = classify_container_result::<()>(Err(RunError::ExitStatus(status)))
            .expect_err("a child's exit 125 is not a success");
        assert!(
            classified.downcast_ref::<ChoiceInternalFault>().is_some(),
            "{classified:#}"
        );
        assert!(
            matches!(
                classified.downcast_ref::<ContainerChildExit>(),
                Some(ContainerChildExit(exit)) if *exit == status
            ),
            "{classified:#}"
        );

        // Read once: a later 125 that left no note is the bare child exit.
        let classified = classify_container_result::<()>(Err(RunError::ExitStatus(status)))
            .expect_err("a child's exit 125 is not a success");
        assert!(
            classified.downcast_ref::<ChoiceInternalFault>().is_none(),
            "{classified:#}"
        );
        assert!(
            classified.downcast_ref::<ContainerChildExit>().is_some(),
            "{classified:#}"
        );
    }

    #[tokio::test]
    async fn typed_terminal_refusal_and_io_keep_distinct_container_classes() {
        use detcore::preemptions::PreemptionRecord;
        use detcore::preemptions::boundary_recording::BoundaryRecording;
        use detcore::preemptions::boundary_recording::Recording;
        use detcore_model::pid::DetTid;
        use detcore_model::schedule::SchedEvent;
        use detcore_model::schedule::boundary::Record;
        use detcore_model::schedule::boundary::Schedule;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("terminal.json");
        // Synthetic data stating the qualified test metric, which the run
        // prepared below admits on a host whose profile qualifies.
        let recording = Recording::Boundaries(
            BoundaryRecording::new(
                PreemptionRecord::default().with_identity(Some(
                    detcore::preemptions::HistoryIdentity::Known(
                        reverie::pmu_config::RcbMetric::ConditionalBranchesRetiredUserV1,
                    ),
                )),
                Schedule::new(vec![Record::Event(SchedEvent::branches(
                    DetTid::from_raw(1),
                    1,
                ))])
                .unwrap(),
            )
            .unwrap(),
        );
        std::fs::write(&path, recording.encode().unwrap()).unwrap();
        let config = hermit::prepare_backend_config(
            detcore::Config {
                sequentialize_threads: true,
                strict_schedule_boundaries: true,
                replay_schedule_from: Some(path),
                record_preemptions: false,
                ..detcore::Config::default()
            },
            hermit::Backend::Ptrace,
        );
        let error = detcore::GlobalState::init_for_external_scheduler(&config)
            .clean_up(false, &None)
            .await
            .unwrap_err();
        assert!(error.is::<detcore::TerminalReplayRefusal>());
        let serialized = SerializableError::from(Error::new(reverie::Error::Tool(error)));
        assert_eq!(serialized.kind(), FailureKind::PolicyRefusal);
        let classified = classify_container_result::<()>(Ok(Err(serialized))).unwrap_err();
        assert!(classified.is::<PolicyRefusal>());
        assert!(!classified.is::<ContainerChildPanic>());
        assert!(format!("{classified:#}").contains("Incomplete"));
        for error in [
            Error::new(std::io::Error::other("summary output failed")),
            Error::msg("terminal replay refusal: slice-boundary protocol refusal"),
        ] {
            let serialized = SerializableError::from(error);
            assert_eq!(serialized.kind(), FailureKind::Error);
            let classified = classify_container_result::<()>(Ok(Err(serialized))).unwrap_err();
            assert!(!classified.is::<PolicyRefusal>());
            assert!(!classified.is::<ContainerChildPanic>());
        }
    }

    #[test]
    fn skid_overshoot_count_survives_the_container_boundary() {
        let reported = SerializableError::from(Error::new(SkidOvershootError::new(3)));
        assert_eq!(reported.kind(), FailureKind::SkidOvershoot { count: 3 });

        let classified = classify_container_result::<()>(Ok(Err(reported)))
            .expect_err("a skid overshoot is not a success");
        assert!(classified.downcast_ref::<PolicyRefusal>().is_some());
        assert_eq!(
            classified
                .downcast_ref::<SkidOvershootError>()
                .expect("the parent must recover the typed cause")
                .count(),
            3
        );
    }

    /// A plain run's determinism-loss refusal crosses the container boundary
    /// as its own kind, and the parent re-attaches the marker that keeps its
    /// exit status and class line.
    #[test]
    fn a_determinism_loss_refusal_survives_the_container_boundary() {
        let reported = SerializableError::from(Error::new(hermit::DeterminismLossRefusal::new(
            2,
            reverie::process::ExitStatus::Exited(0),
        )));
        assert_eq!(reported.kind(), FailureKind::DeterminismLoss);

        let classified = classify_container_result::<()>(Ok(Err(reported)))
            .expect_err("a determinism-loss refusal is not a success");
        assert!(classified.downcast_ref::<PolicyRefusal>().is_some());
        assert!(
            classified
                .downcast_ref::<hermit::DeterminismLossMarker>()
                .is_some()
        );
    }

    /// A named replay divergence crosses the container boundary as its own
    /// kind, and the parent reports it exactly as it reported the divergence
    /// when it ended the child with exit status 125: a container child that
    /// exited 125, with the same exit status, class line and message.
    #[test]
    fn a_named_replay_divergence_is_reported_as_the_child_exit_it_was() {
        let reported = SerializableError::from(Error::new(hermit_replay::NamedDivergence::new(
            "thread=3 event=41 expected=replayed directory creation".to_owned(),
        )));
        assert_eq!(reported.kind(), FailureKind::NamedDivergence);

        let classified = classify_container_result::<()>(Ok(Err(reported)))
            .expect_err("a named divergence is not a success");
        assert_eq!(
            classified
                .downcast_ref::<ContainerChildExit>()
                .map(|exit| exit.0),
            Some(ExitStatus::Exited(125))
        );
        assert_eq!(crate::app::failure_exit_code(&classified), 125);
        assert_eq!(
            crate::app::classify_failure(&classified),
            "HERMIT_INTERNAL_FAILURE class=container-child-exit status=Exited(125)"
        );
        assert_eq!(
            format!("{classified:#}"),
            "Sandbox container exited unexpectedly: Exited(125)"
        );
    }

    /// ⚠️ THE RECOGNITION HALF, WHICH THE END-TO-END TEST DOES NOT WITNESS.
    /// `a_guest_exiting_a_reserved_status_is_not_reported_as_hermit` in
    /// `tests/cli.rs` runs real guests, so every status it sees arrives through
    /// the `Ok(Ok(..))` arm and it never reaches the classifier at all --
    /// agent(hermit-007)'s codex lane proved that by mutation: it still passed
    /// with the signal classifier deleted outright. That test establishes a
    /// guest's own 122/130 is still reported as the guest, which is real and is
    /// the gap hermit#2659 left, but it cannot witness this.
    ///
    /// Feeding the classifier a synthesized `Exited(130)` directly is what
    /// witnesses it, and needs no signal delivery -- which matters because the
    /// end-to-end SIGINT path may not be observable from outside at all: the
    /// outer process can die of the same signal before the child's status is
    /// ever classified.
    ///
    /// Delete the signal arm in `classify_container_result` and this fails.
    #[test]
    fn a_container_child_exiting_in_the_signal_band_is_not_an_internal_failure() {
        use reverie::process::ExitStatus;

        let signal_death = classify_container_result::<()>(Err(RunError::ExitStatus(
            ExitStatus::Exited(detcore_model::HERMIT_SIGINT_DEATH_EXIT),
        )))
        .expect_err("a signal death is not a success");
        assert!(
            signal_death.downcast_ref::<SignalDeath>().is_some(),
            "Exited(130) must classify as a signal death, not as an unchosen child \
             exit -- LiteInst and the exit-code path both key on this distinction"
        );
        assert!(
            signal_death.downcast_ref::<ContainerChildExit>().is_none(),
            "a signal death must not also read as an unaccounted container exit"
        );

        // The refusal arm must still win for 122: the two arms are adjacent and
        // ordering decides meaning.
        let refusal = classify_container_result::<()>(Err(RunError::ExitStatus(
            ExitStatus::Exited(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
        )))
        .expect_err("a refusal is not a success");
        assert!(refusal.downcast_ref::<PolicyRefusal>().is_some());
        assert!(
            refusal.downcast_ref::<SignalDeath>().is_none(),
            "122 must not parse as a signal death; the const-assert pins them disjoint"
        );

        // ⚠️ CONTROL: a status in neither reserved set must STILL be an unchosen
        // child exit. Without this, a classifier that returned SignalDeath for
        // everything would pass the rows above.
        let unchosen =
            classify_container_result::<()>(Err(RunError::ExitStatus(ExitStatus::Exited(7))))
                .expect_err("an unaccounted exit is not a success");
        assert!(unchosen.downcast_ref::<ContainerChildExit>().is_some());
        assert!(unchosen.downcast_ref::<SignalDeath>().is_none());
    }

    /// An outcome's text beside late precise timer events names them and
    /// makes no claim that holds only without them: the virtual-timeout text
    /// does not claim the same stop point on every host and in every run, as
    /// its text without a report does, and neither text tells the user to
    /// report a hermit bug. Swap or merge the virtual-timeout arms and the
    /// first or the second half fails.
    #[test]
    fn an_outcome_beside_late_timer_events_names_them_and_claims_no_fixed_point() {
        let timeout = detcore::TerminalOutcome::VirtualTimeout { bound_ns: 7 };
        let with = SchedulerOutcome(timeout, Some(2)).to_string();
        assert!(
            with.contains("--virtual-timeout=7")
                && with.contains("reported 2 late precise timer event(s)")
                && with.contains("is not established as the same on every host and in every run"),
            "{with}"
        );
        assert!(
            !with.contains("at the same point of the same schedule on every host")
                && !with.contains("hermit bug"),
            "{with}"
        );
        let without = SchedulerOutcome(timeout, None).to_string();
        let fixed_point = "at the same point of the same schedule on every host and in every run";
        assert!(
            without.contains(fixed_point) && !without.contains("late precise timer"),
            "{without}"
        );
        let deadlock =
            SchedulerOutcome(detcore::TerminalOutcome::GuestDeadlock, Some(1)).to_string();
        assert!(
            deadlock.contains("reported 1 late precise timer event(s)")
                && deadlock.contains("it is not evidence of a hermit bug")
                && !deadlock.contains("report it as a hermit bug"),
            "{deadlock}"
        );
    }

    /// The scheduler's deadlock status is its own outcome at the container
    /// boundary, and the status of its other terminal verdicts (a
    /// Hermit stall exits 1) is still an unchosen child exit. Delete the
    /// guest-deadlock arm in `classify_container_result` and the first half
    /// fails; widen it to the stall's status and the second does.
    #[test]
    fn a_container_child_exiting_guest_deadlock_is_a_guest_outcome() {
        use reverie::process::ExitStatus;

        let deadlock = classify_container_result::<()>(Err(RunError::ExitStatus(
            ExitStatus::Exited(detcore_model::HERMIT_GUEST_DEADLOCK_EXIT),
        )))
        .expect_err("a deadlocked guest is not a success");
        assert!(matches!(
            deadlock.downcast_ref::<SchedulerOutcome>(),
            Some(SchedulerOutcome(
                detcore::TerminalOutcome::GuestDeadlock,
                None
            ))
        ));
        assert!(
            deadlock.downcast_ref::<ContainerChildExit>().is_none(),
            "a guest deadlock must not also read as an unaccounted container exit"
        );
        assert!(deadlock.downcast_ref::<PolicyRefusal>().is_none());

        let stall =
            classify_container_result::<()>(Err(RunError::ExitStatus(ExitStatus::Exited(1))))
                .expect_err("a Hermit stall is not a success");
        assert!(stall.downcast_ref::<ContainerChildExit>().is_some());
        assert!(stall.downcast_ref::<SchedulerOutcome>().is_none());
    }

    /// A child that exited the refusal status is the late timer events' skid
    /// overshoot when its scheduler noted them before refusing a replay, and
    /// otherwise the plain refusal it printed. Drop the note from
    /// `policy_refusal_exit` and the first half fails; type every 122 as a
    /// skid overshoot and the second does.
    #[test]
    fn a_policy_refusal_exit_is_a_skid_overshoot_only_with_its_note() {
        let noted = policy_refusal_exit(Some(3));
        assert_eq!(
            noted
                .downcast_ref::<hermit::SkidOvershootError>()
                .map(hermit::SkidOvershootError::count),
            Some(3)
        );
        assert!(noted.downcast_ref::<PolicyRefusal>().is_some());
        let plain = policy_refusal_exit(None);
        assert!(plain.downcast_ref::<PolicyRefusal>().is_some());
        assert!(plain.downcast_ref::<hermit::SkidOvershootError>().is_none());
    }

    /// A child that exited the deadline status is `--timeout`'s deadline
    /// (`class=run-timeout`) unless its scheduler noted a virtual timeout
    /// before exiting, which is then that terminal outcome with its bound; a
    /// note of any other outcome does not turn the deadline into it. Drop
    /// the note from `deadline_exit` and the first assertion fails; read the
    /// status alone and the second does.
    #[test]
    fn a_deadline_exit_is_a_virtual_timeout_only_with_its_note() {
        let outcome = detcore::TerminalOutcome::VirtualTimeout { bound_ns: 42 };
        let noted = deadline_exit(Some(outcome));
        assert!(matches!(
            noted.downcast_ref::<SchedulerOutcome>(),
            Some(SchedulerOutcome(o, None)) if *o == outcome
        ));
        assert!(noted.downcast_ref::<RunTimeoutMarker>().is_none());
        for note in [None, Some(detcore::TerminalOutcome::GuestDeadlock)] {
            let deadline = deadline_exit(note);
            assert!(deadline.downcast_ref::<RunTimeoutMarker>().is_some());
            assert!(deadline.downcast_ref::<SchedulerOutcome>().is_none());
        }
    }

    #[test]
    fn child_panic_becomes_an_error_naming_message_and_location() {
        let mut f = || -> Result<(), Error> { panic!("divergence detail that must survive") };
        let reported =
            catch_child_panic(&mut f).expect_err("a panic must not be reported as success");
        // The discriminant is the point: prose alone could not say "panic".
        assert_eq!(
            reported.kind(),
            FailureKind::Panic,
            "a caught panic must be tagged as one at the catch site"
        );
        let error = Error::from(reported);
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("divergence detail that must survive"),
            "panic message was lost: {rendered}"
        );
        assert!(
            rendered.contains("container.rs:"),
            "panic location was lost, which is the half catch_unwind does not give us: {rendered}"
        );
    }

    #[test]
    fn ordinary_results_pass_through_unchanged() {
        let mut ok = || -> Result<u32, Error> { Ok(7) };
        assert_eq!(catch_child_panic(&mut ok).unwrap(), 7);
        let mut err = || -> Result<u32, Error> { Err(anyhow!("a plain error, not a panic")) };
        let reported = catch_child_panic(&mut err).unwrap_err();
        assert_eq!(
            reported.kind(),
            FailureKind::Error,
            "an ordinary reported error must NOT be tagged as a panic"
        );
        let rendered = format!("{:#}", Error::from(reported));
        assert!(
            rendered.contains("a plain error, not a panic"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("panic in container child"),
            "an ordinary error must not be relabelled as a panic: {rendered}"
        );
    }

    // The frozen group database must always resolve the overflow GID so that
    // guest group-name lookups (e.g. `groups`) do not depend on nondeterministic
    // host NSS. This is what keeps record/replay identity resolution matching
    // `run` mode regardless of whether the host `/etc/group` lists 65534.
    #[test]
    fn identity_hardening_freezes_group_with_overflow_entry() {
        let (mounts, guard) = identity_hardening_mounts(None)
            .expect("identity hardening mounts should be constructible");
        assert!(
            !mounts.is_empty(),
            "expected at least the frozen /etc/group mount"
        );
        let group_file = guard
            .frozen_etc_path(Path::new(GROUP_FILE))
            .expect("identity hardening must produce a frozen group file");
        let contents =
            fs::read_to_string(group_file).expect("frozen group database should be readable");
        let overflow_gid = overflow_gid();
        assert_eq!(overflow_gid, "65534");
        assert!(
            contents
                .lines()
                .any(|line| line.split(':').nth(2) == Some(overflow_gid.as_str())),
            "frozen group database must resolve overflow gid {overflow_gid}:\n{contents}"
        );
    }

    // A host package install replaces /etc/ld.so.cache by renaming a new
    // file over it, which gave a running guest a new inode or an fstat with
    // nlink 0, and detaches any mount stacked on the replaced dentry
    // (#4799). The guest's cache is a frozen copy with the host's bytes,
    // served from the staged /etc: no guest-visible identity mount may
    // target a host file dentry under /etc.
    #[test]
    fn identity_hardening_freezes_the_dynamic_linker_cache() {
        let (mounts, guard) = identity_hardening_mounts(None)
            .expect("identity hardening mounts should be constructible");
        let Ok(host) = fs::read(LD_SO_CACHE) else {
            assert!(guard.frozen_etc_path(Path::new(LD_SO_CACHE)).is_none());
            return;
        };
        let cache = guard
            .frozen_etc_path(Path::new(LD_SO_CACHE))
            .expect("a host with a dynamic-linker cache gets a frozen copy");
        assert_eq!(fs::read(&cache).unwrap(), host);
        let stage = guard
            ._etc_stage
            .as_ref()
            .expect("a host with a cache gets a staged /etc");
        let covers = mounts
            .iter()
            .filter(|planned| {
                planned.mount.get_target() == Path::new(GUEST_ETC)
                    && planned.mount.get_source() == Some(stage.stage.as_path())
            })
            .collect::<Vec<_>>();
        assert_eq!(covers.len(), 1, "{mounts:?}");
        // The frozen files are bound over their staged paths (private
        // dentries), never over the host files: the one mount at the cache
        // path sources the staged file holding the frozen bytes.
        let binds = mounts
            .iter()
            .filter(|planned| planned.mount.get_target() == Path::new(LD_SO_CACHE))
            .collect::<Vec<_>>();
        assert_eq!(binds.len(), 1, "{mounts:?}");
        assert_eq!(
            binds[0].mount.get_target().as_os_str().as_encoded_bytes(),
            LD_SO_CACHE.as_bytes()
        );
        assert_eq!(binds[0].mount.get_source(), Some(cache.as_path()));
        assert!(guard.mountinfo_roots.iter().any(|root| {
            root.target == Path::new(LD_SO_CACHE)
                && root.deterministic_root.as_deref() == Some(DETERMINISTIC_LD_SO_CACHE_ROOT)
        }));
    }

    // Both runs of a verification take the guest's cache from the one
    // snapshot their caller took, never from the host at each run's setup
    // (https://github.com/rrnewton/hermit/issues/4693).
    #[test]
    fn identity_hardening_serves_the_given_dynamic_linker_cache_snapshot() {
        let snapshot = LdSoCacheSnapshot::from_bytes(b"not the host's cache".to_vec());
        let (mounts, guard) = identity_hardening_mounts(Some(&snapshot))
            .expect("identity hardening mounts should be constructible");
        let cache = guard
            .frozen_etc_path(Path::new(LD_SO_CACHE))
            .expect("a snapshot with bytes gets a frozen copy");
        assert_eq!(fs::read(&cache).unwrap(), b"not the host's cache");
        assert_eq!(
            mounts
                .iter()
                .filter(|planned| planned.mount.get_target() == Path::new(LD_SO_CACHE))
                .count(),
            1,
            "{mounts:?}"
        );
        assert!(
            guard.host_input_snapshots().is_empty(),
            "unknown origin stays unknown"
        );
        let stage = guard
            ._etc_stage
            .as_ref()
            .expect("a snapshot with bytes gets a staged /etc");
        assert_eq!(
            mounts
                .iter()
                .filter(|planned| {
                    planned.mount.get_target() == Path::new(GUEST_ETC)
                        && planned.mount.get_source() == Some(stage.stage.as_path())
                })
                .count(),
            1,
            "{mounts:?}"
        );
        let (mounts, guard) = identity_hardening_mounts(Some(&LdSoCacheSnapshot(None)))
            .expect("identity hardening mounts should be constructible");
        assert!(guard.frozen_etc_path(Path::new(LD_SO_CACHE)).is_none());
        assert!(guard.host_input_snapshots().is_empty());
        assert!(
            mounts
                .iter()
                .all(|planned| planned.mount.get_target() != Path::new(LD_SO_CACHE)),
            "a snapshot of a host without a cache serves none at the file: {mounts:?}"
        );
    }

    // Both runs of a verification take the guest's /etc/group from the one
    // snapshot their caller took, as they do the cache, never from the host at
    // each run's setup: the frozen database of the snapshot's bytes, with the
    // overflow group added, or none for a host without one.
    #[test]
    fn identity_hardening_serves_the_given_group_snapshot() {
        let snapshot = GroupSnapshot::from_host_bytes(b"given:x:4242:\n".to_vec()).unwrap();
        let (mounts, guard) = identity_hardening_mounts_on(
            HostLayout::of_host(),
            Some(&LdSoCacheSnapshot(None)),
            Some(&snapshot),
            StageUsers::HermitAndInit,
        )
        .expect("identity hardening mounts should be constructible");
        let group = guard
            .frozen_etc_path(Path::new(GROUP_FILE))
            .expect("a snapshot with bytes gets a frozen group file");
        assert_eq!(
            fs::read(&group).unwrap(),
            format!("given:x:4242:\nnobody:x:{}:\n", overflow_gid()).into_bytes()
        );
        assert_eq!(
            mounts
                .iter()
                .filter(|planned| planned.mount.get_target() == Path::new(GROUP_FILE))
                .count(),
            1,
            "{mounts:?}"
        );
        let (mounts, guard) = identity_hardening_mounts_on(
            HostLayout::of_host(),
            Some(&LdSoCacheSnapshot(None)),
            Some(&GroupSnapshot(None)),
            StageUsers::HermitAndInit,
        )
        .expect("identity hardening mounts should be constructible");
        assert!(guard.frozen_etc_path(Path::new(GROUP_FILE)).is_none());
        assert!(
            mounts
                .iter()
                .all(|planned| planned.mount.get_target() != Path::new(GROUP_FILE)),
            "a snapshot of a host without a group database serves none: {mounts:?}"
        );
    }

    // A held snapshot of a host without a file keeps the file out of the
    // stage, though the host has one by setup: the stage holds no entry at
    // the path and nothing is bound there or from the host's file, while the
    // host's other entries are mirrored. With no bytes frozen at all, the
    // stage is still built, since only it keeps the host's entries out.
    #[test]
    fn a_held_absence_keeps_the_hosts_later_file_out_of_the_stage() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox.path().join("etc");
        fs::create_dir(&etc).unwrap();
        for name in ["group", "ld.so.cache", "hosts"] {
            fs::write(etc.join(name), format!("the host's {name}")).unwrap();
        }
        let reaches = |mounts: &[PlannedMount], name: &str| {
            mounts.iter().any(|planned| {
                planned.mount.get_target().file_name() == Some(std::ffi::OsStr::new(name))
                    || planned.mount.get_source() == Some(etc.join(name).as_path())
            })
        };
        let FrozenEtcStage { mounts, stage, .. } = frozen_etc_stage(
            &etc,
            FrozenEntry::Absent,
            FrozenEntry::Absent,
            StageUsers::HermitAndInit,
        )
        .unwrap()
        .expect("held absences build a staged /etc");
        for name in ["group", "ld.so.cache"] {
            assert!(
                !stage.stage.join(name).exists() && !reaches(&mounts, name),
                "a held absence of {name} still reaches the host's file: {mounts:?}"
            );
        }
        assert!(stage.stage.join("hosts").exists() && reaches(&mounts, "hosts"));
        let FrozenEtcStage { mounts, stage, .. } = frozen_etc_stage(
            &etc,
            FrozenEntry::Bytes(b"FROZEN_GROUP".as_slice(), DETERMINISTIC_GROUP_ROOT),
            FrozenEntry::Absent,
            StageUsers::HermitAndInit,
        )
        .unwrap()
        .expect("a frozen group builds a staged /etc");
        assert!(
            !stage.stage.join("ld.so.cache").exists() && !reaches(&mounts, "ld.so.cache"),
            "a held absence of the cache beside a frozen group still reaches the host's \
             cache: {mounts:?}"
        );
        assert_eq!(
            fs::read(stage.file(&etc.join("group"))).unwrap(),
            b"FROZEN_GROUP"
        );
        // Nothing held and nothing frozen builds no stage, as before.
        assert!(
            frozen_etc_stage(
                &etc,
                FrozenEntry::Mirrored,
                FrozenEntry::Mirrored,
                StageUsers::HermitAndInit,
            )
            .unwrap()
            .is_none()
        );
    }

    // Identity hardening given snapshots of a host without either file (what
    // both runs of a verification hold after capturing such a host) stages
    // the guest's /etc whatever the host's /etc holds by now, with no entry
    // at either path and nothing bound there or from the host's files.
    #[test]
    fn held_absent_snapshots_keep_the_hosts_group_and_cache_out_of_the_guests_etc() {
        let (mounts, guard) = identity_hardening_mounts_on(
            HostLayout::of_host(),
            Some(&LdSoCacheSnapshot(None)),
            Some(&GroupSnapshot(None)),
            StageUsers::HermitAndInit,
        )
        .expect("identity hardening mounts should be constructible");
        let stage = guard
            ._etc_stage
            .as_ref()
            .expect("held snapshots stage the guest's /etc");
        for name in ["group", "ld.so.cache"] {
            let host = Path::new(GUEST_ETC).join(name);
            assert!(
                !stage.stage.join(name).exists()
                    && mounts.iter().all(|planned| {
                        planned.mount.get_source() != Some(host.as_path())
                            && planned.mount.get_target() != host.as_path()
                    }),
                "a held absence of {name} still reaches the host's {}: {mounts:?}",
                host.display()
            );
        }
    }

    // The test supplies the cache snapshot rather than reading the host's: a
    // host may have no /etc/ld.so.cache (the validation's pinned root has
    // none), and the mount plan under test does not depend on the bytes.
    // A snapshot with bytes always gets a staged /etc, so the case runs on
    // every host.
    #[test]
    fn user_mounts_shadow_frozen_etc_files_by_cover() {
        let snapshot = LdSoCacheSnapshot::from_bytes(b"a cache this test owns".to_vec());
        let (mut mounts, mut guard) = identity_hardening_mounts(Some(&snapshot))
            .expect("identity hardening mounts should be constructible");
        let mounted_at = |mounts: &[PlannedMount], target: &Path| {
            mounts
                .iter()
                .any(|planned| planned.mount.get_target() == target)
        };
        let proven_at = |guard: &IdentityGuard, target: &Path| {
            guard
                .mountinfo_roots
                .iter()
                .any(|root| root.target == target)
        };
        let stage_root = guard._etc_stage.as_ref().unwrap().stage.clone();
        let staged_binds = |mounts: &[PlannedMount]| {
            mounts
                .iter()
                .filter(|planned| {
                    planned.backend && planned.mount.get_target().starts_with(&stage_root)
                })
                .count()
        };
        let staged_before = staged_binds(&mounts);
        assert!(staged_before > 0, "the mirror staged backend binds");
        // A user mount at /tmp names the staging parent, not a guest path:
        // the mirror binds and the cover they serve must all survive, or
        // the guest's /etc becomes empty placeholder files.
        guard.discard_mounts_shadowed_by(&mut mounts, &std::env::temp_dir());
        assert_eq!(
            staged_binds(&mounts),
            staged_before,
            "a /tmp mount must not drop the staged mirror binds"
        );
        assert!(mounted_at(&mounts, Path::new(GUEST_ETC)));
        guard.discard_mounts_shadowed_by(&mut mounts, Path::new("/etc/hosts"));
        assert!(
            mounted_at(&mounts, Path::new(GUEST_ETC)),
            "a mount below /etc stacks inside the staged directory: {mounts:?}"
        );
        assert!(mounted_at(&mounts, Path::new(LD_SO_CACHE)));
        assert!(proven_at(&guard, Path::new(LD_SO_CACHE)));
        guard.discard_mounts_shadowed_by(&mut mounts, Path::new(LD_SO_CACHE));
        assert!(
            !mounted_at(&mounts, Path::new(LD_SO_CACHE)),
            "the user's mount at the cache path replaces Hermit's bind"
        );
        assert!(!proven_at(&guard, Path::new(LD_SO_CACHE)));
        assert!(mounted_at(&mounts, Path::new(GUEST_ETC)));
        guard.discard_mounts_shadowed_by(&mut mounts, Path::new(GUEST_ETC));
        assert!(!mounted_at(&mounts, Path::new(GUEST_ETC)));
        assert!(!proven_at(&guard, Path::new(GROUP_FILE)));
        assert_eq!(
            staged_binds(&mounts),
            0,
            "the mirror binds drop with the cover they serve"
        );
    }

    // #4799 regression: a host rename over the lower cache file while the
    // guest runs must not change what the guest reads, and the frozen file
    // stays read-only. The sandbox `etc` stands in for the host's; the
    // trigger process renames from this namespace while the guest waits,
    // as ldconfig does from the host's.
    #[test]
    fn frozen_etc_stage_survives_a_host_rename() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox.path().join("etc");
        fs::create_dir(&etc).unwrap();
        fs::write(etc.join("ld.so.cache"), b"HOST_V1").unwrap();
        fs::write(etc.join("group"), b"GROUP_V1").unwrap();
        fs::write(etc.join("other"), b"OTHER_V1").unwrap();
        fs::write(sandbox.path().join("newcache"), b"HOST_V2").unwrap();
        // A process, not a thread: the container clone below must happen
        // while this process still has no other threads (test isolation).
        let mut trigger = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "i=0; while [ ! -e \"$SB/guest-ready\" ] && [ $i -lt 600 ]; do \
                 sleep 0.05; i=$((i+1)); done; \
                 mv \"$SB/newcache\" \"$SB/etc/ld.so.cache\"; touch \"$SB/go\"",
            )
            .env("SB", sandbox.path())
            .spawn()
            .unwrap();
        let guest_etc = etc.clone();
        let guest_sandbox = sandbox.path().to_path_buf();
        let facts = Container::new()
            .checked_run(move || {
                let snapshot = LdSoCacheSnapshot::from_bytes(b"FROZEN_CACHE".to_vec());
                let captured = snapshot.0.as_deref().expect("snapshot has bytes");
                let FrozenEtcStage {
                    mounts,
                    stage,
                    roots: _roots,
                } = frozen_etc_stage(
                    &guest_etc,
                    FrozenEntry::Bytes(b"FROZEN_GROUP".as_slice(), DETERMINISTIC_GROUP_ROOT),
                    FrozenEntry::Bytes(&captured.bytes, DETERMINISTIC_LD_SO_CACHE_ROOT),
                    StageUsers::HermitAndInit,
                )
                .map_err(|error| format!("{error:#}"))?
                .expect("frozen inputs build a staged /etc");
                let mut container = namespace_container(false, None, false)
                    .map_err(|error| format!("{error:#}"))?;
                container.mounts(mounts.iter().map(|planned| planned.mount.clone()));
                let read_etc = guest_etc.clone();
                let sync = guest_sandbox.clone();
                let facts = container
                    .checked_run(
                        move || -> Result<(String, String, Option<i32>, bool), String> {
                            let cache = read_etc.join("ld.so.cache");
                            let first =
                                fs::read_to_string(&cache).map_err(|error| error.to_string())?;
                            fs::write(sync.join("guest-ready"), b"ready")
                                .map_err(|error| error.to_string())?;
                            let mut saw_go = false;
                            for _ in 0..600 {
                                if sync.join("go").exists() {
                                    saw_go = true;
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(50));
                            }
                            let second =
                                fs::read_to_string(&cache).map_err(|error| error.to_string())?;
                            let write_errno = fs::OpenOptions::new()
                                .append(true)
                                .open(&cache)
                                .err()
                                .and_then(|error| error.raw_os_error());
                            Ok((first, second, write_errno, saw_go))
                        },
                    )
                    .map_err(|error| format!("{error:?}"))?;
                drop(stage);
                facts
            })
            .unwrap()
            .expect("the frozen staged /etc container should run");
        trigger.wait().unwrap();
        assert_eq!(
            fs::read_to_string(etc.join("ld.so.cache")).unwrap(),
            "HOST_V2",
            "the trigger really renamed the host cache under the running guest"
        );
        assert_eq!(
            facts,
            (
                "FROZEN_CACHE".to_string(),
                "FROZEN_CACHE".to_string(),
                Some(libc::EROFS),
                true
            ),
            "(first read, read after the host rename, frozen write errno, saw the go signal)"
        );
    }

    // The staged /etc keeps host directory modes, and a read-only one must not
    // stop its removal: not when the guard drops, and not when setup fails
    // after a read-only directory is staged. Without the guard's own cleanup,
    // TempDir's removal fails inside such a directory, ignores the error and
    // leaks the whole stage into the temp directory. Root ignores directory
    // modes, so the leak exists only for a non-root owner: each such test
    // first checks that precondition and says by name when it cannot be
    // exercised. A leaked tree is removed by the test itself before it fails,
    // so no run leaves one.
    fn etc_stage_leaked(root: PathBuf) -> Option<PathBuf> {
        fn grant_owner(path: &Path) {
            if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
                for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                    grant_owner(&entry.path());
                }
            }
        }
        if !root.exists() {
            return None;
        }
        grant_owner(&root);
        let _ = fs::remove_dir_all(&root);
        Some(root)
    }

    /// Whether this process is refused unlinking an entry inside its own
    /// read-only directory, which the leak needs. When it is not (root, or
    /// CAP_DAC_OVERRIDE), say so naming `test`, which then shows nothing.
    fn owner_is_refused_by_read_only_directories(test: &str) -> bool {
        let probe = tempfile::tempdir().unwrap();
        let dir = probe.path().join("read-only");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("entry"), b"").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let refused = fs::remove_file(dir.join("entry"))
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !refused {
            eprintln!(
                "NOT EXERCISED: {test}: this process may unlink inside a read-only \
                 directory (root or CAP_DAC_OVERRIDE), so the staged /etc cannot leak here"
            );
        }
        refused
    }

    // (a) Through the real builder: the staged root takes the host /etc mode,
    // here 0555, and holds the frozen file and a mirrored entry.
    #[test]
    fn etc_stage_drop_removes_a_read_only_root() {
        if !owner_is_refused_by_read_only_directories("etc_stage_drop_removes_a_read_only_root") {
            return;
        }
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox.path().join("etc");
        fs::create_dir(&etc).unwrap();
        fs::write(etc.join("hosts"), b"HOSTS").unwrap();
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o555)).unwrap();
        let built = frozen_etc_stage(
            &etc,
            FrozenEntry::Bytes(b"FROZEN_GROUP".as_slice(), DETERMINISTIC_GROUP_ROOT),
            FrozenEntry::Mirrored,
            StageUsers::HermitAndInit,
        );
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o755)).unwrap();
        let staged = built
            .unwrap()
            .expect("a frozen group builds a staged /etc")
            .stage;
        assert_eq!(fs::metadata(&staged.stage).unwrap().mode() & 0o777, 0o555);
        let root = staged._dir.path().to_path_buf();
        drop(staged);
        let leaked = etc_stage_leaked(root);
        assert!(
            leaked.is_none(),
            "the staged /etc outlived its guard: {leaked:?}"
        );
    }

    // (b) A nested read-only directory, as a host submount path is mirrored
    // entry by entry with its host mode.
    #[test]
    fn etc_stage_drop_removes_a_nested_read_only_directory() {
        if !owner_is_refused_by_read_only_directories(
            "etc_stage_drop_removes_a_nested_read_only_directory",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_etc_stage_dir(temp.path(), ETC_STAGE_PREFIX).unwrap();
        let stage = dir.path().join("etc");
        let deep = stage.join("pki/ca-trust/extracted/pem/directory-hash");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("cert.pem"), b"CERT").unwrap();
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o555)).unwrap();
        let root = dir.path().to_path_buf();
        drop(EtcStage {
            _dir: dir,
            stage,
            _frozen: Vec::new(),
            _lock: lock,
        });
        let leaked = etc_stage_leaked(root);
        assert!(
            leaked.is_none(),
            "the staged /etc outlived its guard: {leaked:?}"
        );
    }

    // (c) A setup error after a read-only directory is staged. A 0444 host
    // /etc can be listed but not searched, so staging it succeeds and the
    // staged root takes its mode; pinning the frozen group file inside that
    // root then needs search permission and fails. The failed setup must not
    // leave its stage behind.
    #[test]
    fn etc_stage_setup_error_removes_a_read_only_stage() {
        if !owner_is_refused_by_read_only_directories(
            "etc_stage_setup_error_removes_a_read_only_stage",
        ) {
            return;
        }
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox.path().join("etc");
        fs::create_dir(&etc).unwrap();
        fs::write(etc.join("hosts"), b"HOSTS").unwrap();
        let temp = sandbox.path().join("tmp");
        fs::create_dir(&temp).unwrap();
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o444)).unwrap();
        let built = frozen_etc_stage_in(
            &temp,
            &etc,
            FrozenEntry::Bytes(b"FROZEN_GROUP".as_slice(), DETERMINISTIC_GROUP_ROOT),
            FrozenEntry::Mirrored,
            StageUsers::HermitAndInit,
        );
        fs::set_permissions(&etc, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            built.is_err(),
            "pinning a frozen file inside a 0444 staged root must fail"
        );
        let leaked: Vec<PathBuf> = fs::read_dir(&temp)
            .unwrap()
            .flatten()
            .filter_map(|entry| etc_stage_leaked(entry.path()))
            .collect();
        assert!(
            leaked.is_empty(),
            "the failed setup left its staged /etc behind: {leaked:?}"
        );
    }

    // (d) Directories their owner can neither list nor search (0000), one
    // inside the other: each must be opened up before it is listed, or the
    // inner one is never reached.
    #[test]
    fn etc_stage_drop_removes_nested_unlistable_directories() {
        if !owner_is_refused_by_read_only_directories(
            "etc_stage_drop_removes_nested_unlistable_directories",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_etc_stage_dir(temp.path(), ETC_STAGE_PREFIX).unwrap();
        let stage = dir.path().join("etc");
        let outer = stage.join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("entry"), b"ENTRY").unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&outer, fs::Permissions::from_mode(0o000)).unwrap();
        let root = dir.path().to_path_buf();
        drop(EtcStage {
            _dir: dir,
            stage,
            _frozen: Vec::new(),
            _lock: lock,
        });
        let leaked = etc_stage_leaked(root);
        assert!(
            leaked.is_none(),
            "the staged /etc outlived its guard: {leaked:?}"
        );
    }

    // (e) A symbolic link in the stage to a directory outside it is removed
    // as a link: the walk never follows it, so that directory keeps its mode.
    #[test]
    fn etc_stage_drop_leaves_a_linked_directory_alone() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_etc_stage_dir(temp.path(), ETC_STAGE_PREFIX).unwrap();
        let stage = dir.path().join("etc");
        std::os::unix::fs::symlink(&target, stage.join("link")).unwrap();
        let root = dir.path().to_path_buf();
        drop(EtcStage {
            _dir: dir,
            stage,
            _frozen: Vec::new(),
            _lock: lock,
        });
        let target_mode = fs::metadata(&target).unwrap().mode() & 0o7777;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let leaked = etc_stage_leaked(root);
        assert!(
            leaked.is_none(),
            "the staged /etc outlived its guard: {leaked:?}"
        );
        assert_eq!(
            target_mode, 0o555,
            "removing the stage changed a directory outside it through a link"
        );
    }

    /// A small host `/etc` in `sandbox` for a stage to mirror.
    fn sandbox_etc(sandbox: &Path) -> PathBuf {
        let etc = sandbox.join("etc");
        fs::create_dir(&etc).unwrap();
        fs::write(etc.join("hosts"), b"HOSTS").unwrap();
        etc
    }

    // Use a private target alias for the objects a bind of the public
    // sources would expose. This exercises resolve without mounting anything.
    fn check_staged_provenance(swap: bool) {
        let temp = tempfile::tempdir().unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let saved = temp.path().join("saved");
        let cache = etc.join("ld.so.cache");
        fs::write(&cache, b"original cache").unwrap();
        let snapshot = LdSoCacheSnapshot::of_path(&cache).unwrap();
        let captured = snapshot.0.as_ref().unwrap();
        let FrozenEtcStage {
            mounts,
            stage,
            roots,
        } = stage_with_identity_check(
            temp.path(),
            &etc,
            FrozenEntry::Bytes(b"original group", DETERMINISTIC_GROUP_ROOT),
            FrozenEntry::Bytes(&captured.bytes, DETERMINISTIC_LD_SO_CACHE_ROOT),
            StageUsers::HermitAndInit,
            |wrapper| {
                if swap {
                    fs::rename(wrapper, &saved).unwrap();
                    let replacement = wrapper.join("etc");
                    fs::create_dir_all(&replacement).unwrap();
                    fs::write(replacement.join("group"), b"other group").unwrap();
                    fs::write(replacement.join("ld.so.cache"), b"other cache").unwrap();
                }
            },
        )
        .unwrap()
        .unwrap();
        let public = stage._dir.path().join("etc");
        let original = if swap {
            saved.join("etc")
        } else {
            public.clone()
        };
        let identity = frozen_cache_origin(Some(&stage), &snapshot)
            .unwrap()
            .unwrap();
        let file = File::open(original.join("ld.so.cache")).unwrap();
        let physical = HostFileIdentity::from_stat(&nix::sys::stat::fstat(&file).unwrap());
        assert_eq!(Some(identity.origin), captured.origin);
        assert_eq!(
            identity.content,
            detcore::Digest::new(b"original cache").to_string()
        );

        fs::rename(&etc, sandbox.path().join("host")).unwrap();
        std::os::unix::fs::symlink(&public, &etc).unwrap();
        assert_eq!(roots.len(), 3);
        assert_eq!(mounts.len(), 4);
        let hosts = etc.join("hosts");
        assert!(mounts.iter().any(|planned| {
            planned.backend
                && planned.mount.get_source() == Some(hosts.as_path())
                && planned.mount.get_target() == public.join("hosts").as_path()
        }));
        let mut pinned = Vec::new();
        let mut accepted = Vec::new();
        for (root, (name, expected)) in roots.iter().zip([
            ("", DETERMINISTIC_ETC_ROOT),
            ("group", DETERMINISTIC_GROUP_ROOT),
            ("ld.so.cache", DETERMINISTIC_LD_SO_CACHE_ROOT),
        ]) {
            assert_eq!(root.target, etc.join(name));
            assert_eq!(root.deterministic_root.as_deref(), Some(expected));
            assert!(root.raw_mountpoint_prefix.is_none());
            assert!(root.deterministic_mountpoint_prefix.is_none());
            let source = public.join(name);
            assert!(mounts.iter().any(|planned| {
                planned.mount.get_target() == root.target.as_path()
                    && planned.mount.get_source() == Some(source.as_path())
            }));
            let held = root.source.as_ref().unwrap().metadata().unwrap();
            let wanted = fs::metadata(original.join(name)).unwrap();
            pinned.push((held.dev(), held.ino()) == (wanted.dev(), wanted.ino()));
            match root.resolve() {
                Ok(rewrite) => {
                    assert_eq!(rewrite.deterministic_root, expected);
                    assert!(rewrite.raw_root_prefix.is_none());
                    assert!(rewrite.raw_mountpoint_prefix.is_none());
                    accepted.push(true);
                }
                Err(error) => {
                    assert!(
                        error
                            .to_string()
                            .contains("does not match the pinned Hermit-owned source"),
                        "{error:#}"
                    );
                    accepted.push(false);
                }
            }
        }
        assert_eq!(
            (pinned, accepted, identity.physical == physical),
            (vec![true; 3], vec![!swap; 3], true),
            "original pins, accepted public targets and original cache identity"
        );
    }

    #[test]
    fn intact_stage_provenance_matches_all_three_public_sources() {
        check_staged_provenance(false);
    }

    #[test]
    fn replacing_the_checked_wrapper_cannot_redirect_stage_provenance() {
        check_staged_provenance(true);
    }

    /// A staged `/etc` built in `temp` from `etc`, with a frozen group, for a
    /// run whose stage `users` can use.
    fn stage_of(temp: &Path, etc: &Path, users: StageUsers) -> EtcStage {
        frozen_etc_stage_in(
            temp,
            etc,
            FrozenEntry::Bytes(b"FROZEN_GROUP".as_slice(), DETERMINISTIC_GROUP_ROOT),
            FrozenEntry::Mirrored,
            users,
        )
        .unwrap()
        .expect("a frozen group builds a staged /etc")
        .stage
    }

    /// [`stage_of`] for a run whose hermit process and container init are
    /// its stage's only users.
    fn stage_in(temp: &Path, etc: &Path) -> EtcStage {
        stage_of(temp, etc, StageUsers::HermitAndInit)
    }

    // Use the real allocation and lock protocol, then release the last descriptor
    // without running the guard, as when a process dies partway through setup.
    fn abandoned_stage(temp: &Path) -> PathBuf {
        let (dir, lock) = locked_etc_stage_dir(temp, ETC_STAGE_PREFIX).unwrap();
        let root = dir.keep();
        drop(lock);
        root
    }

    fn plant_unrelated_directory(path: &Path) {
        let child = path.join("etc");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("keep"), b"unrelated").unwrap();
        fs::set_permissions(child, fs::Permissions::from_mode(0o555)).unwrap();
    }

    fn assert_unrelated_directory_intact(path: &Path) {
        let child = path.join("etc");
        let bytes = fs::read(child.join("keep"));
        let mode = fs::metadata(&child)
            .expect("unrelated directory removed")
            .mode()
            & 0o777;
        // Let the private sandbox remove its own sentinel even on an assertion failure.
        fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode, 0o555, "changed permissions on {}", child.display());
        assert_eq!(bytes.unwrap(), b"unrelated");
    }

    #[test]
    fn the_sweep_preserves_an_unmarked_stage_lookalike() {
        let temp = tempfile::tempdir().unwrap();
        let other = temp.path().join(format!("{ETC_STAGE_PREFIX}abc123"));
        plant_unrelated_directory(&other);
        fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
        let orphan = abandoned_stage(temp.path());
        remove_abandoned_etc_stages(temp.path());
        assert!(!orphan.exists(), "the real abandoned stage survived");
        assert_unrelated_directory_intact(&other);
    }

    #[test]
    fn the_sweep_preserves_a_replacement_after_the_identity_check() {
        let temp = tempfile::tempdir().unwrap();
        let orphan = abandoned_stage(temp.path());
        let moved = temp.path().join("moved");
        let mut replaced = false;
        sweep_etc_stages(
            temp.path(),
            &filesystem_type(temp.path()),
            |path| {
                if path == orphan.as_path() && !replaced {
                    fs::rename(path, &moved).unwrap();
                    plant_unrelated_directory(path);
                    replaced = true;
                }
            },
            |_| {},
        );
        assert!(replaced, "the sweep never reached the checked stage");
        assert_unrelated_directory_intact(&orphan);
    }

    #[test]
    fn dropping_a_stage_preserves_a_replacement_at_its_old_name() {
        let temp = tempfile::tempdir().unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let stage = stage_in(temp.path(), &sandbox_etc(sandbox.path()));
        let path = stage._dir.path().to_path_buf();
        fs::rename(&path, temp.path().join("moved")).unwrap();
        plant_unrelated_directory(&path);
        drop(stage);
        assert_unrelated_directory_intact(&path);
    }

    #[test]
    fn the_sweep_rejects_a_copied_marker_and_a_replaced_payload() {
        let temp = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_etc_stage_dir(temp.path(), ETC_STAGE_PREFIX).unwrap();
        let marker = stage_marker(dir.path(), &lock).unwrap();
        let other = temp.path().join(format!("{ETC_STAGE_PREFIX}copy"));
        let legacy = temp.path().join(format!("{ETC_STAGE_PREFIX}legacy"));
        for path in [&other, &legacy] {
            plant_unrelated_directory(path);
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::copy(&marker, other.join(marker.file_name().unwrap())).unwrap();
        // Keep the old inode allocated. The new payload has the same name.
        fs::rename(dir.path().join("etc"), temp.path().join("saved")).unwrap();
        plant_unrelated_directory(dir.path());
        drop(lock);
        remove_abandoned_etc_stages(temp.path());
        assert_unrelated_directory_intact(&legacy);
        assert_unrelated_directory_intact(&other);
        assert_unrelated_directory_intact(dir.path());
    }

    #[test]
    fn the_stage_marker_is_outside_the_payload_and_must_be_intact_on_drop() {
        let sandbox = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let stage = stage_in(temp.path(), &sandbox_etc(sandbox.path()));
        let root = stage._dir.path().to_path_buf();
        let marker = stage_marker(&root, &stage._lock).unwrap();
        assert!(!stage.stage.join(marker.file_name().unwrap()).exists());
        fs::write(marker, b"invalid").unwrap();
        drop(stage);
        remove_abandoned_etc_stages(temp.path());
        assert_eq!(fs::read(root.join("etc/group")).unwrap(), b"FROZEN_GROUP");
    }

    // (g) A stage whose run is gone -- killed by SIGKILL, so no `Drop` ran --
    // is left unlocked, maybe half built, with read-only directories. The next
    // stage made beside it removes it.
    #[test]
    fn an_abandoned_etc_stage_is_removed_by_the_next_stage_beside_it() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let temp = tempfile::tempdir().unwrap();
        let abandoned = abandoned_stage(temp.path());
        let deep = abandoned.join("etc/pki/tls");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("cert.pem"), b"CERT").unwrap();
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o555)).unwrap();
        let next = stage_in(temp.path(), &etc);
        let leaked = etc_stage_leaked(abandoned);
        assert!(
            leaked.is_none(),
            "an abandoned staged /etc outlived the next stage beside it: {leaked:?}"
        );
        assert_eq!(
            fs::read(next.file(Path::new("group"))).unwrap(),
            b"FROZEN_GROUP"
        );
        let root = next._dir.path().to_path_buf();
        drop(next);
        assert_eq!(etc_stage_leaked(root), None);
    }

    // (g2) Where the temp directory's filesystem is not one Hermit knows is
    // local, NFS above all, where a directory's lock stays on the host that
    // took it, no stage is removed, and the note says why. The type is given
    // ([`remove_abandoned_etc_stages_on`]): a test cannot mount NFS.
    #[test]
    fn abandoned_etc_stages_on_a_filesystem_not_known_local_are_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let abandoned = abandoned_stage(temp.path());
        for (kind, named) in [
            (Ok(libc::NFS_SUPER_MAGIC), "statfs type 0x6969"),
            (Ok(libc::SMB_SUPER_MAGIC), "statfs type 0x517b"),
            // A type Hermit does not know.
            (Ok(0x0123_4567), "statfs type 0x1234567"),
            (
                Err(io::Error::from_raw_os_error(libc::EACCES)),
                "could not be read",
            ),
        ] {
            remove_abandoned_etc_stages_on(temp.path(), &kind);
            assert!(
                abandoned.join("etc").is_dir(),
                "{kind:?}: a stage was removed where its lock may not reach every run"
            );
            let note = stage_sweep_skipped(temp.path(), &kind)
                .unwrap_or_else(|| panic!("{kind:?}: no note says why the stages stay"));
            assert!(
                note.starts_with("hermit: note: not removing staged guest /etc directories")
                    && note.contains(&temp.path().display().to_string())
                    && note.contains(named),
                "{kind:?}: {note}"
            );
        }
    }

    // (g3) On each local filesystem the same abandoned stage is removed (the
    // type given, as in (g2)), and this host's temp directory, where the other
    // stage tests run, is on one: elsewhere they could not pass, and this
    // says why.
    #[test]
    fn abandoned_etc_stages_on_each_local_filesystem_are_removed() {
        for kind in LOCAL_STAGE_FILESYSTEMS {
            let temp = tempfile::tempdir().unwrap();
            let abandoned = abandoned_stage(temp.path());
            assert_eq!(
                stage_sweep_skipped(temp.path(), &Ok(kind)),
                None,
                "{kind:#x}"
            );
            remove_abandoned_etc_stages_on(temp.path(), &Ok(kind));
            assert!(
                !abandoned.exists(),
                "{kind:#x}: an abandoned stage stayed on a local filesystem"
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let kind = filesystem_type(temp.path());
        assert_eq!(
            stage_sweep_skipped(temp.path(), &kind),
            None,
            "this host's temp directory is not on a filesystem Hermit knows is local \
             ({kind:?}), so the stage tests that make stages in it cannot pass here"
        );
    }

    // (g4) Where the sweep does not run, its note waits for a stage of this
    // user's to talk about: none for an empty directory, a link or a file
    // named like a stage; one for a directory named like one.
    #[test]
    fn the_note_on_a_filesystem_not_known_local_waits_for_a_stage_of_this_user() {
        let temp = tempfile::tempdir().unwrap();
        assert!(
            !holds_a_stage_of_this_user(temp.path()),
            "an empty directory"
        );
        let target = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            target.path(),
            temp.path().join(format!("{ETC_STAGE_PREFIX}link")),
        )
        .unwrap();
        fs::write(temp.path().join(format!("{ETC_STAGE_PREFIX}file")), b"").unwrap();
        assert!(
            !holds_a_stage_of_this_user(temp.path()),
            "a link and a file named like stages"
        );
        fs::create_dir(temp.path().join(format!("{ETC_STAGE_PREFIX}left"))).unwrap();
        assert!(
            holds_a_stage_of_this_user(temp.path()),
            "a stage of this user's"
        );
    }

    // (h) A stage its run still holds stays, whole, when another stage is
    // made beside it; each run's own guard removes its own.
    #[test]
    fn a_held_etc_stage_is_kept_by_the_next_stage_beside_it() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let temp = tempfile::tempdir().unwrap();
        let first = stage_in(temp.path(), &etc);
        let second = stage_in(temp.path(), &etc);
        for stage in [&first, &second] {
            let name = stage._dir.path().file_name().unwrap().to_owned();
            assert!(
                name.as_bytes().starts_with(ETC_STAGE_PREFIX.as_bytes()),
                "a stage is named {name:?}, which the removal of abandoned stages misses"
            );
        }
        assert_eq!(
            fs::read(first.file(Path::new("group"))).unwrap(),
            b"FROZEN_GROUP",
            "a stage its run still holds was removed by the next stage beside it"
        );
        let roots = [
            first._dir.path().to_path_buf(),
            second._dir.path().to_path_buf(),
        ];
        drop(first);
        drop(second);
        for root in roots {
            assert_eq!(etc_stage_leaked(root), None);
        }
    }

    // (i) Only directories are removed: a symbolic link named like a stage is
    // neither followed nor removed.
    #[test]
    fn a_link_named_like_an_etc_stage_is_left_alone() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("kept"), b"KEPT").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join(format!("{ETC_STAGE_PREFIX}link"));
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let next = stage_in(temp.path(), &etc);
        assert_eq!(fs::read(outside.path().join("kept")).unwrap(), b"KEPT");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        drop(next);
    }

    // (j) What decides whether a locked directory is still the one at its
    // path: removed, or removed and made again, it is not. (While the old one
    // is held open its inode stays allocated, so the new one has another.)
    #[test]
    fn a_removed_or_remade_directory_is_not_the_one_held_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dir");
        fs::create_dir(&path).unwrap();
        let open = File::open(&path).unwrap();
        assert!(names_open_directory(&path, &open));
        fs::remove_dir(&path).unwrap();
        assert!(!names_open_directory(&path, &open));
        fs::create_dir(&path).unwrap();
        assert!(!names_open_directory(&path, &open));
    }

    // (k) Runs starting side by side in one temp directory each remove the
    // abandoned stages there as they make their own: every run gets a stage,
    // no run loses the one it holds while the others sweep beside it (each
    // thread checks its previous stage after making the next), and none is
    // left behind.
    #[test]
    fn stages_made_side_by_side_keep_their_own_and_leave_none() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let temp = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    let mut held: Option<EtcStage> = None;
                    for _ in 0..20 {
                        let next = stage_in(temp.path(), &etc);
                        for stage in held.iter().chain([&next]) {
                            assert_eq!(
                                fs::read(stage.file(Path::new("group"))).unwrap(),
                                b"FROZEN_GROUP",
                                "a stage its run held was removed beside it"
                            );
                        }
                        held = Some(next);
                    }
                });
            }
        });
        let left: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert!(left.is_empty(), "stages were left behind: {left:?}");
    }

    // (l) A cooperating run's removal loses a new stage no attempt at all,
    // which the order of the two sides settles rather than any count of
    // samples. The creator locks the wrapper before it makes `etc` and holds
    // that lock until its own removal is done, while a sweeper skips a
    // wrapper with no `etc` and only then tries the lock. So a sweeper that
    // sees `etc` either finds the lock held, or locks an inode whose name is
    // already gone or remade, which the identity check in the removal
    // refuses; wrapper names come from an exclusive create, so no other
    // creator shares one. The bound ([`ETC_STAGE_ATTEMPTS`]) is for a
    // process outside this protocol, and the planted tests below cover each
    // way such a process can take an attempt.
    //
    // The test holds that order with one sweep per stage and no threads.
    // The creator's `Opened` hook runs the sweep itself, after the wrapper
    // exists and before the creator locks it, and the sweep's after-lock
    // hook records any wrapper it locks. Waiting for finished sweeps would
    // prove nothing, since a sweeper without the skip only holds the lock
    // for a moment and deletes nothing. A control with an abandoned stage
    // comes first, so the check is known to fire. The work is fixed whatever
    // the host load, and nothing can hang: there are no sweepers to stop and
    // no counter to wait for.
    #[test]
    fn lost_stage_attempts_stay_far_below_the_bound() {
        let temp = tempfile::tempdir().unwrap();
        let orphan = abandoned_stage(temp.path());
        let mut locked = Vec::new();
        sweep_etc_stages(
            temp.path(),
            &filesystem_type(temp.path()),
            |_| {},
            |path| locked.push(path.to_path_buf()),
        );
        assert_eq!(locked, [orphan], "the after-lock check never fired");

        let mut total = 0;
        for _ in 0..25 {
            let mut locked = Vec::new();
            let (dir, lock, lost) =
                locked_etc_stage_dir_planted(temp.path(), ETC_STAGE_PREFIX, &mut |step, _| {
                    if step == AttemptStep::Opened {
                        sweep_etc_stages(
                            temp.path(),
                            &filesystem_type(temp.path()),
                            |_| {},
                            |path| locked.push(path.to_path_buf()),
                        );
                    }
                })
                .unwrap();
            assert!(
                locked.is_empty(),
                "a cooperating sweep locked a new stage: {locked:?}"
            );
            total += lost;
            drop(EtcStage {
                stage: dir.path().join("etc"),
                _dir: dir,
                _frozen: Vec::new(),
                _lock: lock,
            });
        }
        eprintln!("lost stage attempts: {total} in 25 stages");
        assert_eq!(
            total, 0,
            "a cooperating sweep took a new stage, so the order above no longer holds"
        );
    }

    /// What [`planted_attempts`] returns: the temp directory it used (kept
    /// alive), each new stage directory in the order it was made, and the
    /// outcome.
    type Planted = (
        tempfile::TempDir,
        Vec<PathBuf>,
        Result<(tempfile::TempDir, File, usize), Error>,
    );

    /// One locked_etc_stage_dir_planted call in a fresh temp directory, with
    /// `plant` run at each step of each attempt, given the attempt's index.
    fn planted_attempts(mut plant: impl FnMut(usize, AttemptStep, &Path)) -> Planted {
        let temp = tempfile::tempdir().unwrap();
        let mut seen: Vec<PathBuf> = Vec::new();
        let outcome =
            locked_etc_stage_dir_planted(temp.path(), ETC_STAGE_PREFIX, &mut |step, dir| {
                if step == AttemptStep::Made {
                    seen.push(dir.to_path_buf());
                }
                plant(seen.len() - 1, step, dir);
            });
        (temp, seen, outcome)
    }

    // (m) The attempts another run takes in the moment before their lock, each
    // way it can take one, planted: the new run makes another and keeps it;
    // a directory it lost is left to whoever took it.
    #[test]
    fn a_new_stage_removed_before_it_is_opened_is_made_again() {
        let (_temp, seen, outcome) = planted_attempts(|attempt, step, dir| {
            if attempt == 0 && step == AttemptStep::Made {
                fs::remove_dir(dir).unwrap();
            }
        });
        let (dir, lock, lost) = outcome.unwrap();
        assert_eq!((lost, seen.len()), (1, 2));
        assert!(!seen[0].exists());
        assert_eq!(dir.path(), seen[1]);
        assert!(names_open_directory(dir.path(), &lock));
        let other = File::open(dir.path()).unwrap();
        assert!(
            flock(&other, libc::LOCK_EX | libc::LOCK_NB).is_err(),
            "the stage this run kept is not locked"
        );
    }

    #[test]
    fn a_stage_replaced_before_open_is_never_adopted() {
        let (_temp, seen, outcome) = planted_attempts(|attempt, step, dir| {
            if attempt == 0 && step == AttemptStep::Made {
                fs::rename(dir, dir.with_file_name("moved")).unwrap();
                plant_unrelated_directory(dir);
            }
        });
        let (dir, _lock, lost) = outcome.unwrap();
        assert_eq!((lost, seen.len()), (1, 2));
        assert_eq!(dir.path(), seen[1]);
        assert_unrelated_directory_intact(&seen[0]);
    }

    #[test]
    fn a_new_stage_another_run_holds_is_left_to_it() {
        let mut holder = None;
        let (_temp, seen, outcome) = planted_attempts(|attempt, step, dir| {
            if attempt == 0 && step == AttemptStep::Opened {
                let held = File::open(dir).unwrap();
                flock(&held, libc::LOCK_EX).unwrap();
                holder = Some(held);
            }
        });
        let (dir, _lock, lost) = outcome.unwrap();
        assert_eq!((lost, seen.len()), (1, 2));
        assert!(
            seen[0].is_dir(),
            "the held directory was removed by its path"
        );
        assert_eq!(dir.path(), seen[1]);
        drop(holder);
        fs::remove_dir(&seen[0]).unwrap();
    }

    #[test]
    fn a_new_stage_remade_before_its_lock_is_not_taken() {
        let (_temp, seen, outcome) = planted_attempts(|attempt, step, dir| {
            if attempt == 0 && step == AttemptStep::Opened {
                fs::remove_dir(dir).unwrap();
                fs::create_dir(dir).unwrap();
            }
        });
        let (dir, _lock, lost) = outcome.unwrap();
        assert_eq!((lost, seen.len()), (1, 2));
        assert!(
            seen[0].is_dir(),
            "the directory made again by another run was removed by its path"
        );
        assert_eq!(dir.path(), seen[1]);
        fs::remove_dir(&seen[0]).unwrap();
    }

    #[test]
    fn a_stage_every_attempt_of_which_is_lost_is_refused_by_name() {
        let (temp, seen, outcome) = planted_attempts(|_, step, dir| {
            if step == AttemptStep::Made {
                fs::remove_dir(dir).unwrap();
            }
        });
        let error = format!("{:#}", outcome.expect_err("every attempt was lost"));
        assert_eq!(seen.len(), ETC_STAGE_ATTEMPTS);
        assert!(
            error.contains(&format!(
                "Failed to create the private staged guest /etc in {}",
                temp.path().display()
            )) && error.contains(&format!("each of the {ETC_STAGE_ATTEMPTS} directories")),
            "{error}"
        );
    }

    // (n) A stage a guest that hermit execs may outlive hermit with is never
    // removed by another run, even with its lock free: it takes another name.
    #[test]
    fn a_stage_an_execd_guest_may_use_is_never_removed_by_another_run() {
        let sandbox = tempfile::tempdir().unwrap();
        let etc = sandbox_etc(sandbox.path());
        let temp = tempfile::tempdir().unwrap();
        let unswept = stage_of(temp.path(), &etc, StageUsers::HermitAndExecdGuest);
        let name = unswept._dir.path().file_name().unwrap().to_owned();
        assert!(
            name.as_bytes()
                .starts_with(ETC_STAGE_UNSWEPT_PREFIX.as_bytes())
        );
        assert!(!name.as_bytes().starts_with(ETC_STAGE_PREFIX.as_bytes()));
        // One whose hermit was killed: no lock, never removed.
        let orphaned = temp
            .path()
            .join(format!("{ETC_STAGE_UNSWEPT_PREFIX}killed"));
        fs::create_dir_all(orphaned.join("etc")).unwrap();
        drop(stage_in(temp.path(), &etc));
        assert!(orphaned.join("etc").is_dir());
        fs::remove_dir_all(&orphaned).unwrap();
        drop(unswept);
    }

    // (o) The guard's own stage gone is reported, since a held stage removed
    // by another process is what the lock exists to prevent; an abandoned
    // stage another run removed first is not.
    #[test]
    fn a_held_stage_found_gone_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let (dir, lock) = locked_etc_stage_dir(temp.path(), ETC_STAGE_PREFIX).unwrap();
        let gone = dir.path();
        fs::rename(gone, temp.path().join("moved")).unwrap();
        assert!(remove_etc_stage(gone, &lock, IfGone::Report, |_| {}));
        assert!(!remove_etc_stage(gone, &lock, IfGone::Quiet, |_| {}));
    }

    // (f) Only a directory whose owner lacks read, write or search is changed.
    // One that already grants all three keeps its mode and gets no chmod: the
    // inotify `IN_ATTRIB` event every chmod raises, same mode or not, never
    // comes for it. (Its change time is checked too, though a same-mode chmod
    // moves that only on kernels and filesystems with fine-grained change
    // times.) Each directory missing one of the three bits opens to the
    // owner: 0555 (no write), 0300 (no read) and 0600 (no search), each
    // holding an entry. The same watch must report each of those three
    // chmods by name, so a watch that delivers nothing fails instead of
    // passing. The tree is opened and removed before any assert.
    #[test]
    fn restore_owner_access_changes_only_directories_that_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let open = dir.path().join("open");
        let shut = [
            ("no-write", 0o555, 0o755),
            ("no-read", 0o300, 0o700),
            ("no-search", 0o600, 0o700),
        ];
        for (name, _, _) in shut {
            fs::create_dir_all(open.join(name)).unwrap();
            fs::write(open.join(name).join("entry"), b"ENTRY").unwrap();
        }
        for (name, mode, _) in shut {
            fs::set_permissions(open.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        let path = CString::new(open.as_os_str().as_bytes()).unwrap();
        // SAFETY: `inotify_init1` takes no pointer; the descriptor it returns
        // is owned just below.
        let inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(
            inotify >= 0,
            "inotify_init1: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `inotify_init1` returned a new owned descriptor.
        let inotify = unsafe { OwnedFd::from_raw_fd(inotify) };
        // SAFETY: the descriptor is owned above, and `path` is a NUL-terminated
        // CString that outlives the call.
        let watch =
            unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), libc::IN_ATTRIB) };
        assert!(
            watch >= 0,
            "inotify_add_watch: {}",
            io::Error::last_os_error()
        );
        let before = fs::metadata(&open).unwrap();
        restore_owner_access(libc::AT_FDCWD, &path);
        let after = fs::metadata(&open).unwrap();
        // The events for `open` itself are those with no name; a child's
        // chmod reports with its name.
        let mut events = [0_u8; 4096];
        // SAFETY: reads into an owned buffer of the length given.
        let got = unsafe {
            libc::read(
                inotify.as_raw_fd(),
                events.as_mut_ptr().cast(),
                events.len(),
            )
        };
        let read_error = io::Error::last_os_error();
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut on_open = 0;
        let mut on_children = Vec::new();
        let mut offset = 0;
        while got > 0 && offset + header <= got as usize {
            let mask = u32::from_ne_bytes(events[offset + 4..offset + 8].try_into().unwrap());
            let len = u32::from_ne_bytes(events[offset + 12..offset + 16].try_into().unwrap());
            let name = &events[offset + header..offset + header + len as usize];
            if mask & libc::IN_ATTRIB != 0 {
                if len == 0 {
                    on_open += 1;
                } else {
                    let end = name
                        .iter()
                        .position(|&byte| byte == 0)
                        .unwrap_or(name.len());
                    on_children.push(String::from_utf8_lossy(&name[..end]).into_owned());
                }
            }
            offset += header + len as usize;
        }
        on_children.sort();
        let opened: Vec<_> = shut
            .iter()
            .map(|&(name, mode, expected)| {
                let now = fs::metadata(open.join(name)).unwrap().mode() & 0o7777;
                (name, mode, expected, now)
            })
            .collect();
        // Everything the asserts need is read; open the whole tree to its
        // owner and remove it first, so a failing run leaves nothing behind
        // in the temp directory, as the suite's convention above requires.
        assert!(etc_stage_leaked(open.clone()).is_some());
        for (name, mode, expected, now) in opened {
            assert_eq!(now, expected, "{name} ({mode:o}) opens to its owner");
        }
        // The watch was live in this run: each of the three child chmods
        // arrived, by name. Only then does no event for `open` mean no chmod.
        assert_eq!(
            on_children,
            ["no-read", "no-search", "no-write"],
            "inotify read returned {got} ({read_error})"
        );
        assert_eq!(on_open, 0, "a directory that needed nothing was chmodded");
        assert_eq!(
            after.mode() & 0o7777,
            0o755,
            "an open directory keeps its mode"
        );
        assert_eq!(
            (after.ctime(), after.ctime_nsec()),
            (before.ctime(), before.ctime_nsec()),
            "a directory that needed nothing kept its change time"
        );
    }

    #[test]
    fn a_cache_snapshot_keeps_its_origin_across_copies_and_source_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ld.so.cache");
        fs::write(&path, b"captured cache").unwrap();
        let source = File::open(&path).unwrap();
        let origin = HostFileIdentity::from_stat(&nix::sys::stat::fstat(&source).unwrap());
        let snapshot = LdSoCacheSnapshot::of_path(&path).unwrap();
        let replacement = directory.path().join("new");
        fs::write(&replacement, b"different host cache").unwrap();
        fs::rename(replacement, &path).unwrap();
        let (_, first) = identity_hardening_mounts(Some(&snapshot)).unwrap();
        let (_, second) = identity_hardening_mounts(Some(&snapshot)).unwrap();
        let first_identity = &first.host_input_snapshots()[0];
        let second_identity = &second.host_input_snapshots()[0];
        assert_ne!(first_identity.physical, second_identity.physical);
        for (guard, identity) in [(&first, first_identity), (&second, second_identity)] {
            assert_eq!(identity.origin, origin);
            assert_ne!(identity.physical, origin);
            assert_eq!(
                identity.content,
                detcore::Digest::new(b"captured cache").to_string()
            );
            assert_eq!(
                fs::read(guard.frozen_etc_path(Path::new(LD_SO_CACHE)).unwrap()).unwrap(),
                b"captured cache"
            );
        }
        assert_ne!(LdSoCacheSnapshot::of_path(&path).unwrap(), snapshot);
        assert_eq!(
            LdSoCacheSnapshot::of_path(&directory.path().join("absent")).unwrap(),
            LdSoCacheSnapshot(None)
        );
    }

    #[test]
    fn a_cache_capture_refuses_an_in_place_change_during_its_read() {
        let mut source = tempfile::NamedTempFile::new().unwrap();
        source.write_all(b"original").unwrap();
        let refused =
            LdSoCacheSnapshot::capture(File::open(source.path()).unwrap(), |file, bytes| {
                file.read_to_end(bytes)?;
                // Keep both size and mtime: ctime must still expose this rewrite.
                let mtime = source.as_file().metadata()?.modified()?;
                fs::write(source.path(), b"modified")?;
                source.as_file().set_modified(mtime)?;
                Ok(())
            })
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("changed while it was captured"),
            "{refused}"
        );
    }

    #[test]
    fn mountinfo_provenance_uses_object_identity_not_temp_name_or_target() {
        let actual = tempfile::NamedTempFile::new().expect("create actual temporary source");
        let target = actual.path().to_path_buf();
        let matching =
            MountInfoRootSource::new(actual.path(), &target, b"/tmpvol/.hermit/matching").unwrap();
        let guard = IdentityGuard {
            _etc_stage: None,
            ld_so_cache_origin: None,
            _nscd_dir: None,
            mountinfo_roots: vec![matching],
            user_mount_targets: Vec::new(),
            user_binds: Vec::new(),
            user_tmpfs_targets: Vec::new(),
            host_rows: Vec::new(),
            plan: MountPlan::Unrecorded,
            directory_placeholder: None,
        };

        let rewrites = guard.mountinfo_root_rewrites().unwrap();
        assert_eq!(rewrites.len(), 1);
        assert_eq!(rewrites[0].deterministic_root, b"/tmpvol/.hermit/matching");
        assert_eq!(rewrites[0].raw_root_prefix, None);
        assert_eq!(rewrites[0].raw_mountpoint_prefix, None);
        assert_ne!(rewrites[0].raw_mount_id, 0);
    }

    #[test]
    fn private_tmp_provenance_marks_descendant_roots_for_rewriting() {
        let private_tmp = tempfile::TempDir::new().expect("create private tmp");
        let provenance = MountInfoRootSource::private_tmp(private_tmp.path()).unwrap();
        assert!(provenance.rewrite_descendant_roots);
        assert_eq!(
            provenance.raw_mountpoint_prefix.as_deref(),
            Some(mountinfo_escape_path(private_tmp.path()).as_slice())
        );
        assert_eq!(
            provenance.deterministic_mountpoint_prefix.as_deref(),
            Some(b"/tmp".as_slice())
        );
    }

    #[test]
    fn image_container_registers_only_an_automatic_private_tmp() {
        let rootfs = tempfile::TempDir::new().expect("create image rootfs");
        let private_tmp = tempfile::TempDir::new().expect("create private tmp");
        let (_, generated) = image_container(
            rootfs.path(),
            private_tmp.path(),
            false,
            None,
            true,
            true,
            ImageContainerOpts {
                bind_kvm: false,
                workdir_binds: &[],
                mounts: &[],
            },
        )
        .expect("construct image container with generated tmp");
        assert_eq!(generated.mountinfo_roots.len(), 1);

        let (_, supplied) = image_container(
            rootfs.path(),
            private_tmp.path(),
            false,
            None,
            false,
            true,
            ImageContainerOpts {
                bind_kvm: false,
                workdir_binds: &[],
                mounts: &[],
            },
        )
        .expect("construct image container with user tmp");
        assert!(supplied.mountinfo_roots.is_empty());
    }

    #[test]
    fn fdinfo_mount_id_parser_refuses_malformed_duplicates_and_missing_fields() {
        assert_eq!(
            detcore_model::procfs::parse_fdinfo_mount_id(b"pos:\t0\nmnt_id:\t37\n").unwrap(),
            37
        );
        for malformed in [
            "pos:\t0\n",
            "mnt_id:\tbad\nmnt_id:\t37\n",
            "mnt_id:\t37\nmnt_id:\t38\n",
            "mnt_id:\t37 trailing\n",
            "mnt_id:\t18446744073709551616\n",
        ] {
            assert!(
                detcore_model::procfs::parse_fdinfo_mount_id(malformed.as_bytes()).is_none(),
                "accepted malformed fdinfo: {malformed:?}"
            );
        }
    }

    #[test]
    fn mountinfo_provenance_refuses_a_same_target_lookalike() {
        let actual = tempfile::NamedTempFile::new().expect("create actual temporary source");
        let lookalike = tempfile::NamedTempFile::new().expect("create lookalike temporary source");
        let target = actual.path().to_path_buf();
        let same_target_wrong_source =
            MountInfoRootSource::new(lookalike.path(), &target, b"/tmpvol/.hermit/lookalike")
                .unwrap();
        let guard = IdentityGuard {
            _etc_stage: None,
            ld_so_cache_origin: None,
            _nscd_dir: None,
            mountinfo_roots: vec![same_target_wrong_source],
            user_mount_targets: Vec::new(),
            user_binds: Vec::new(),
            user_tmpfs_targets: Vec::new(),
            host_rows: Vec::new(),
            plan: MountPlan::Unrecorded,
            directory_placeholder: None,
        };

        let error = guard.mountinfo_root_rewrites().unwrap_err().to_string();
        assert!(error.contains("does not match the pinned Hermit-owned source"));
    }

    #[test]
    fn explicit_tmp_mount_discards_private_tmp_provenance_before_resolution() {
        let private_tmp = tempfile::TempDir::new().expect("create private tmp");
        let mut guard = IdentityGuard::empty();
        guard.add_private_tmp(private_tmp.path()).unwrap();
        assert_eq!(guard.mountinfo_roots.len(), 1);

        let mut mounts = Vec::new();
        guard.discard_mounts_shadowed_by(&mut mounts, Path::new("/tmp"));
        assert!(guard.mountinfo_roots.is_empty());
    }

    #[test]
    fn ordered_user_mounts_do_not_reuse_stale_host_resolution() {
        let var_run_is_run = fs::canonicalize("/var/run").ok() == fs::canonicalize("/run").ok();
        if !var_run_is_run {
            return;
        }

        let mut guard = IdentityGuard::empty();
        guard.mountinfo_roots.push(MountInfoRootSource {
            source: None,
            target: PathBuf::from("/run/nscd"),
            deterministic_root: Some(DETERMINISTIC_NSCD_ROOT.to_vec()),
            rewrite_descendant_roots: false,
            raw_mountpoint_prefix: None,
            deterministic_mountpoint_prefix: None,
        });
        let mut mounts = vec![PlannedMount::hermit(Mount::bind("/tmp", "/run/nscd"))];

        guard.discard_mounts_shadowed_by(&mut mounts, Path::new("/var"));
        guard.discard_mounts_shadowed_by(&mut mounts, Path::new("/var/run/nscd"));

        assert_eq!(mounts.len(), 1);
        assert_eq!(guard.mountinfo_roots.len(), 1);

        for direct_target in ["/run", "/var/run/nscd"] {
            let mut guard = IdentityGuard::empty();
            guard.mountinfo_roots.push(MountInfoRootSource {
                source: None,
                target: PathBuf::from("/run/nscd"),
                deterministic_root: Some(DETERMINISTIC_NSCD_ROOT.to_vec()),
                rewrite_descendant_roots: false,
                raw_mountpoint_prefix: None,
                deterministic_mountpoint_prefix: None,
            });
            let mut mounts = vec![PlannedMount::hermit(Mount::bind("/tmp", "/run/nscd"))];
            guard.discard_mounts_shadowed_by(&mut mounts, Path::new(direct_target));
            assert!(mounts.is_empty(), "{direct_target} must shadow /run/nscd");
            assert!(guard.mountinfo_roots.is_empty());
        }
    }

    #[test]
    fn shadow_detection_follows_the_host_var_run_target() {
        let var_run_is_run = fs::canonicalize("/var/run").ok() == fs::canonicalize("/run").ok();
        assert_eq!(
            mount_target_is_shadowed(Path::new("/var/run/nscd"), Path::new("/var")),
            !var_run_is_run
        );
        assert_eq!(
            mount_target_is_shadowed(Path::new("/var/run/nscd"), Path::new("/run")),
            var_run_is_run
        );
        assert!(!mount_target_is_shadowed(
            Path::new("/var/run/nscd"),
            Path::new("/var/lib")
        ));
    }

    #[test]
    fn affinity_core_is_an_actual_member_of_a_sparse_allowed_mask() {
        let mut affinity = CpuSet::new();
        for cpu in [7, 31, 211] {
            affinity.set(cpu).expect("valid sparse CPU id");
        }
        let allowed = cpu_ids(&affinity);
        assert_eq!(allowed, [7, 31, 211]);
        for _ in 0..128 {
            // Without a /proc/stat reading, the draw is over every allowed CPU.
            let (selected, basis) =
                super::super::pinned_cpu::choose_with(&allowed, |_| None).expect("non-empty mask");
            assert!(
                allowed.contains(&selected),
                "selected CPU {selected} ({basis})"
            );
        }
        assert_eq!(super::super::pinned_cpu::choose_with(&[], |_| None), None);
    }

    /// How the candidate init in [`arm_after_the_parent_crossed`] ended: its
    /// raw wait status, and whether it wrote the byte a guest start would
    /// follow.
    type ArmOutcome = (i32, bool);

    /// The fork-to-`prctl` window, made deterministic. H (this isolated
    /// process) is a child subreaper and forks P, which holds the invocation's
    /// capped budget; P forks C, the candidate init, then crosses the cap
    /// through the production `CappedWriter` path, which exits 123. C waits
    /// until its parent is no longer P -- that is, until P has run `exit_notify`
    /// and C was re-parented to H -- so `arm` deterministically runs after the
    /// parent that crossed is gone. (EOF on a pipe would not do: P's descriptors
    /// close before `exit_notify`, so C could arm in time and be killed by the
    /// death signal with or without the guard, and the test would pass either
    /// way.) If `arm` returns, C writes the marker byte and exits 0.
    fn arm_after_the_parent_crossed(arm: fn() -> bool) -> ArmOutcome {
        use std::io::Read as _;

        in_isolated_process(move || {
            let budget = crate::app::tracing::LogBudget::new(100).map_err(|e| e.to_string())?;
            // Only in this isolated process; the harness registers nothing.
            crate::app::tracing::register_invocation_log_budget(Some(budget.clone()));
            // SAFETY: `prctl` touches no caller memory; this process is a fresh
            // fork, so the attribute reaches no other test.
            if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } == -1 {
                return Err(format!("subreaper: {}", io::Error::last_os_error()));
            }
            let mut fds = [0; 2];
            // SAFETY: `fds` is a correctly sized out-parameter.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
                return Err(format!("pipe: {}", io::Error::last_os_error()));
            }
            let (read_fd, marker_fd) = (fds[0], fds[1]);
            // SAFETY: this process has one thread. P and C call only the code
            // under test, write(2), usleep and _exit, and never return.
            let p = unsafe { libc::fork() };
            if p == -1 {
                return Err(format!("fork P: {}", io::Error::last_os_error()));
            }
            if p == 0 {
                unsafe {
                    libc::close(read_fd);
                    let parent = libc::getpid();
                    let c = libc::fork();
                    if c == -1 {
                        libc::_exit(70);
                    }
                    if c == 0 {
                        // At most 10 s, so a regression cannot hang the suite.
                        let mut waits = 0;
                        while libc::getppid() == parent {
                            waits += 1;
                            if waits > 10_000 {
                                libc::_exit(71);
                            }
                            libc::usleep(1000);
                        }
                        if !arm() {
                            libc::_exit(72);
                        }
                        libc::write(marker_fd, b"G".as_ptr().cast(), 1);
                        libc::_exit(0);
                    }
                    libc::close(marker_fd);
                    let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
                    let mut writer = crate::app::tracing::CappedWriter::file(
                        std::fs::File::from_raw_fd(null),
                        0,
                        Some(budget.clone()),
                    );
                    let _ = writer.write_all(&[b'a'; 60]);
                    let _ = writer.write_all(&[b'b'; 60]);
                    // Not reached: the second write crosses and exits 123.
                    libc::_exit(73);
                }
            }
            // SAFETY: `marker_fd` came from the pipe above and is not used
            // again in this process.
            unsafe { libc::close(marker_fd) };
            let mut status = 0;
            // SAFETY: P is our own child, and `status` outlives the call.
            if unsafe { libc::waitpid(p, &mut status, 0) } != p {
                return Err(format!("waitpid P: {}", io::Error::last_os_error()));
            }
            if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != hermit::HERMIT_LOG_CAP_EXIT
            {
                return Err(format!(
                    "P did not cross the cap and exit 123: status {status:#x}"
                ));
            }
            // C was re-parented to this subreaper when P ran `exit_notify`,
            // which happened before P could be reaped.
            let mut c_status = 0;
            // SAFETY: as above; C is now our only child.
            if unsafe { libc::waitpid(-1, &mut c_status, 0) } <= 0 {
                return Err(format!("waitpid C: {}", io::Error::last_os_error()));
            }
            let mut marker = Vec::new();
            // SAFETY: `read_fd` came from the pipe above; every write end is
            // closed now that P and C have exited.
            unsafe { std::fs::File::from_raw_fd(read_fd) }
                .read_to_end(&mut marker)
                .map_err(|e| e.to_string())?;
            Ok((c_status, !marker.is_empty()))
        })
    }

    fn assert_stopped_by_the_crossing(name: &str, (status, marker): ArmOutcome) {
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == hermit::HERMIT_LOG_CAP_EXIT,
            "{name}: armed after its parent crossed --max-log-bytes and exited 123, so its death \
             signal can never arrive; it must exit 123 itself, but its wait status was \
             {status:#x} (exit code {}){}",
            libc::WEXITSTATUS(status),
            if marker {
                ", and it went on to the guest start"
            } else {
                ""
            },
        );
        assert!(
            !marker,
            "{name}: it exited 123 but wrote the guest-start marker first"
        );
    }

    /// A container init whose parent crossed the cap before the init armed its
    /// death signal must not go on to start a guest.
    #[test]
    fn log_cap_crossed_before_the_container_init_arms_stops_the_init() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let outcome = arm_after_the_parent_crossed(|| arm_container_init_guards().is_ok());
        assert_stopped_by_the_crossing("arm_container_init_guards", outcome);
    }

    /// The same window on the `run --namespace-only` launch path, whose child
    /// arms in `pre_exec` and then execs the guest itself.
    #[test]
    fn log_cap_crossed_before_the_namespace_only_guest_arms_stops_the_exec() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let outcome = arm_after_the_parent_crossed(|| arm_namespace_only_guest().is_ok());
        assert_stopped_by_the_crossing("arm_namespace_only_guest", outcome);
    }

    /// A stat line whose comm holds non-UTF-8 bytes still reveals its
    /// process group, so the caller is not mistaken for unknown.
    #[test]
    fn a_nonutf8_comm_stat_line_still_yields_its_group() {
        let stat =
            b"6502 (\xff\xfeprobe) S 6400 4242 4242 0 -1 4194304 100 0 0 0 0 0 0 0 20 0 1 0 5000";
        assert_eq!(parse_process_group(stat), Some(4242));
        assert_eq!(parse_process_group(b"1 (init) S 0 1 1 0 -1 0"), Some(1));
        assert_eq!(parse_process_group(b"garbage"), None);
    }

    /// Hermit refuses a `--namespace-only` guest's `kill(0, sig)` only while
    /// the caller is in Hermit's process group, or its group is unknown; a
    /// signal 0, any other pid, and a caller that leads its own group pass
    /// (https://github.com/rrnewton/hermit/issues/4065). The i386 `kill`
    /// counts too.
    #[test]
    fn only_a_group_kill_from_hermits_group_is_refused() {
        let args = |pid: i64, sig: i64| [pid as u64, sig as u64, 0, 0, 0, 0];
        let hermit = 40;
        assert!(refuses_group_kill(
            args(0, libc::SIGUSR1 as i64),
            Some(hermit),
            hermit
        ));
        assert!(refuses_group_kill(
            args(0, libc::SIGKILL as i64),
            None,
            hermit
        ));
        assert!(!refuses_group_kill(args(0, 0), Some(hermit), hermit));
        // An invalid signal number is the kernel's EINVAL, not a refusal.
        assert!(!refuses_group_kill(args(0, 100), Some(hermit), hermit));
        // Real-time signals are refused too: SIGRTMIN and SIGRTMAX.
        assert!(refuses_group_kill(args(0, 34), Some(hermit), hermit));
        assert!(refuses_group_kill(args(0, 64), Some(hermit), hermit));
        assert!(!refuses_group_kill(
            args(0, libc::SIGUSR1 as i64),
            Some(7),
            hermit
        ));
        assert!(!refuses_group_kill(
            args(-1, libc::SIGUSR1 as i64),
            Some(hermit),
            hermit
        ));
        assert!(!refuses_group_kill(
            args(5, libc::SIGTERM as i64),
            Some(hermit),
            hermit
        ));
        // The register holds the pid in its low 32 bits.
        assert!(refuses_group_kill(
            args(1 << 32, libc::SIGUSR1 as i64),
            Some(hermit),
            hermit
        ));
        assert!(is_kill(libc::SYS_kill as i32, 0xc000_003e));
        assert!(is_kill(I386_KILL, AUDIT_ARCH_I386));
        assert!(!is_kill(I386_KILL, 0xc000_003e));
        assert!(!is_kill(libc::SYS_getpid as i32, 0xc000_003e));
    }
}
