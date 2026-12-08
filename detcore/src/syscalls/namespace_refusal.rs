/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Named refusals for the namespace and mount operations Detcore does not
//! model yet.
//!
//! Until now `mount`, `umount2`, `pivot_root`, `setns` and a
//! namespace-creating `unshare` were answered with a
//! bare `EPERM` and nothing told the user what had been refused (the
//! 2026-12-04 isolation report, rows 1-5 and 11, stage S0; the 2026-11-19
//! guest-mounts design, step M1). `docs/ARCHITECTURE.md` principle 6 says an
//! unsupported feature is a loud, named refusal: the run stops with a message
//! naming it, and with `--allow-unsupported-syscalls` the same message is
//! printed and the guest receives the errno instead. This module names the
//! call, its decoded flags and its path operands, and routes the refusal
//! through Detcore's one refusal policy
//! ([`Detcore::refuse_unserviceable_operation_because`]).
//!
//! The new mount API (`fsopen`, `fsconfig`, `fsmount`, `fspick`,
//! `move_mount`, `open_tree`, `open_tree_attr`, `mount_setattr`) answers
//! `ENOSYS` instead, what a kernel without that API returns, so that
//! util-linux and crun fall back to `mount(2)`, where the refusal is named
//! (design step M1).
//!
//! Everything here is a function of the guest's own arguments, so the text is
//! identical across `--verify` runs and record/replay.

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::CStrPtr;
use reverie::syscalls::Errno;
use reverie::syscalls::FromToRaw;
use reverie::syscalls::ReadAddr;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;

/// The longest operand string a refusal message quotes; longer operands are
/// cut and marked, so a guest cannot make the message unbounded.
const MAX_QUOTED_OPERAND: usize = 256;

/// `mount(2)` flag names, in bit order (`include/uapi/linux/mount.h`).
const MOUNT_FLAGS: &[(u64, &str)] = &[
    (1, "MS_RDONLY"),
    (2, "MS_NOSUID"),
    (4, "MS_NODEV"),
    (8, "MS_NOEXEC"),
    (16, "MS_SYNCHRONOUS"),
    (32, "MS_REMOUNT"),
    (64, "MS_MANDLOCK"),
    (128, "MS_DIRSYNC"),
    (256, "MS_NOSYMFOLLOW"),
    (1024, "MS_NOATIME"),
    (2048, "MS_NODIRATIME"),
    (4096, "MS_BIND"),
    (8192, "MS_MOVE"),
    (16384, "MS_REC"),
    (32768, "MS_SILENT"),
    (1 << 16, "MS_POSIXACL"),
    (1 << 17, "MS_UNBINDABLE"),
    (1 << 18, "MS_PRIVATE"),
    (1 << 19, "MS_SLAVE"),
    (1 << 20, "MS_SHARED"),
    (1 << 21, "MS_RELATIME"),
    (1 << 22, "MS_KERNMOUNT"),
    (1 << 23, "MS_I_VERSION"),
    (1 << 24, "MS_STRICTATIME"),
    (1 << 25, "MS_LAZYTIME"),
];

/// The magic number old programs put in the high 16 bits of `mount(2)`'s
/// flags; Linux discards it (`MS_MGC_MSK`, fs/namespace.c `path_mount`).
const MS_MGC_VAL: u64 = 0xC0ED_0000;
const MS_MGC_MSK: u64 = 0xFFFF_0000;

/// `umount2(2)` flag names.
const UMOUNT_FLAGS: &[(u64, &str)] = &[
    (1, "MNT_FORCE"),
    (2, "MNT_DETACH"),
    (4, "MNT_EXPIRE"),
    (8, "UMOUNT_NOFOLLOW"),
];

/// The `unshare(2)` and `setns(2)` flag names (`include/uapi/linux/sched.h`).
const CLONE_FLAGS: &[(u64, &str)] = &[
    (0x0000_0080, "CLONE_NEWTIME"),
    (0x0000_0100, "CLONE_VM"),
    (0x0000_0200, "CLONE_FS"),
    (0x0000_0400, "CLONE_FILES"),
    (0x0000_0800, "CLONE_SIGHAND"),
    (0x0001_0000, "CLONE_THREAD"),
    (0x0002_0000, "CLONE_NEWNS"),
    (0x0004_0000, "CLONE_SYSVSEM"),
    (0x0200_0000, "CLONE_NEWCGROUP"),
    (0x0400_0000, "CLONE_NEWUTS"),
    (0x0800_0000, "CLONE_NEWIPC"),
    (0x1000_0000, "CLONE_NEWUSER"),
    (0x2000_0000, "CLONE_NEWPID"),
    (0x4000_0000, "CLONE_NEWNET"),
];

/// `flags` as `NAME|NAME|0xrest`, or `0` for none.
fn flag_names(flags: u64, table: &[(u64, &str)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut rest = flags;
    for &(bit, name) in table {
        if flags & bit != 0 {
            parts.push(name.to_string());
            rest &= !bit;
        }
    }
    if rest != 0 {
        parts.push(format!("{rest:#x}"));
    }
    if parts.is_empty() {
        "0".to_string()
    } else {
        parts.join("|")
    }
}

/// `mount(2)`'s flags, decoded; a magic number in the high bits is shown
/// as Linux treats it, discarded and noted.
pub(crate) fn mount_flag_names(flags: u64) -> String {
    if flags & MS_MGC_MSK == MS_MGC_VAL {
        format!(
            "MS_MGC_VAL|{}",
            flag_names(flags & !MS_MGC_MSK, MOUNT_FLAGS)
        )
    } else {
        flag_names(flags, MOUNT_FLAGS)
    }
}

/// `umount2(2)`'s flags, decoded.
pub(crate) fn umount_flag_names(flags: u64) -> String {
    flag_names(flags, UMOUNT_FLAGS)
}

/// `unshare(2)`/`setns(2)` flags, decoded.
pub(crate) fn clone_flag_names(flags: u64) -> String {
    flag_names(flags, CLONE_FLAGS)
}

/// One string operand as the message quotes it: `NULL`, the bytes with
/// non-printable bytes escaped (cut at [`MAX_QUOTED_OPERAND`]), or the
/// reason the bytes could not be read.
pub(crate) fn quote_operand(operand: Option<Result<Vec<u8>, Errno>>) -> String {
    match operand {
        None => "NULL".to_string(),
        Some(Err(errno)) => format!("<unreadable: {errno}>"),
        Some(Ok(bytes)) => {
            let cut = bytes.len() > MAX_QUOTED_OPERAND;
            let shown = &bytes[..bytes.len().min(MAX_QUOTED_OPERAND)];
            let mut quoted = String::with_capacity(shown.len() + 2);
            quoted.push('"');
            quoted.extend(
                shown
                    .iter()
                    .flat_map(|b| std::ascii::escape_default(*b))
                    .map(char::from),
            );
            quoted.push('"');
            if cut {
                quoted.push_str("...");
            }
            quoted
        }
    }
}

/// Whether `sysno` is one of the namespace and mount operations whose
/// refusal this module names. `unshare` is named only when it asks for a
/// namespace (`unshare_answer` answers its other shapes).
pub(crate) fn is_named_namespace_refusal(sysno: Sysno) -> bool {
    matches!(
        sysno,
        Sysno::mount | Sysno::umount2 | Sysno::pivot_root | Sysno::setns
    )
}

/// Whether `sysno` belongs to the new mount API, which answers `ENOSYS`.
pub(crate) fn is_new_mount_api(sysno: Sysno) -> bool {
    matches!(
        sysno,
        Sysno::fsopen
            | Sysno::fsconfig
            | Sysno::fsmount
            | Sysno::fspick
            | Sysno::move_mount
            | Sysno::open_tree
            | Sysno::open_tree_attr
            | Sysno::mount_setattr
    )
}

/// The refused call as the message names it. `string(raw)` reads the
/// NUL-terminated guest string at `raw`, `None` for a null pointer.
pub(crate) fn describe_call(
    sysno: Sysno,
    args: [u64; 6],
    string: &mut dyn FnMut(u64) -> Option<Result<Vec<u8>, Errno>>,
) -> String {
    match sysno {
        Sysno::mount => {
            let source = quote_operand(string(args[0]));
            let target = quote_operand(string(args[1]));
            let fstype = quote_operand(string(args[2]));
            let data = if args[4] == 0 { "NULL" } else { "<data>" };
            format!(
                "mount(source={source}, target={target}, fstype={fstype}, flags={}, data={data})",
                mount_flag_names(args[3])
            )
        }
        Sysno::umount2 => format!(
            "umount2(target={}, flags={})",
            quote_operand(string(args[0])),
            umount_flag_names(args[1])
        ),
        Sysno::pivot_root => format!(
            "pivot_root(new_root={}, put_old={})",
            quote_operand(string(args[0])),
            quote_operand(string(args[1]))
        ),
        Sysno::unshare => format!("unshare(flags={})", clone_flag_names(args[0])),
        Sysno::setns => format!(
            "setns(fd={}, nstype={})",
            args[0] as i32,
            clone_flag_names(args[1])
        ),
        Sysno::sethostname | Sysno::setdomainname => {
            format!("{sysno}(name=<{} bytes>)", args[1])
        }
        other => format!("{other}"),
    }
}

/// The kind of operation, for the refusal's reason.
fn operation_kind(sysno: Sysno) -> &'static str {
    match sysno {
        Sysno::mount | Sysno::umount2 => "mount operation",
        Sysno::pivot_root => "root change",
        Sysno::unshare | Sysno::setns | Sysno::clone | Sysno::clone3 => "namespace operation",
        Sysno::sethostname | Sysno::setdomainname => "UTS-name change",
        _ => "operation",
    }
}

/// The full reason a refusal reports.
pub(crate) fn refusal_reason(sysno: Sysno, described: &str) -> String {
    format!(
        "{described}: Hermit does not model this {} yet (named refusal; with \
         --allow-unsupported-syscalls the guest receives EPERM)",
        operation_kind(sysno)
    )
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Refuse, by name, a `clone` or `clone3` (`sysno`) that makes the
    /// namespaces `flags` where Detcore does not model a guest's namespaces
    /// (outside hermit-cli's container): the run stops with the reason under
    /// the default fail-closed policy; with `--allow-unsupported-syscalls`
    /// the reason is logged and the guest receives `EPERM`, as an unprivileged
    /// caller would. No task is created.
    pub(crate) async fn refuse_namespace_clone<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        flags: u64,
    ) -> Result<i64, Error> {
        let described = format!("{sysno}(flags={})", clone_flag_names(flags));
        let reason = refusal_reason(sysno, &described);
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
            .await
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-pidns): nested PID children on a
    // backend that does not report namespace pids.
    /// Refuse, by name, a `clone`, `clone3`, `fork` or `vfork` (`sysno`, with
    /// `flags`) that would make a child below the container's PID namespace on
    /// a backend that does not report a task's pid in each PID namespace
    /// (`Guest::namespace_pids`), without which Detcore cannot record the
    /// child's pids (`tool_global::reported_child_nspid`): the run stops with
    /// the reason under the default fail-closed policy; with
    /// `--allow-unsupported-syscalls` the reason is logged and the guest
    /// receives `EPERM`. No task is created.
    pub(crate) async fn refuse_unreported_nested_pid_child<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        flags: u64,
    ) -> Result<i64, Error> {
        let reason = format!(
            "{sysno}(flags={}) would make a child below the container's PID namespace, and this \
             backend does not report a task's pid in each PID namespace (Guest::namespace_pids), \
             which recording the child's pids needs (named refusal; with \
             --allow-unsupported-syscalls the guest receives EPERM)",
            clone_flag_names(flags)
        );
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
            .await
    }

    /// Refuse `call`, a namespace or mount operation Detcore does not model,
    /// by name: the run stops with the reason under the default fail-closed
    /// policy; with `--allow-unsupported-syscalls` the reason is logged and
    /// the guest receives `EPERM`, the errno Linux gives a caller without the
    /// privilege. Never forwarded to the host.
    pub(crate) async fn refuse_namespace_operation<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let sysno = call.number();
        let (_, raw) = call.into_parts();
        let args = [
            raw.arg0 as u64,
            raw.arg1 as u64,
            raw.arg2 as u64,
            raw.arg3 as u64,
            raw.arg4 as u64,
            raw.arg5 as u64,
        ];
        let described = {
            let memory = guest.memory();
            let mut string = |address: u64| -> Option<Result<Vec<u8>, Errno>> {
                Option::<CStrPtr>::from_raw(address as usize)
                    .map(|pointer| pointer.read(&memory).map(|s| s.into_bytes()))
            };
            describe_call(sysno, args, &mut string)
        };
        let reason = refusal_reason(sysno, &described);
        // Say what was refused under either policy, as the backend-refusal
        // path does (`report_backend_refusal`): fail-closed prints
        // "hermit: <reason>" before the run stops; the compatibility opt-out
        // logs it and returns the errno (docs/ARCHITECTURE.md principle 6).
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_strings(_: u64) -> Option<Result<Vec<u8>, Errno>> {
        None
    }

    #[test]
    fn mount_flags_are_named_in_bit_order() {
        assert_eq!(mount_flag_names(0), "0");
        assert_eq!(
            mount_flag_names(libc::MS_REC | libc::MS_PRIVATE),
            "MS_REC|MS_PRIVATE"
        );
        assert_eq!(
            mount_flag_names(libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY),
            "MS_RDONLY|MS_REMOUNT|MS_BIND"
        );
        // An unknown bit is shown, not dropped.
        assert_eq!(mount_flag_names(1 << 30), "0x40000000");
        // The old magic number is discarded as Linux discards it.
        assert_eq!(
            mount_flag_names(MS_MGC_VAL | libc::MS_RDONLY),
            "MS_MGC_VAL|MS_RDONLY"
        );
    }

    #[test]
    fn umount_and_clone_flags_are_named() {
        assert_eq!(umount_flag_names(libc::MNT_DETACH as u64), "MNT_DETACH");
        assert_eq!(
            clone_flag_names((libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_NEWPID) as u64),
            "CLONE_NEWNS|CLONE_NEWUTS|CLONE_NEWPID"
        );
        assert_eq!(clone_flag_names(0), "0");
    }

    #[test]
    fn mount_is_described_with_its_operands() {
        let mut strings = |address: u64| -> Option<Result<Vec<u8>, Errno>> {
            match address {
                0 => None,
                1 => Some(Ok(b"none".to_vec())),
                2 => Some(Ok(b"/mnt".to_vec())),
                3 => Some(Ok(b"tmpfs".to_vec())),
                _ => Some(Err(Errno::EFAULT)),
            }
        };
        assert_eq!(
            describe_call(
                Sysno::mount,
                [1, 2, 3, libc::MS_NOSUID | libc::MS_NODEV, 0, 0],
                &mut strings
            ),
            "mount(source=\"none\", target=\"/mnt\", fstype=\"tmpfs\", flags=MS_NOSUID|MS_NODEV, data=NULL)"
        );
        assert_eq!(
            describe_call(
                Sysno::umount2,
                [9, libc::MNT_DETACH as u64, 0, 0, 0, 0],
                &mut strings
            ),
            "umount2(target=<unreadable: -14 EFAULT (Bad address)>, flags=MNT_DETACH)"
        );
    }

    #[test]
    fn operands_are_escaped_and_bounded() {
        assert_eq!(quote_operand(Some(Ok(b"a\nb".to_vec()))), "\"a\\nb\"");
        let long = vec![b'x'; MAX_QUOTED_OPERAND + 10];
        let quoted = quote_operand(Some(Ok(long)));
        assert!(quoted.ends_with("\"..."));
        assert_eq!(quoted.len(), MAX_QUOTED_OPERAND + 5);
    }

    #[test]
    fn reasons_name_the_call_and_the_opt_out() {
        let described = describe_call(
            Sysno::unshare,
            [libc::CLONE_NEWNS as u64, 0, 0, 0, 0, 0],
            &mut no_strings,
        );
        let reason = refusal_reason(Sysno::unshare, &described);
        assert!(reason.starts_with("unshare(flags=CLONE_NEWNS): Hermit does not model"));
        assert!(reason.contains("--allow-unsupported-syscalls"));
        assert!(reason.contains("EPERM"));
    }

    #[test]
    fn the_new_mount_api_is_separate_from_the_named_set() {
        for sysno in [
            Sysno::fsopen,
            Sysno::move_mount,
            Sysno::open_tree,
            Sysno::mount_setattr,
        ] {
            assert!(is_new_mount_api(sysno));
            assert!(!is_named_namespace_refusal(sysno));
        }
        for sysno in [
            Sysno::mount,
            Sysno::umount2,
            Sysno::pivot_root,
            Sysno::setns,
        ] {
            assert!(is_named_namespace_refusal(sysno));
            assert!(!is_new_mount_api(sysno));
        }
    }
}
