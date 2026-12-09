/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */
//! Host retention for the private-directory permission capability. The only
//! input authorities are receipts from actual fresh tmpfs mount operations.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::ffi::CString;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use detcore_model::private_directory::DirectoryObject;
use detcore_model::private_directory::DirectoryObservation;
use detcore_model::private_directory::PrivateDirectoryAuthority;
use reverie::process::FreshTmpfsInstallation;
use reverie::process::FreshTmpfsRoot;

type Check<T> = Result<T, &'static str>;

pub(crate) struct InstalledRoots {
    roots: BTreeMap<Vec<u8>, FreshTmpfsRoot>,
    namespace: OwnedFd,
    root: OwnedFd,
    ids: [u32; 4],
    groups: Vec<u32>,
}

impl InstalledRoots {
    pub(crate) fn claim(pending: &[(PathBuf, FreshTmpfsInstallation)]) -> Check<Self> {
        let namespace = open(c"/proc/thread-self/ns/mnt", libc::O_RDONLY)?;
        let root = resolve(c"/")?;
        let mut roots = BTreeMap::new();
        for (path, installation) in pending {
            let proof = installation.claim().map_err(|_| "installation-unproved")?;
            let name = path.as_os_str().as_bytes().to_vec();
            let cpath = CString::new(name.clone()).map_err(|_| "invalid-installation-path")?;
            let current = resolve(&cpath)?;
            proof
                .validate_fd(current.as_fd())
                .map_err(|_| "installation-lookup-changed")?;
            if roots.insert(name, proof).is_some() {
                return Err("duplicate-installation-path");
            }
        }
        Ok(Self {
            roots,
            namespace,
            root,
            ids: ids(),
            groups: groups()?,
        })
    }
}

impl PrivateDirectoryAuthority for InstalledRoots {
    fn contains(&self, path: &[u8]) -> bool {
        self.roots.contains_key(path)
    }

    fn validate(&self, path: &[u8], observed: &DirectoryObservation) -> Check<()> {
        let proof = self.roots.get(path).ok_or("outside-logical-set")?;
        let name = CString::new(path).map_err(|_| "invalid-query-path")?;
        let target = resolve(&name)?;
        // The mount ID is essential: a bind can have the same device/inode.
        proof
            .validate_fd(target.as_fd())
            .map_err(|_| "mount-root-or-metadata-changed")?;
        let current_namespace = open(c"/proc/thread-self/ns/mnt", libc::O_RDONLY)?;
        let namespace = namespace_identity(&self.namespace)?;
        if namespace_identity(&current_namespace)? != namespace
            || (observed.namespace_device, observed.namespace_inode) != namespace
        {
            return Err("namespace-changed");
        }
        let current_root = resolve(c"/")?;
        if object(&current_root)? != object(&self.root)? || observed.root != object(&self.root)? {
            return Err("lookup-context-changed");
        }
        if observed.target != object(&target)? {
            return Err("query-target-changed");
        }
        if observed.ids != self.ids
            || observed.groups != self.groups
            || ids() != self.ids
            || groups()? != self.groups
        {
            return Err("credentials-changed");
        }
        Ok(())
    }
}

fn open(path: &CStr, flags: i32) -> Check<OwnedFd> {
    // SAFETY: live NUL-terminated path, no O_CREAT; success transfers a new fd.
    let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err("descriptor-open");
    }
    // SAFETY: the successful open owns this descriptor exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn resolve(path: &CStr) -> Check<OwnedFd> {
    let how = [
        (libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64,
        0,
        0x02 | 0x04,
    ];
    // SAFETY: path and the three-word Linux open_how remain live across syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            how.as_ptr(),
            24usize,
        )
    };
    if result < 0 {
        return Err("lookup-unproved");
    }
    let fd = i32::try_from(result).map_err(|_| "descriptor-range")?;
    // SAFETY: successful openat2 returned a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn object(fd: &OwnedFd) -> Check<DirectoryObject> {
    let mut value = std::mem::MaybeUninit::<libc::statx>::uninit();
    let required = libc::STATX_TYPE
        | libc::STATX_MODE
        | libc::STATX_UID
        | libc::STATX_GID
        | libc::STATX_INO
        | 0x1000;
    // SAFETY: valid descriptor, fixed empty pathname and live writable output.
    if unsafe {
        libc::statx(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            required,
            value.as_mut_ptr(),
        )
    } != 0
    {
        return Err("object-statx");
    }
    // SAFETY: successful statx initialized the output.
    let value = unsafe { value.assume_init() };
    if value.stx_mask & required != required {
        return Err("object-statx-incomplete");
    }
    Ok(DirectoryObject {
        device: libc::makedev(value.stx_dev_major, value.stx_dev_minor),
        inode: value.stx_ino,
        mount_id: value.stx_mnt_id,
        mode: u32::from(value.stx_mode),
        uid: value.stx_uid,
        gid: value.stx_gid,
    })
}
fn namespace_identity(fd: &OwnedFd) -> Check<(u64, u64)> {
    let mut value = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid descriptor and live writable output.
    if unsafe { libc::fstat(fd.as_raw_fd(), value.as_mut_ptr()) } != 0 {
        return Err("namespace-stat");
    }
    // SAFETY: successful fstat initialized the output.
    let value = unsafe { value.assume_init() };
    Ok((value.st_dev, value.st_ino))
}
fn ids() -> [u32; 4] {
    // SAFETY: these identity queries have no pointer arguments or side effects.
    unsafe {
        [
            libc::getuid(),
            libc::geteuid(),
            libc::getgid(),
            libc::getegid(),
        ]
    }
}
fn groups() -> Check<Vec<u32>> {
    // SAFETY: zero-length query does not dereference its null output pointer.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if !(0..=256).contains(&count) {
        return Err("credential-group-capacity");
    }
    let mut groups = vec![0; count as usize];
    // SAFETY: the output owns exactly count gid_t elements.
    if unsafe { libc::getgroups(count, groups.as_mut_ptr()) } != count {
        return Err("credential-groups-changed");
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use reverie::process::Container;
    use reverie::process::Mount;
    use reverie::process::Namespace;

    use super::*;

    fn name(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    // Real mutations, only inside this test's isolated user/mount namespace.
    // They deliberately do not mint another production installation receipt.
    fn bind_alias(source: &Path, target: &Path) {
        std::fs::create_dir(target).unwrap();
        let source = name(source);
        let target = name(target);
        // SAFETY: live paths, null unused fstype/data, isolated namespace.
        assert_eq!(
            unsafe {
                libc::mount(
                    source.as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            },
            0,
            "actual test bind mount"
        );
        assert_eq!(
            unsafe {
                libc::mount(
                    std::ptr::null(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_PRIVATE,
                    std::ptr::null(),
                )
            },
            0,
            "actual private propagation"
        );
    }

    fn replace_mount(target: &Path) {
        let target = name(target);
        // SAFETY: live paths and fixed filesystem, isolated namespace.
        assert_eq!(
            unsafe {
                libc::mount(
                    c"tmpfs".as_ptr(),
                    target.as_ptr(),
                    c"tmpfs".as_ptr(),
                    0,
                    std::ptr::null(),
                )
            },
            0,
            "actual replacement tmpfs mount"
        );
    }

    fn observe(path: &Path) -> DirectoryObservation {
        let namespace = open(c"/proc/thread-self/ns/mnt", libc::O_RDONLY).unwrap();
        let (namespace_device, namespace_inode) = namespace_identity(&namespace).unwrap();
        DirectoryObservation {
            namespace_device,
            namespace_inode,
            root: object(&resolve(c"/").unwrap()).unwrap(),
            target: object(&resolve(&name(path)).unwrap()).unwrap(),
            ids: ids(),
            groups: groups().unwrap(),
        }
    }

    // Every proof comes from real mount(2) in this isolated installing child.
    // The outer test harness first reexecs with only this one test.
    fn fresh(mut body: impl FnMut(&Path, &FreshTmpfsInstallation)) {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("root");
        let (mount, receipt) = Mount::tmpfs(&path)
            .touch_target()
            .retain_fresh_tmpfs()
            .unwrap();
        let result = Container::new()
            .unshare(Namespace::USER | Namespace::MOUNT)
            .map_root()
            .mount(Mount::new("/").rprivate())
            .mount(mount)
            .run(|| {
                body(&path, &receipt);
                true
            });
        assert_eq!(result, Ok(true), "isolated authentic mount control");
        assert_eq!(
            receipt.claim().unwrap_err(),
            reverie::syscalls::Errno::EAGAIN,
            "installing-child receipt must not materialize in parent COW state"
        );
    }

    fn install(path: &Path, receipt: &FreshTmpfsInstallation) -> InstalledRoots {
        InstalledRoots::claim(&[(path.to_owned(), receipt.clone())]).unwrap()
    }

    #[test]
    fn private_directory_real_fresh_root_and_original_queries() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_real_fresh_root_and_original_queries"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            let key = path.as_os_str().as_bytes();
            let observed = observe(path);
            assert!(authority.contains(key));
            assert_eq!(
                authority.validate(key, &observed),
                Ok(()),
                "real fresh root must authenticate"
            );
            assert_eq!(
                receipt.claim().unwrap_err(),
                reverie::syscalls::Errno::EALREADY
            );
            let config = detcore_model::config::Config {
                private_directory_roots: detcore_model::private_directory::PrivateDirectoryRoots(
                    Some(std::sync::Arc::new(InstalledRoots::claim(&[]).unwrap())),
                ),
                ..Default::default()
            };
            let wire = serde_json::to_string(&config).unwrap();
            assert!(!wire.contains("private_directory_roots"));
            let restored: detcore_model::config::Config = serde_json::from_str(&wire).unwrap();
            assert!(restored.private_directory_roots.0.is_none());
            let path = name(path);
            for mode in 0..8 {
                // Actual Linux return, never an inferred access mask.
                // SAFETY: path is live; both syscalls take only these scalar arguments.
                let access = unsafe { libc::syscall(libc::SYS_access, path.as_ptr(), mode) };
                let access_errno = std::io::Error::last_os_error().raw_os_error();
                let old = unsafe {
                    libc::syscall(libc::SYS_faccessat, -9876, path.as_ptr(), mode, usize::MAX)
                };
                let old_errno = std::io::Error::last_os_error().raw_os_error();
                assert_eq!(
                    old, access,
                    "absolute path ignores dirfd; raw faccessat ignores arg4"
                );
                if access < 0 {
                    assert_eq!(old_errno, access_errno);
                }
                for bits in 0..8 {
                    let flags = if bits & 1 != 0 { libc::AT_EACCESS } else { 0 }
                        | if bits & 2 != 0 {
                            libc::AT_SYMLINK_NOFOLLOW
                        } else {
                            0
                        }
                        | if bits & 4 != 0 {
                            libc::AT_EMPTY_PATH
                        } else {
                            0
                        };
                    let actual = unsafe {
                        libc::syscall(libc::SYS_faccessat2, -9876, path.as_ptr(), mode, flags)
                    };
                    // This fixture's real/effective IDs coincide; it is not a
                    // control for swapping them. That old decision test stays.
                    assert_eq!(actual, access, "mode={mode} flags={flags:#x}");
                    assert_eq!(authority.validate(key, &observed), Ok(()));
                }
            }
        });
    }

    #[test]
    fn private_directory_nonfresh_tmpfs_bind_cannot_mint_receipt() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_nonfresh_tmpfs_bind_cannot_mint_receipt"
        )) {
            return;
        }
        fresh(|path, _receipt| {
            let alias = path.parent().unwrap().join("inherited");
            bind_alias(path, &alias);
            let current = observe(&alias);
            assert_eq!(
                unsafe { libc::access(name(&alias).as_ptr(), libc::F_OK) },
                0
            );
            assert_eq!(current.target.device, observe(path).target.device);
            let unarmed = Mount::bind(path, &alias);
            assert!(
                !unarmed.supports_fresh_tmpfs_receipt(),
                "non-fresh tmpfs bind must not be installation eligible"
            );
            assert!(
                unarmed.retain_fresh_tmpfs().is_err(),
                "non-fresh tmpfs cannot mint installation authority"
            );
            let none = InstalledRoots::claim(&[]).unwrap();
            assert_eq!(
                none.validate(alias.as_os_str().as_bytes(), &current),
                Err("outside-logical-set"),
                "filesystem type alone grants nothing"
            );
        });
    }

    #[test]
    fn private_directory_same_inode_bind_has_different_mount_identity() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_same_inode_bind_has_different_mount_identity"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            let alias = path.parent().unwrap().join("alias");
            bind_alias(path, &alias);
            let original = observe(path).target;
            let other = observe(&alias).target;
            assert_eq!(
                (original.device, original.inode),
                (other.device, other.inode)
            );
            assert_ne!(
                original.mount_id, other.mount_id,
                "fixture needs actual distinct mount IDs"
            );
            let alias_fd = resolve(&name(&alias)).unwrap();
            let proof = authority.roots.get(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                proof.validate_fd(alias_fd.as_fd()),
                Err(reverie::syscalls::Errno::ESTALE),
                "same-inode bind must fail the mount identity fence"
            );
            assert_eq!(
                authority.validate(alias.as_os_str().as_bytes(), &observe(&alias)),
                Err("outside-logical-set")
            );
        });
    }

    #[test]
    fn private_directory_lookalike_and_descendant_are_outside() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_lookalike_and_descendant_are_outside"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            for outside in [
                path.parent().unwrap().join("job1-tmp"),
                path.join("descendant"),
            ] {
                std::fs::create_dir(&outside).unwrap();
                assert_eq!(
                    unsafe { libc::access(name(&outside).as_ptr(), libc::F_OK) },
                    0
                );
                let actual = observe(&outside);
                assert_eq!(
                    authority.validate(outside.as_os_str().as_bytes(), &actual),
                    Err("outside-logical-set"),
                    "lookalike or descendant is not the retained root"
                );
                assert!(!authority.contains(outside.as_os_str().as_bytes()));
            }
        });
    }

    #[test]
    fn private_directory_real_overmount_after_capture_is_refused() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_real_overmount_after_capture_is_refused"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            let before = observe(path);
            replace_mount(path);
            let after = observe(path);
            assert_ne!(before.target.mount_id, after.target.mount_id);
            assert_eq!(unsafe { libc::access(name(path).as_ptr(), libc::F_OK) }, 0);
            assert_eq!(
                authority.validate(path.as_os_str().as_bytes(), &after),
                Err("mount-root-or-metadata-changed"),
                "replacement mount must not reuse old proof"
            );
        });
    }

    #[test]
    fn private_directory_real_metadata_mutation_is_refused() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_real_metadata_mutation_is_refused"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            let before = observe(path);
            let changed = (before.target.mode & 0o7777) ^ 0o100;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(changed)).unwrap();
            let after = observe(path);
            assert_ne!(before.target.mode, after.target.mode);
            assert_eq!(before.target.mount_id, after.target.mount_id);
            assert_eq!(unsafe { libc::access(name(path).as_ptr(), libc::F_OK) }, 0);
            assert_eq!(
                authority.validate(path.as_os_str().as_bytes(), &after),
                Err("mount-root-or-metadata-changed"),
                "changed root permissions invalidate proof"
            );
        });
    }

    #[test]
    fn private_directory_actual_namespace_change_is_refused() {
        if crate::run_in_fresh_process(concat!(
            "private_directory::tests",
            "::private_directory_actual_namespace_change_is_refused"
        )) {
            return;
        }
        fresh(|path, receipt| {
            let authority = install(path, receipt);
            // SAFETY: this is the isolated child, with CAP_SYS_ADMIN in its own user namespace.
            assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNS) }, 0);
            assert_eq!(
                authority.validate(path.as_os_str().as_bytes(), &observe(path)),
                Err("mount-root-or-metadata-changed"),
                "retained fd cannot authorize another namespace"
            );
        });
    }
}
