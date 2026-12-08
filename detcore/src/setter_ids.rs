/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Linux's id checks for a credential setter, which Detcore's fixed virtual
//! root does not pass by its privilege
//! (`syscall_classification::is_credential_identity_noop_syscall`): an id the
//! caller's user namespace does not map is refused. Hermit's container maps
//! one id, 0, so there Linux refuses every other id, as it does in
//! `unshare -Ur`.
//!
//! The rules, from kernel/sys.c and kernel/groups.c (v7.1):
//!
//! - `__sys_setuid`, `__sys_setgid`: an id `make_kuid`/`make_kgid` cannot
//!   map (`uid_valid`/`gid_valid` false), `-1` included, is `EINVAL`, before
//!   any permission check;
//! - `__sys_setreuid`, `__sys_setregid`, `__sys_setresuid`,
//!   `__sys_setresgid`: each id given that the namespace does not map is
//!   `EINVAL`, before any permission check; `-1` keeps the old id and is not
//!   checked;
//! - `__sys_setfsuid`, `__sys_setfsgid` never fail: an id the namespace does
//!   not map returns the old fs-id and commits nothing;
//! - `setgroups`: after its permission check, `EINVAL` for a size above
//!   `NGROUPS_MAX`, then, group by group in order (`groups_from_user`),
//!   `EFAULT` for one it cannot read and `EINVAL` for one the namespace does
//!   not map.
//!
//! The virtual root passes every permission check, `setgroups`' included
//! (`may_setgroups`: `CAP_SETGID`, and the namespace's `setgroups` file
//! saying `allow` over a written gid map). Hermit's container says `deny`,
//! as an unprivileged launcher must to write its gid map, and container
//! runtimes call `setgroups` there: buildah's chroot isolation stopped
//! `podman build` when Detcore applied the file. So in the container a
//! `setgroups` of mapped groups succeeds where Linux gives `EPERM`, and one
//! naming an unmapped group gives `EINVAL`.

use reverie::syscalls::Errno;
use reverie::syscalls::Sysno;

use crate::file_owner::IdMap;

/// `NGROUPS_MAX` (include/uapi/linux/limits.h).
const NGROUPS_MAX: u64 = 65536;

/// What a credential setter's id checks read from the caller's user
/// namespace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetterNamespace {
    /// Its `uid_map`.
    pub uid: IdMap,
    /// Its `gid_map`.
    pub gid: IdMap,
}

/// How Linux answers a credential setter's id checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetterPrecheck {
    /// It passes them, and the virtual root its permission checks: Detcore's
    /// no-op success.
    Proceeds,
    /// It fails with this errno and commits nothing.
    Fails(Errno),
    /// `setfsuid` or `setfsgid` of an id the namespace does not map: it
    /// returns the old fs-id and commits nothing.
    CommitsNothing,
}

/// Linux's answer to credential setter `sysno` with `args` from a caller in
/// `namespace`, as far as its id checks decide it (the module's rules). `group`
/// reads the `setgroups` list's element at an index from the guest, `None`
/// where it cannot (Linux's `EFAULT`); it is asked only as far as Linux
/// reads.
pub(crate) fn setter_precheck(
    sysno: Sysno,
    args: [u64; 6],
    namespace: &SetterNamespace,
    mut group: impl FnMut(u64) -> Option<u32>,
) -> SetterPrecheck {
    let id = |at: usize| args[at] as u32;
    // The ids at `ats`, each but -1, one of which `map` does not map.
    let unmapped = |map: &IdMap, ats: &[usize]| {
        ats.iter()
            .map(|at| id(*at))
            .any(|id| id != u32::MAX && !map.maps_inner(id))
    };
    let einval = match sysno {
        Sysno::setuid => !namespace.uid.maps_inner(id(0)),
        Sysno::setgid => !namespace.gid.maps_inner(id(0)),
        Sysno::setreuid => unmapped(&namespace.uid, &[0, 1]),
        Sysno::setregid => unmapped(&namespace.gid, &[0, 1]),
        Sysno::setresuid => unmapped(&namespace.uid, &[0, 1, 2]),
        Sysno::setresgid => unmapped(&namespace.gid, &[0, 1, 2]),
        Sysno::setfsuid if !namespace.uid.maps_inner(id(0)) => {
            return SetterPrecheck::CommitsNothing;
        }
        Sysno::setfsgid if !namespace.gid.maps_inner(id(0)) => {
            return SetterPrecheck::CommitsNothing;
        }
        Sysno::setgroups => {
            // `gidsetsize` is an int, compared unsigned.
            let size = u64::from(id(0));
            if size > NGROUPS_MAX {
                true
            } else {
                for index in 0..size {
                    match group(index) {
                        None => return SetterPrecheck::Fails(Errno::EFAULT),
                        Some(gid) if !namespace.gid.maps_inner(gid) => {
                            return SetterPrecheck::Fails(Errno::EINVAL);
                        }
                        Some(_) => {}
                    }
                }
                false
            }
        }
        _ => false,
    };
    if einval {
        SetterPrecheck::Fails(Errno::EINVAL)
    } else {
        SetterPrecheck::Proceeds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hermit's container's namespace (and `unshare -Ur`'s): one id, 0,
    /// mapped to the launcher's.
    fn one_id() -> SetterNamespace {
        SetterNamespace {
            uid: IdMap::parse(b"         0     212630          1\n").unwrap(),
            gid: IdMap::parse(b"         0        100          1\n").unwrap(),
        }
    }

    /// The initial namespace: every id but -1.
    fn every_id() -> SetterNamespace {
        let all = IdMap::parse(b"         0          0 4294967295\n").unwrap();
        SetterNamespace {
            uid: all.clone(),
            gid: all,
        }
    }

    const MINUS_ONE: u64 = u32::MAX as u64;

    fn check(namespace: &SetterNamespace, sysno: Sysno, ids: [u64; 3]) -> SetterPrecheck {
        let [a, b, c] = ids;
        setter_precheck(sysno, [a, b, c, 0, 0, 0], namespace, |_| {
            panic!("only setgroups reads its list")
        })
    }

    /// In a namespace that maps one id, 0, a setter naming any other id is
    /// EINVAL, -1 included for setuid and setgid, while -1 keeps the old id
    /// for the re- and res- forms; the fs- forms commit nothing; setgroups
    /// of mapped groups goes on, the virtual root passing its permission
    /// check (`may_setgroups`), and one naming another group is EINVAL.
    #[test]
    fn in_a_one_id_namespace_a_setter_naming_another_id_is_einval() {
        use SetterPrecheck::*;
        let ns = one_id();
        let einval = Fails(Errno::EINVAL);
        assert_eq!(check(&ns, Sysno::setuid, [99, 0, 0]), einval);
        assert_eq!(check(&ns, Sysno::setuid, [MINUS_ONE, 0, 0]), einval);
        assert_eq!(check(&ns, Sysno::setuid, [0, 0, 0]), Proceeds);
        // Only the low 32 bits are the id.
        assert_eq!(check(&ns, Sysno::setuid, [1 << 32, 0, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setgid, [99, 0, 0]), einval);
        assert_eq!(check(&ns, Sysno::setgid, [MINUS_ONE, 0, 0]), einval);
        assert_eq!(check(&ns, Sysno::setgid, [0, 0, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setreuid, [99, MINUS_ONE, 0]), einval);
        assert_eq!(check(&ns, Sysno::setreuid, [MINUS_ONE, 99, 0]), einval);
        assert_eq!(
            check(&ns, Sysno::setreuid, [MINUS_ONE, MINUS_ONE, 0]),
            Proceeds
        );
        assert_eq!(check(&ns, Sysno::setreuid, [0, 0, 99]), Proceeds);
        assert_eq!(check(&ns, Sysno::setregid, [MINUS_ONE, 99, 0]), einval);
        assert_eq!(check(&ns, Sysno::setregid, [0, MINUS_ONE, 0]), Proceeds);
        assert_eq!(
            check(&ns, Sysno::setresuid, [MINUS_ONE, MINUS_ONE, 99]),
            einval
        );
        assert_eq!(check(&ns, Sysno::setresuid, [99, 99, 99]), einval);
        assert_eq!(check(&ns, Sysno::setresuid, [0, MINUS_ONE, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setresgid, [99, 0, 0]), einval);
        assert_eq!(
            check(&ns, Sysno::setresgid, [MINUS_ONE, MINUS_ONE, MINUS_ONE]),
            Proceeds
        );
        assert_eq!(check(&ns, Sysno::setfsuid, [99, 0, 0]), CommitsNothing);
        assert_eq!(
            check(&ns, Sysno::setfsuid, [MINUS_ONE, 0, 0]),
            CommitsNothing
        );
        assert_eq!(check(&ns, Sysno::setfsuid, [0, 0, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setfsgid, [99, 0, 0]), CommitsNothing);
        assert_eq!(check(&ns, Sysno::setfsgid, [0, 0, 0]), Proceeds);
        let setgroups = |list: &[u32]| {
            setter_precheck(
                Sysno::setgroups,
                [list.len() as u64, 0, 0, 0, 0, 0],
                &ns,
                |index| list.get(index as usize).copied(),
            )
        };
        assert_eq!(setgroups(&[]), Proceeds);
        assert_eq!(setgroups(&[0]), Proceeds);
        assert_eq!(setgroups(&[0, 99]), einval);
    }

    /// Where the namespace maps every id, nothing but -1 is refused, and
    /// setgroups checks its size, then each group in order: EFAULT at the
    /// first it cannot read, EINVAL at the first unmapped, reading no
    /// further.
    #[test]
    fn where_every_id_is_mapped_only_minus_one_and_bad_lists_are_refused() {
        use SetterPrecheck::*;
        let ns = every_id();
        assert_eq!(check(&ns, Sysno::setuid, [1000, 0, 0]), Proceeds);
        assert_eq!(
            check(&ns, Sysno::setuid, [MINUS_ONE, 0, 0]),
            Fails(Errno::EINVAL)
        );
        assert_eq!(check(&ns, Sysno::setresgid, [1000, 1000, 1000]), Proceeds);
        assert_eq!(check(&ns, Sysno::setfsuid, [1000, 0, 0]), Proceeds);
        assert_eq!(
            check(&ns, Sysno::setfsuid, [MINUS_ONE, 0, 0]),
            CommitsNothing
        );
        let setgroups = |size: u64, list: &[Option<u32>]| {
            let mut read = Vec::new();
            let answer = setter_precheck(Sysno::setgroups, [size, 0, 0, 0, 0, 0], &ns, |index| {
                read.push(index);
                list[index as usize]
            });
            (answer, read)
        };
        assert_eq!(setgroups(0, &[]), (Proceeds, vec![]));
        assert_eq!(setgroups(2, &[Some(0), Some(1000)]), (Proceeds, vec![0, 1]));
        assert_eq!(
            setgroups(3, &[Some(0), Some(u32::MAX), None]),
            (Fails(Errno::EINVAL), vec![0, 1])
        );
        assert_eq!(
            setgroups(3, &[Some(0), None, Some(u32::MAX)]),
            (Fails(Errno::EFAULT), vec![0, 1])
        );
        assert_eq!(
            setgroups(NGROUPS_MAX + 1, &[]),
            (Fails(Errno::EINVAL), vec![])
        );
        // A negative size is a huge unsigned one.
        assert_eq!(setgroups(MINUS_ONE, &[]), (Fails(Errno::EINVAL), vec![]));
    }

    /// A namespace a guest made that maps several ids (rr's unshare test maps
    /// uid 7): a mapped id goes on, an unmapped one is refused.
    #[test]
    fn a_namespace_mapping_a_range_refuses_only_ids_outside_it() {
        use SetterPrecheck::*;
        let ns = SetterNamespace {
            uid: IdMap::parse(b"7 0 1\n100 1 10\n").unwrap(),
            gid: IdMap::parse(b"8 0 1\n").unwrap(),
        };
        assert_eq!(check(&ns, Sysno::setuid, [7, 0, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setuid, [109, 0, 0]), Proceeds);
        assert_eq!(check(&ns, Sysno::setuid, [110, 0, 0]), Fails(Errno::EINVAL));
        assert_eq!(check(&ns, Sysno::setuid, [0, 0, 0]), Fails(Errno::EINVAL));
        assert_eq!(check(&ns, Sysno::setgid, [8, 0, 0]), Proceeds);
        assert_eq!(
            setter_precheck(Sysno::setgroups, [1, 0, 0, 0, 0, 0], &ns, |_| Some(9)),
            Fails(Errno::EINVAL)
        );
    }
}
