/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Pure probe-walk core for guest descriptor-link resolution (fdlink
//! design v4 §4–§5, v4.1 §2, v4.2 §3–§4). Decision-only: it never
//! touches a guest, a descriptor table, or the host filesystem.
//! Diff2 wires the probe to injected `readlinkat` calls and the
//! anchor opener to injected `openat(O_PATH)` calls; Diff1 ships
//! only this core and its graph tests.
//!
//! The walk is strictly left-to-right: the first unprobeable prefix
//! wins, so a missing name before later links answers `ENOENT` and
//! the 41st followed link before a later missing name answers
//! `ELOOP`. Charge is stepwise: each followed link adds one when it
//! is encountered, the descriptor (magic) link included; an
//! unfollowed final link adds zero (v4 §4, P8).
//!
//! Descriptor re-entry is decided by typed identity, never by
//! spelling: the core never parses a `proc/.../fd/<n>` name. A probe
//! answers [`ProbeOutcome::DescriptorLink`] with the descriptor's
//! typed identity (number, selector kind, owning task) taken from
//! Detcore's model/object facts, and the core re-enters only when
//! that owner is the walk's own task ([`WalkRequest::own`]). A
//! spelling with no such identity answer is an ordinary path.

use std::collections::VecDeque;

use reverie::syscalls::Errno;

/// Linux `MAXSYMLINKS` (`include/linux/namei.h`, v6.17).
pub(crate) const MAX_LINKS: u32 = 40;

/// `PATH_MAX` including its NUL (`include/uapi/linux/limits.h`).
pub(crate) const PATH_MAX_BYTES: usize = libc::PATH_MAX as usize;

/// The task a walk runs for: descriptor re-entry compares a probed
/// descriptor's owner against this, by pid and (for `task/<tid>`
/// spellings) by tid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnTask {
    pub(crate) pid: i32,
    pub(crate) tid: i32,
}

/// Where a walk stands: the object its remaining components are
/// looked up below. Mirrors v4 §5 `Anchor` (`SysfsDir` removed),
/// plus `Cwd` for walks relative to `AT_FDCWD`, which Diff2 stages
/// against the guest's current directory, not a descriptor number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WalkAnchor {
    GuestRoot,
    DirFd(i32),
    /// At a guest task directory: `tid: None` is `/proc/<pid>`
    /// itself, `Some(t)` is `/proc/<pid>/task/<t>`. The two are
    /// different directories (H6): `/proc/<pid>/task/<pid>` exists
    /// for the main thread and its `..` is `/proc/<pid>/task`, not
    /// `/proc`, so `tid == pid` must never encode the former.
    ProcTask {
        pid: i32,
        tid: Option<i32>,
    },
    OPathDir(u32),
    Cwd,
}

/// How a descriptor link was spelled, as a typed selector kind.
/// The charge is a function of this kind, not of name bytes:
/// `/dev/fd` costs 2 (`/dev/fd` itself plus `self`), `/proc/self`
/// and `/proc/thread-self` cost 1, a numbered task costs 0 (v3
/// §2.4 route-actual terms); the magic link itself adds 1 more.
/// Convention: this charge counts exactly the selector
/// links on the actual route to the descriptor that were not
/// already charged as `Link`/`OpenPath` outcomes in the same
/// walk; a probe that already charged a traversed selector as a
/// link outcome must report a selector kind that does not charge
/// it again (and vice versa).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DescriptorSelector {
    DevFd,
    ProcSelf,
    ProcThreadSelf,
    NumberedTask,
    Nested,
}

impl DescriptorSelector {
    fn charge(self) -> u32 {
        match self {
            DescriptorSelector::DevFd => 2,
            DescriptorSelector::ProcSelf | DescriptorSelector::ProcThreadSelf => 1,
            DescriptorSelector::NumberedTask | DescriptorSelector::Nested => 0,
        }
    }
}

/// Typed identity of a descriptor link, supplied by the probe from
/// model/object facts (CR4: bytes select candidates only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DescriptorIdentity {
    pub(crate) fd: i32,
    pub(crate) selector: DescriptorSelector,
    pub(crate) owner_pid: i32,
    /// `Some(tid)` for a `task/<tid>` spelling, `None` otherwise.
    pub(crate) owner_tid: Option<i32>,
}

/// The role of the operand being walked (v4 §4). Only `Lookup`
/// follows a final link for charge; create/remove/rename finals
/// never do, trailing slash included (v4.2 K2). `RenameSource`
/// never follows (Linux `do_renameat2` answers `ENOTDIR` for a
/// non-directory source with a trailing slash and never follows
/// the source's final link). `SymlinkTarget` is not a path lookup
/// at all: the target bytes are stored, never walked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperandRole {
    Lookup,
    CreateFinal,
    RemoveFinal,
    RenameDest,
    RenameSource,
    SymlinkTarget,
}

/// Cursor state (v4 §5). `prefix` may hold leading `..` components
/// that could not be popped at the anchor: they are staged verbatim
/// in the remainder, never dropped (a `DirFd(7)` walk of `../stat`
/// ends at fd 7's sibling, not its child). `below_descriptor` is a
/// function of the current anchor: an absolute splice back to the
/// guest root clears it, so a later probe stop is E4, not E5.
#[derive(Clone, Debug)]
pub(crate) struct WalkCursor {
    pub(crate) anchor: WalkAnchor,
    pub(crate) prefix: Vec<Vec<u8>>,
    pub(crate) rest: VecDeque<Vec<u8>>,
    pub(crate) charge: u32,
    pub(crate) reentered: bool,
    pub(crate) below_descriptor: bool,
    pub(crate) must_be_directory: bool,
    /// The final component is a verbatim `.`/`..` (H1): it is
    /// staged as spelled, never probed, climbed, or charged.
    pub(crate) has_verbatim_final: bool,
}

/// One probe answer for the component at the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    NotLink,
    Link(Vec<u8>),
    /// The component is a guest descriptor (magic) link. Produced
    /// by the model probe under this contract: the number was a
    /// plain decimal (`decimal_fd` rule; leading zeros, a closed
    /// descriptor, or a malformed name answer `Err(ENOENT)`, never
    /// this variant with a leniently parsed number), and the
    /// identity comes from the descriptor model, not the spelling.
    DescriptorLink(DescriptorIdentity),
    /// The component is a magic link (e.g. `cwd`/`root`/`exe`)
    /// that must be anchored by opening it, not by splicing its
    /// target text. The core obtains the anchor through
    /// [`Probe::open_path_at`].
    OpenPath,
    /// The probe itself failed; the walk stops here. Only `EINVAL`
    /// from `do_readlinkat` means "not a link" and is mapped to
    /// [`ProbeOutcome::NotLink`] by the probe, never by this core.
    Err(Errno),
}

/// Injectable probe. Contract (CR3/C5, auditable at Diff2 review):
/// at most one probe per visited component from this core, and an
/// implementation gets at most one re-read per `probe()` call; a
/// second-read failure maps to `Err` with a non-`EINVAL` errno
/// (a stop), never to `NotLink`. Implementations must leave no
/// guest-visible state behind (v4.1 CR2); this core cannot observe
/// violations.
pub(crate) trait Probe {
    fn probe(
        &mut self,
        anchor: &WalkAnchor,
        prefix: &[Vec<u8>],
        name: &[u8],
        is_final: bool,
    ) -> ProbeOutcome;

    /// Open the component at the cursor `O_PATH`-style and return
    /// the anchor it names (v4 §2.1: cwd/root/exe and helper
    /// anchors are opened, never spliced textually, so a deleted
    /// or renamed target cannot diverge). An error (e.g. a deleted
    /// cwd) stops the walk at this component.
    fn open_path_at(
        &mut self,
        anchor: &WalkAnchor,
        prefix: &[Vec<u8>],
        name: &[u8],
    ) -> Result<WalkAnchor, Errno>;
}

/// Everything the walk needs for one operand.
#[derive(Clone, Debug)]
pub(crate) struct WalkRequest {
    pub(crate) anchor: WalkAnchor,
    pub(crate) components: Vec<Vec<u8>>,
    pub(crate) follows_final: bool,
    pub(crate) role: OperandRole,
    pub(crate) initial_charge: u32,
    pub(crate) spelling_len: usize,
    /// The task whose descriptors may be re-entered (G3).
    pub(crate) own: OwnTask,
    /// The spelling demands a directory (it ends in `/` or `/.`).
    /// Carried into every end state and re-appended as a trailing
    /// `/` on the staged remainder/path, so the staged call itself
    /// answers `ENOTDIR`/`EISDIR` per `fs/namei.c` instead of the
    /// core guessing the final object's type.
    pub(crate) must_be_directory: bool,
    /// H1/J3: a final `.` or `..` kept verbatim for every walked
    /// role (see [`split_for_walk`]). Linux answers create,
    /// remove and rename finals from the final component's type
    /// (`fs/namei.c` `do_rmdir` `LAST_DOT` → `EINVAL`,
    /// `do_renameat2` non-`LAST_NORM` → `EBUSY`), and the open
    /// family answers a final `.` below a non-directory with
    /// `ENOTDIR` (`creat(file/.)`), so resolving it away would
    /// stage a destructive or wrongly-succeeding call at the
    /// parent; the verbatim remainder lets the staged call
    /// answer for itself.
    pub(crate) verbatim_final: Option<Vec<u8>>,
}

/// Whether a spelling demands a directory: it ends in `/` or `/.`
/// (or is `/` itself). Diff2 computes `must_be_directory` with this.
pub(crate) fn spelling_must_be_directory(spelling: &[u8]) -> bool {
    spelling == b"/" || spelling.ends_with(b"/") || spelling.ends_with(b"/.")
}

/// J1: why an [`WalkEnd::E3`] remainder has its shape. The three
/// collapsed spellings all render as `.` (or end in `/.`) today,
/// and Diff2 stages each differently, so the source is typed
/// here instead of inferred from bytes.
/// End: Diff2 staging consumes this type (stage-on-descriptor
/// via `AT_EMPTY_PATH`/provider `Exact`, the two literals staged
/// verbatim); removing it requires that consumer to land first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum E3Source {
    /// An ordinary non-empty remainder staged below the
    /// descriptor (`name`, `sub/file`, ...).
    StagedRemainder,
    /// No trailing demand: the walk ended on the descriptor
    /// itself (a followed final descriptor link). Diff2 stages
    /// on the descriptor, never as a literal `.` lookup.
    StageOnDescriptor,
    /// A trailing-slash/`/.` demand ended on the descriptor
    /// itself: Diff2 stages the literal directory demand so the
    /// staged call answers `ENOTDIR` for a non-directory
    /// descriptor instead of succeeding on it.
    TrailingSlashLiteral,
    /// A verbatim final `.`/`..` (J3) ended below the
    /// descriptor: Diff2 stages the component literally so the
    /// staged call answers `EINVAL`/`EBUSY`/`ENOTDIR` itself.
    FinalDotLiteral,
}

/// Staged end-states (v3 §2.5, v4 §5). No variant carries a
/// sentinel descriptor: a helper is `E7` with its own `u32` id, an
/// oversize root spelling is `SplitNeeded`, a task directory is
/// the Detcore-served `E6`, and a cwd walk is `E8`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WalkEnd {
    E1 {
        fd: i32,
        remainder: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    E2 {
        path: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    E3 {
        fd: i32,
        remainder: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
        /// J1: which of the typed sources produced this end;
        /// Diff2 staging consumes it, never the remainder bytes.
        source: E3Source,
    },
    E4 {
        errno: Errno,
        charge: u32,
    },
    /// A probe stop below a descriptor: the remainder includes the
    /// stopping component and every retained `..` climb.
    E5 {
        anchor: WalkAnchor,
        remainder: Vec<u8>,
        errno: Errno,
        charge: u32,
        must_be_directory: bool,
    },
    /// E6: ends at a guest task directory, served by Detcore from
    /// its model, never staged as an absolute `/proc/...` spelling.
    /// `tid: None` is `/proc/<pid>`, `Some(t)` is
    /// `/proc/<pid>/task/<t>` (H6, as in [`WalkAnchor::ProcTask`]).
    E6 {
        pid: i32,
        tid: Option<i32>,
        remainder: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    /// E7: ends at an `O_PATH` helper anchor. Diff2 translates it
    /// to E1/E2 by closing the helper before staging (v4 §5); the
    /// helper id is a `u32` helper id, never a guest fd.
    E7 {
        helper: u32,
        remainder: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    /// E8: ends relative to the guest cwd (`AT_FDCWD` walks).
    E8 {
        remainder: Vec<u8>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    /// An oversize E2 spelling is never staged (v4 §5): Diff2
    /// opens an intermediate `O_PATH` anchor at this prefix (or
    /// returns the named `fdlink-e2-overflow-helper-live` refusal
    /// for an fd-returning call) instead of receiving a fake fd.
    SplitNeeded {
        prefix: Vec<Vec<u8>>,
        charge: u32,
        final_is_link: bool,
        must_be_directory: bool,
    },
    /// A descriptor link owned by another task: named refusal
    /// `fdlink-other-task-magic-link` (end:
    /// cross-task model design). Never the caller's descriptor.
    RefusedOtherTask {
        pid: i32,
        tid: Option<i32>,
        fd: i32,
        charge: u32,
    },
}

impl WalkEnd {
    pub(crate) fn charge(&self) -> u32 {
        match self {
            WalkEnd::E1 { charge, .. }
            | WalkEnd::E2 { charge, .. }
            | WalkEnd::E3 { charge, .. }
            | WalkEnd::E4 { charge, .. }
            | WalkEnd::E5 { charge, .. }
            | WalkEnd::E6 { charge, .. }
            | WalkEnd::E7 { charge, .. }
            | WalkEnd::E8 { charge, .. }
            | WalkEnd::SplitNeeded { charge, .. }
            | WalkEnd::RefusedOtherTask { charge, .. } => *charge,
        }
    }

    pub(crate) fn must_be_directory(&self) -> bool {
        match self {
            WalkEnd::E1 {
                must_be_directory, ..
            }
            | WalkEnd::E2 {
                must_be_directory, ..
            }
            | WalkEnd::E3 {
                must_be_directory, ..
            }
            | WalkEnd::E5 {
                must_be_directory, ..
            }
            | WalkEnd::E6 {
                must_be_directory, ..
            }
            | WalkEnd::E7 {
                must_be_directory, ..
            }
            | WalkEnd::E8 {
                must_be_directory, ..
            }
            | WalkEnd::SplitNeeded {
                must_be_directory, ..
            } => *must_be_directory,
            WalkEnd::E4 { .. } | WalkEnd::RefusedOtherTask { .. } => false,
        }
    }
}

/// Split a path spelling into components: empty and `.` components
/// name nothing and are dropped, `..` is kept. Bytes are verbatim.
/// A trailing directory demand is not represented here; it is the
/// request's `must_be_directory` input.
pub(crate) fn split_components(path: &[u8]) -> Vec<Vec<u8>> {
    path.split(|byte| *byte == b'/')
        .filter(|component| !component.is_empty() && *component != b".")
        .map(<[u8]>::to_vec)
        .collect()
}

/// Split a spelling for [`walk`], keeping a final `.`/`..`
/// verbatim for every walked role (H1, extended by J3). Returns
/// the walk components (with that final component removed) and
/// the verbatim final component, if any. J3: `Lookup` is included
/// because the open family judges a final `.` itself — a plain
/// resolve-away would stage `creat(file)` where Linux answers
/// `creat(file/.)` with `ENOTDIR`. Only `SymlinkTarget` is
/// excluded: its bytes are stored, never split for a walk (J5).
pub(crate) fn split_for_walk(
    spelling: &[u8],
    role: OperandRole,
) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
    if role == OperandRole::SymlinkTarget {
        return (split_components(spelling), None);
    }
    let last = spelling
        .split(|byte| *byte == b'/')
        .rfind(|component| !component.is_empty());
    match last {
        Some(component) if component == b"." || component == b".." => {
            let verbatim = component.to_vec();
            let mut components = split_components(spelling);
            if verbatim == b".." {
                // `split_components` keeps `..`; the final one is
                // the verbatim component, not a climb to resolve.
                components.pop();
            }
            (components, Some(verbatim))
        }
        _ => (split_components(spelling), None),
    }
}

fn join_relative(components: &[Vec<u8>]) -> Vec<u8> {
    if components.is_empty() {
        return b".".to_vec();
    }
    let mut out = Vec::new();
    for (index, component) in components.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(component);
    }
    out
}

fn with_trailing_dir(mut bytes: Vec<u8>, must_be_directory: bool) -> Vec<u8> {
    // A verbatim final `.`/`..` (H1/J3) is staged exactly as spelled;
    // appending `/` would rewrite the component Linux judges.
    if bytes == b"." || bytes == b".." || bytes.ends_with(b"/.") || bytes.ends_with(b"/..") {
        return bytes;
    }
    if must_be_directory && !bytes.ends_with(b"/") {
        // J1 regression note: a bare `.` is never rewritten to `./`
        // here. That rewrite hid the empty-remainder source from
        // Diff2 staging; the empty cases are typed by
        // [`E3Source`] instead, and a non-empty remainder keeps its
        // literal trailing slash below.
        bytes.push(b'/');
    }
    bytes
}

/// Climb one `..` from the cursor. A normal component pops; an
/// un-poppable climb at a non-root anchor is retained as a leading
/// `..` in the prefix (staged verbatim); at the guest root it is
/// dropped (root's parent is root); at a `ProcTask` anchor it
/// climbs through Detcore's model to `/proc` (or the task dir).
fn climb(cursor: &mut WalkCursor) {
    let pops_normal = matches!(cursor.prefix.last(), Some(last) if last != b"..");
    match &cursor.anchor {
        WalkAnchor::GuestRoot => {
            if pops_normal {
                cursor.prefix.pop();
            }
        }
        WalkAnchor::ProcTask { pid, tid } if cursor.prefix.is_empty() => {
            let (pid, tid) = (*pid, *tid);
            cursor.anchor = WalkAnchor::GuestRoot;
            // `/proc/<pid>/..` is `/proc`; `/proc/<pid>/task/<t>/..`
            // is `/proc/<pid>/task` (H6: `None` vs `Some(t)`).
            cursor.prefix = match tid {
                None => vec![b"proc".to_vec()],
                Some(_) => vec![
                    b"proc".to_vec(),
                    pid.to_string().into_bytes(),
                    b"task".to_vec(),
                ],
            };
            cursor.below_descriptor = false;
            cursor.reentered = false;
        }
        _ => {
            if pops_normal {
                cursor.prefix.pop();
            } else {
                cursor.prefix.push(b"..".to_vec());
            }
        }
    }
}

/// J5 fallback for a mistakenly-built `SymlinkTarget` walk:
/// stage the operand unchanged (no probes, no charge, no
/// invented errno). Split out of [`walk`] so the shape is
/// plant-testable without tripping the debug assertion.
fn staged_unchanged(request: WalkRequest) -> WalkEnd {
    let mut prefix = request.components;
    if let Some(verbatim) = request.verbatim_final {
        prefix.push(verbatim);
    }
    let cursor = WalkCursor {
        below_descriptor: matches!(
            request.anchor,
            WalkAnchor::DirFd(_) | WalkAnchor::OPathDir(_)
        ),
        anchor: request.anchor,
        prefix,
        rest: VecDeque::new(),
        charge: request.initial_charge,
        reentered: false,
        must_be_directory: request.must_be_directory,
        has_verbatim_final: false,
    };
    finish(cursor, false)
}

// TODO-HUMAN-REVIEW(D133665500)
pub(crate) fn walk<P: Probe>(probe: &mut P, request: WalkRequest) -> WalkEnd {
    // A symlink target is stored bytes, never a walked lookup
    // (H7/J5): Diff2 must never build a walk for a `SymlinkTarget`
    // operand. Debug builds refuse the caller bug loudly; in
    // release the operand is staged unchanged instead of
    // inventing a guest-visible `EINVAL` the kernel never gave.
    if request.role == OperandRole::SymlinkTarget {
        debug_assert!(
            false,
            "walk built for a SymlinkTarget operand; Diff2 stores target bytes, never walks them"
        );
        return staged_unchanged(request);
    }
    if request.spelling_len >= PATH_MAX_BYTES {
        return WalkEnd::E4 {
            errno: Errno::ENAMETOOLONG,
            charge: request.initial_charge,
        };
    }
    let has_verbatim_final = request.verbatim_final.is_some();
    let mut rest: VecDeque<Vec<u8>> = request.components.into_iter().collect();
    if let Some(verbatim) = request.verbatim_final {
        rest.push_back(verbatim);
    }
    let mut cursor = WalkCursor {
        below_descriptor: matches!(
            request.anchor,
            WalkAnchor::DirFd(_) | WalkAnchor::OPathDir(_)
        ),
        anchor: request.anchor,
        prefix: Vec::new(),
        rest,
        charge: request.initial_charge,
        reentered: false,
        must_be_directory: request.must_be_directory,
        has_verbatim_final,
    };
    loop {
        let Some(name) = cursor.rest.pop_front() else {
            return finish(cursor, false);
        };
        let is_final = cursor.rest.is_empty();
        // H1: the verbatim final `.`/`..` is staged as spelled:
        // never probed, climbed, followed, or charged, so the
        // staged call answers `EINVAL`/`EBUSY` for itself.
        if cursor.has_verbatim_final && is_final {
            cursor.prefix.push(name);
            return finish(cursor, false);
        }
        // Create/remove/rename/symlink-target finals never follow in
        // the core (v4.2 K2), whatever the caller's flag says.
        let follow_this =
            !is_final || (request.follows_final && request.role == OperandRole::Lookup);
        match probe.probe(&cursor.anchor, &cursor.prefix, &name, is_final) {
            ProbeOutcome::Err(errno) => {
                return stop(cursor, Some(name), errno);
            }
            ProbeOutcome::NotLink => {
                if name == b".." {
                    climb(&mut cursor);
                } else {
                    cursor.prefix.push(name);
                }
                if is_final {
                    return finish(cursor, false);
                }
            }
            ProbeOutcome::Link(target) => {
                if !follow_this {
                    cursor.prefix.push(name);
                    return finish(cursor, true);
                }
                cursor.charge += 1;
                if cursor.charge > MAX_LINKS {
                    return stop(cursor, Some(name), Errno::ELOOP);
                }
                splice(&mut cursor, &target);
                if cursor.rest.is_empty() {
                    return finish(cursor, false);
                }
            }
            ProbeOutcome::DescriptorLink(identity) => {
                if !follow_this {
                    cursor.prefix.push(name);
                    return finish(cursor, true);
                }
                let own = request.own;
                if identity.owner_pid != own.pid
                    || identity.owner_tid.is_some_and(|tid| tid != own.tid)
                {
                    return WalkEnd::RefusedOtherTask {
                        pid: identity.owner_pid,
                        tid: identity.owner_tid,
                        fd: identity.fd,
                        charge: cursor.charge,
                    };
                }
                cursor.charge += identity.selector.charge() + 1;
                if cursor.charge > MAX_LINKS {
                    return stop(cursor, Some(name), Errno::ELOOP);
                }
                cursor.anchor = WalkAnchor::DirFd(identity.fd);
                cursor.prefix.clear();
                cursor.reentered = true;
                cursor.below_descriptor = true;
                if cursor.rest.is_empty() {
                    return finish(cursor, false);
                }
            }
            ProbeOutcome::OpenPath => {
                if !follow_this {
                    cursor.prefix.push(name);
                    return finish(cursor, true);
                }
                cursor.charge += 1;
                if cursor.charge > MAX_LINKS {
                    return stop(cursor, Some(name), Errno::ELOOP);
                }
                match probe.open_path_at(&cursor.anchor, &cursor.prefix, &name) {
                    Ok(anchor) => {
                        cursor.below_descriptor = !matches!(anchor, WalkAnchor::GuestRoot);
                        cursor.anchor = anchor;
                        cursor.prefix.clear();
                        cursor.reentered = true;
                        if cursor.rest.is_empty() {
                            return finish(cursor, false);
                        }
                    }
                    Err(errno) => {
                        return stop(cursor, Some(name), errno);
                    }
                }
            }
        }
    }
}

/// Splice a followed link's target into the cursor (v3 §2.3): an
/// absolute target re-anchors at the guest root (clearing the
/// below-descriptor fact), a relative target is named from the
/// link's own directory.
fn splice(cursor: &mut WalkCursor, target: &[u8]) {
    let target_components = split_components(target);
    if target.starts_with(b"/") {
        cursor.anchor = WalkAnchor::GuestRoot;
        cursor.prefix.clear();
        cursor.below_descriptor = false;
    }
    let mut rest: VecDeque<Vec<u8>> = target_components.into_iter().collect();
    rest.extend(cursor.rest.drain(..));
    cursor.rest = rest;
}

fn finish(cursor: WalkCursor, final_is_link: bool) -> WalkEnd {
    let charge = cursor.charge;
    let md = cursor.must_be_directory;
    match &cursor.anchor {
        WalkAnchor::GuestRoot => {
            let mut path = vec![b'/'];
            path.extend_from_slice(&join_relative(&cursor.prefix));
            // A verbatim final `.` (H1) stays spelled; only a
            // resolved-away `.` collapses to the root itself.
            if path == b"/." && !cursor.has_verbatim_final {
                path = b"/".to_vec();
            }
            if path.len() >= PATH_MAX_BYTES {
                return WalkEnd::SplitNeeded {
                    prefix: cursor.prefix.clone(),
                    charge,
                    final_is_link,
                    must_be_directory: md,
                };
            }
            WalkEnd::E2 {
                path: with_trailing_dir(path, md),
                charge,
                final_is_link,
                must_be_directory: md,
            }
        }
        WalkAnchor::DirFd(fd) => {
            // J1 (was H7 owed-Diff2 note): an empty E3 remainder
            // has three typed sources, all rendered `.` today.
            // Diff2 consumes `source`, not the bytes: (a) no
            // trailing demand — stage on the descriptor itself
            // (`AT_EMPTY_PATH` or the provider's Exact path),
            // never literally `.`, which answers `ENOTDIR` for a
            // non-directory descriptor where Linux succeeds;
            // (b) trailing-slash demand — stage the literal so a
            // non-directory descriptor answers `ENOTDIR`; (c) a
            // verbatim final `.`/`..` — stage literally so the
            // call answers `EINVAL`/`EBUSY` itself. End: Diff2
            // staging consumes `source`.
            let source = if cursor.has_verbatim_final {
                E3Source::FinalDotLiteral
            } else if cursor.prefix.is_empty() && md {
                E3Source::TrailingSlashLiteral
            } else if cursor.prefix.is_empty() {
                E3Source::StageOnDescriptor
            } else {
                E3Source::StagedRemainder
            };
            let remainder = with_trailing_dir(join_relative(&cursor.prefix), md);
            if cursor.reentered {
                WalkEnd::E3 {
                    fd: *fd,
                    remainder,
                    charge,
                    final_is_link,
                    must_be_directory: md,
                    source,
                }
            } else {
                WalkEnd::E1 {
                    fd: *fd,
                    remainder,
                    charge,
                    final_is_link,
                    must_be_directory: md,
                }
            }
        }
        WalkAnchor::ProcTask { pid, tid } => WalkEnd::E6 {
            pid: *pid,
            tid: *tid,
            remainder: with_trailing_dir(join_relative(&cursor.prefix), md),
            charge,
            final_is_link,
            must_be_directory: md,
        },
        WalkAnchor::OPathDir(helper) => WalkEnd::E7 {
            helper: *helper,
            remainder: with_trailing_dir(join_relative(&cursor.prefix), md),
            charge,
            final_is_link,
            must_be_directory: md,
        },
        WalkAnchor::Cwd => WalkEnd::E8 {
            remainder: with_trailing_dir(join_relative(&cursor.prefix), md),
            charge,
            final_is_link,
            must_be_directory: md,
        },
    }
}

/// Probe-stop end: E5 below a descriptor (remainder includes the
/// stopping component and retained climbs), E4 otherwise (the
/// original operand is staged unchanged). Selection is a function
/// of the current anchor/below-descriptor fact, never a sticky
/// flag from an earlier anchor.
fn stop(cursor: WalkCursor, stopping: Option<Vec<u8>>, errno: Errno) -> WalkEnd {
    let charge = cursor.charge;
    if cursor.below_descriptor && !matches!(cursor.anchor, WalkAnchor::GuestRoot) {
        let mut parts = cursor.prefix.clone();
        if let Some(name) = stopping {
            parts.push(name);
        }
        parts.extend(cursor.rest.iter().cloned());
        WalkEnd::E5 {
            anchor: cursor.anchor.clone(),
            remainder: with_trailing_dir(join_relative(&parts), cursor.must_be_directory),
            errno,
            charge,
            must_be_directory: cursor.must_be_directory,
        }
    } else {
        WalkEnd::E4 { errno, charge }
    }
}

/// Fixture probe backed by an in-memory link graph, keyed by
/// (anchor, prefix, name): the same prefix under a different
/// anchor is a different object. Plain `link`/`error`/`descriptor`
/// builders register under every anchor (`*`); the `_at` builders
/// register under one anchor key from [`GraphProbe::anchor_key`].
#[cfg(test)]
#[derive(Default)]
pub(crate) struct GraphProbe {
    links: std::collections::BTreeMap<(String, String, Vec<u8>), Vec<u8>>,
    errors: std::collections::BTreeMap<(String, String, Vec<u8>), Errno>,
    descriptors: std::collections::BTreeMap<(String, String, Vec<u8>), DescriptorIdentity>,
    open_paths: std::collections::BTreeMap<(String, String, Vec<u8>), Result<WalkAnchor, Errno>>,
    pub(crate) probes: usize,
    pub(crate) open_path_calls: usize,
}

#[cfg(test)]
impl GraphProbe {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn anchor_key(anchor: &WalkAnchor) -> String {
        match anchor {
            WalkAnchor::GuestRoot => "root".to_string(),
            WalkAnchor::DirFd(fd) => format!("dirfd:{fd}"),
            WalkAnchor::ProcTask { pid, tid } => match tid {
                None => format!("proctask:{pid}"),
                Some(tid) => format!("proctask:{pid}:{tid}"),
            },
            WalkAnchor::OPathDir(helper) => format!("opath:{helper}"),
            WalkAnchor::Cwd => "cwd".to_string(),
        }
    }

    fn split_at(at: &str) -> (String, Vec<u8>) {
        let (prefix, name) = at.rsplit_once('/').unwrap_or(("", at));
        (prefix.to_string(), name.as_bytes().to_vec())
    }

    pub(crate) fn link(mut self, at: &str, target: &str) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.links
            .insert(("*".into(), prefix, name), target.as_bytes().to_vec());
        self
    }

    pub(crate) fn link_at(mut self, anchor: &WalkAnchor, at: &str, target: &str) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.links.insert(
            (Self::anchor_key(anchor), prefix, name),
            target.as_bytes().to_vec(),
        );
        self
    }

    pub(crate) fn error(mut self, at: &str, errno: Errno) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.errors.insert(("*".into(), prefix, name), errno);
        self
    }

    pub(crate) fn descriptor(mut self, at: &str, identity: DescriptorIdentity) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.descriptors
            .insert(("*".into(), prefix, name), identity);
        self
    }

    pub(crate) fn descriptor_at(
        mut self,
        anchor: &WalkAnchor,
        at: &str,
        identity: DescriptorIdentity,
    ) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.descriptors
            .insert((Self::anchor_key(anchor), prefix, name), identity);
        self
    }

    pub(crate) fn open_path(mut self, at: &str, anchor: WalkAnchor) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.open_paths
            .insert(("*".into(), prefix, name), Ok(anchor));
        self
    }

    pub(crate) fn open_path_error(mut self, at: &str, errno: Errno) -> Self {
        let (prefix, name) = Self::split_at(at);
        self.open_paths
            .insert(("*".into(), prefix, name), Err(errno));
        self
    }

    fn lookup<'a, V>(
        map: &'a std::collections::BTreeMap<(String, String, Vec<u8>), V>,
        anchor: &WalkAnchor,
        prefix: &[Vec<u8>],
        name: &[u8],
    ) -> Option<&'a V> {
        let prefix_text = prefix
            .iter()
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        map.get(&(Self::anchor_key(anchor), prefix_text.clone(), name.to_vec()))
            .or_else(|| map.get(&("*".to_string(), prefix_text, name.to_vec())))
    }
}

#[cfg(test)]
impl Probe for GraphProbe {
    fn probe(
        &mut self,
        anchor: &WalkAnchor,
        prefix: &[Vec<u8>],
        name: &[u8],
        _is_final: bool,
    ) -> ProbeOutcome {
        self.probes += 1;
        if let Some(errno) = Self::lookup(&self.errors, anchor, prefix, name) {
            return ProbeOutcome::Err(*errno);
        }
        if let Some(identity) = Self::lookup(&self.descriptors, anchor, prefix, name) {
            return ProbeOutcome::DescriptorLink(*identity);
        }
        if Self::lookup(&self.open_paths, anchor, prefix, name).is_some() {
            return ProbeOutcome::OpenPath;
        }
        match Self::lookup(&self.links, anchor, prefix, name) {
            Some(target) => ProbeOutcome::Link(target.clone()),
            None => ProbeOutcome::NotLink,
        }
    }

    fn open_path_at(
        &mut self,
        anchor: &WalkAnchor,
        prefix: &[Vec<u8>],
        name: &[u8],
    ) -> Result<WalkAnchor, Errno> {
        self.open_path_calls += 1;
        match Self::lookup(&self.open_paths, anchor, prefix, name) {
            Some(result) => result.clone(),
            None => Err(Errno::ENOENT),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: OwnTask = OwnTask { pid: 100, tid: 100 };

    fn request(anchor: WalkAnchor, path: &str, follows_final: bool) -> WalkRequest {
        WalkRequest {
            anchor,
            components: split_components(path.as_bytes()),
            follows_final,
            role: OperandRole::Lookup,
            initial_charge: 0,
            spelling_len: path.len(),
            own: OWN,
            must_be_directory: spelling_must_be_directory(path.as_bytes()),
            verbatim_final: None,
        }
    }

    fn request_for_role(
        anchor: WalkAnchor,
        path: &str,
        follows_final: bool,
        role: OperandRole,
    ) -> WalkRequest {
        let (components, verbatim_final) = split_for_walk(path.as_bytes(), role);
        WalkRequest {
            anchor,
            components,
            follows_final,
            role,
            initial_charge: 0,
            spelling_len: path.len(),
            own: OWN,
            must_be_directory: spelling_must_be_directory(path.as_bytes()),
            verbatim_final,
        }
    }

    fn ident(
        fd: i32,
        selector: DescriptorSelector,
        pid: i32,
        tid: Option<i32>,
    ) -> DescriptorIdentity {
        DescriptorIdentity {
            fd,
            selector,
            owner_pid: pid,
            owner_tid: tid,
        }
    }

    /// True P1 shape: a descriptor on `/` plus `bin/../../` xN plus
    /// `bin/`. Model counts: descriptor selector 1 + magic 1, each
    /// `bin` follow 1. x37 ends at charge 40; x38 is the 41st link.
    #[test]
    fn p1_descriptor_on_root_bin_dotdot_boundary() {
        for (reps, want_eloop) in [(37usize, false), (38, true)] {
            let mut probe = GraphProbe::new()
                .descriptor(
                    "proc/self/fd/5",
                    ident(5, DescriptorSelector::ProcSelf, 100, None),
                )
                .link("bin", "/x/y");
            let mut path = String::from("proc/self/fd/5/");
            for _ in 0..reps {
                path.push_str("bin/../../");
            }
            path.push_str("bin/");
            let end = walk(&mut probe, request(WalkAnchor::GuestRoot, &path, true));
            if want_eloop {
                assert_eq!(end.charge(), 41, "{end:?}");
                assert!(
                    matches!(
                        end,
                        WalkEnd::E4 {
                            errno: Errno::ELOOP,
                            ..
                        }
                    ),
                    "{end:?}"
                );
            } else {
                assert_eq!(end.charge(), 40, "{end:?}");
                assert!(matches!(end, WalkEnd::E2 { .. }), "{end:?}");
            }
        }
    }

    /// H4 (restored): a short chain through ordinary links
    /// probes exactly one component per visited name.
    #[test]
    fn p1_short_chain_charges_stepwise() {
        let mut probe = GraphProbe::new().link("a", "b").link("b", "c/file");
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "a", true));
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/c/file".to_vec(),
                charge: 2,
                final_is_link: false,
                must_be_directory: false
            }
        );
        assert_eq!(
            probe.probes, 4,
            "one probe per visited component (a, b, c, file)"
        );
    }

    /// Nested descriptor re-entry (E3): `fd/<n>` below a ProcTask
    /// anchor, identity supplied by the probe, charges the magic.
    #[test]
    fn nested_descriptor_reenters_as_anchor() {
        let mut probe = GraphProbe::new().descriptor_at(
            &WalkAnchor::ProcTask {
                pid: 100,
                tid: None,
            },
            "fd/3",
            ident(3, DescriptorSelector::Nested, 100, Some(100)),
        );
        let end = walk(
            &mut probe,
            request(
                WalkAnchor::ProcTask {
                    pid: 100,
                    tid: None,
                },
                "fd/3/name",
                true,
            ),
        );
        assert_eq!(
            end,
            WalkEnd::E3 {
                fd: 3,
                remainder: b"name".to_vec(),
                charge: 1,
                final_is_link: false,
                must_be_directory: false,
                source: E3Source::StagedRemainder
            }
        );
    }

    /// Foreign pid in a nested ProcTask spelling refuses by name,
    /// never re-entering as the caller's descriptor.
    #[test]
    fn nested_foreign_descriptor_refused() {
        let mut probe = GraphProbe::new().descriptor_at(
            &WalkAnchor::ProcTask {
                pid: 999,
                tid: None,
            },
            "fd/3",
            ident(3, DescriptorSelector::Nested, 999, Some(999)),
        );
        let end = walk(
            &mut probe,
            request(
                WalkAnchor::ProcTask {
                    pid: 999,
                    tid: None,
                },
                "fd/3/name",
                true,
            ),
        );
        assert_eq!(
            end,
            WalkEnd::RefusedOtherTask {
                pid: 999,
                tid: Some(999),
                fd: 3,
                charge: 0
            }
        );
    }

    /// Leading re-entry charges by typed selector kind.
    #[test]
    fn leading_descriptor_selector_charges() {
        for (at, selector, want_charge) in [
            ("proc/self/fd/7", DescriptorSelector::ProcSelf, 2),
            (
                "proc/thread-self/fd/7",
                DescriptorSelector::ProcThreadSelf,
                2,
            ),
            ("dev/fd/7", DescriptorSelector::DevFd, 3),
            ("proc/100/fd/7", DescriptorSelector::NumberedTask, 1),
        ] {
            let mut probe = GraphProbe::new().descriptor(at, ident(7, selector, 100, None));
            let path = format!("{at}/name");
            let end = walk(&mut probe, request(WalkAnchor::GuestRoot, &path, true));
            assert_eq!(
                end,
                WalkEnd::E3 {
                    fd: 7,
                    remainder: b"name".to_vec(),
                    charge: want_charge,
                    final_is_link: false,
                    must_be_directory: false,
                    source: E3Source::StagedRemainder
                },
                "{at}"
            );
        }
    }

    /// A descriptor spelling with no identity answer is an ordinary
    /// path: bytes alone never re-enter (CR4/G7).
    #[test]
    fn spelling_without_identity_does_not_reenter() {
        let mut probe = GraphProbe::new();
        let end = walk(
            &mut probe,
            request(WalkAnchor::GuestRoot, "proc/self/fd/7/name", true),
        );
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/proc/self/fd/7/name".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// Foreign-pid leading spelling refuses, never caller's fd 3.
    #[test]
    fn foreign_pid_leading_descriptor_refused() {
        let mut probe = GraphProbe::new().descriptor(
            "proc/999/fd/3",
            ident(3, DescriptorSelector::NumberedTask, 999, None),
        );
        let end = walk(
            &mut probe,
            request(WalkAnchor::GuestRoot, "proc/999/fd/3/x", true),
        );
        assert_eq!(
            end,
            WalkEnd::RefusedOtherTask {
                pid: 999,
                tid: None,
                fd: 3,
                charge: 0
            }
        );
    }

    /// Malformed (leading-zero) and closed descriptors answer
    /// ENOENT from the model probe at their position, no re-entry.
    #[test]
    fn malformed_and_closed_descriptors_answer_enoent() {
        for at in ["proc/self/fd/07", "proc/self/fd/9"] {
            let mut probe = GraphProbe::new().error(at, Errno::ENOENT);
            let path = format!("{at}/x");
            let end = walk(&mut probe, request(WalkAnchor::GuestRoot, &path, true));
            assert_eq!(
                end,
                WalkEnd::E4 {
                    errno: Errno::ENOENT,
                    charge: 0
                },
                "{at}"
            );
        }
    }

    /// G1: `..` at a non-root DirFd anchor is staged verbatim.
    #[test]
    fn dotdot_at_dirfd_anchor_is_retained() {
        let mut probe = GraphProbe::new();
        let end = walk(&mut probe, request(WalkAnchor::DirFd(7), "../stat", true));
        assert_eq!(
            end,
            WalkEnd::E1 {
                fd: 7,
                remainder: b"../stat".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
        let mut probe = GraphProbe::new();
        let end = walk(&mut probe, request(WalkAnchor::DirFd(7), "../../x", true));
        assert!(
            matches!(end, WalkEnd::E1 { ref remainder, .. } if remainder == b"../../x"),
            "{end:?}"
        );
    }

    /// G1/H6: `..` at a ProcTask anchor climbs through the model:
    /// `/proc/<pid>/..` is `/proc`, while
    /// `/proc/<pid>/task/<t>/..` is `/proc/<pid>/task` (the main
    /// thread's `task/<pid>` included, now representable).
    #[test]
    fn dotdot_at_proctask_climbs_to_proc() {
        let mut probe = GraphProbe::new();
        let end = walk(
            &mut probe,
            request(
                WalkAnchor::ProcTask {
                    pid: 100,
                    tid: None,
                },
                "../stat",
                true,
            ),
        );
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/proc/stat".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
        // H6: the task directory's parent is `task`, not `/proc`.
        let mut probe = GraphProbe::new();
        let end = walk(
            &mut probe,
            request(
                WalkAnchor::ProcTask {
                    pid: 100,
                    tid: Some(100),
                },
                "../stat",
                true,
            ),
        );
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/proc/100/task/stat".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// H1/J3: a final `.`/`..` for every walked role is staged
    /// verbatim so the staged call answers `EINVAL` (`rmdir D/.`)
    /// / `EBUSY` (rename finals) / `ENOTDIR` (open-family
    /// `creat(file/.)`) itself, never resolved away to the parent.
    #[test]
    fn final_dot_dotdot_verbatim_for_non_lookup_roles() {
        for (role, spelling, want) in [
            (OperandRole::RemoveFinal, "D/.", "/D/."),
            (OperandRole::RemoveFinal, "D/x/..", "/D/x/.."),
            (OperandRole::RenameSource, "D/.", "/D/."),
            (OperandRole::RenameSource, "D/x/..", "/D/x/.."),
            (OperandRole::RenameDest, "E/.", "/E/."),
            (OperandRole::CreateFinal, "D/.", "/D/."),
            // J3: Lookup too, incl. the open-family shape.
            (OperandRole::Lookup, "D/.", "/D/."),
            (OperandRole::Lookup, "file/.", "/file/."),
            (OperandRole::Lookup, "D/x/..", "/D/x/.."),
        ] {
            let mut probe = GraphProbe::new();
            let end = walk(
                &mut probe,
                request_for_role(WalkAnchor::GuestRoot, spelling, true, role),
            );
            assert!(
                matches!(end, WalkEnd::E2 { ref path, charge: 0, .. } if path == want.as_bytes()),
                "{role:?} {spelling}: {end:?}"
            );
        }
        // Below a re-entered descriptor the verbatim final rides
        // the E3 remainder (`rmdir /proc/self/fd/3/sub/.` shape),
        // typed FinalDotLiteral (J1).
        let mut probe = GraphProbe::new().descriptor(
            "proc/self/fd/3",
            ident(3, DescriptorSelector::ProcSelf, 100, None),
        );
        let end = walk(
            &mut probe,
            request_for_role(
                WalkAnchor::GuestRoot,
                "proc/self/fd/3/sub/.",
                true,
                OperandRole::RemoveFinal,
            ),
        );
        assert!(
            matches!(end, WalkEnd::E3 { ref remainder, source: E3Source::FinalDotLiteral, .. } if remainder == b"sub/."),
            "{end:?}"
        );
    }

    /// J1: the three typed E3 sources, all rendered around `.`
    /// today, are distinguished for Diff2 staging.
    #[test]
    fn e3_sources_are_typed() {
        // (a) No trailing demand: ended on the descriptor itself.
        let mut probe = GraphProbe::new().descriptor(
            "proc/self/fd/5",
            ident(5, DescriptorSelector::ProcSelf, 100, None),
        );
        let end = walk(
            &mut probe,
            request(WalkAnchor::GuestRoot, "proc/self/fd/5", true),
        );
        assert!(
            matches!(end, WalkEnd::E3 { fd: 5, ref remainder, source: E3Source::StageOnDescriptor, .. } if remainder == b"."),
            "{end:?}"
        );
        // (b) Trailing slash: literal directory demand on it.
        let mut probe = GraphProbe::new().descriptor(
            "proc/self/fd/5",
            ident(5, DescriptorSelector::ProcSelf, 100, None),
        );
        let end = walk(
            &mut probe,
            request(WalkAnchor::GuestRoot, "proc/self/fd/5/", true),
        );
        assert!(
            matches!(end, WalkEnd::E3 { fd: 5, ref remainder, source: E3Source::TrailingSlashLiteral, must_be_directory: true, .. } if remainder == b"."),
            "{end:?}"
        );
        // (c) is `sub/.` above: FinalDotLiteral.
    }

    /// J5: a mistakenly-built `SymlinkTarget` walk stages the
    /// operand unchanged in release (no probes, no invented
    /// `EINVAL`); debug builds refuse it by assertion instead.
    #[test]
    fn symlink_target_stages_unchanged() {
        let end = staged_unchanged(request_for_role(
            WalkAnchor::GuestRoot,
            "a/b",
            true,
            OperandRole::SymlinkTarget,
        ));
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/a/b".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "SymlinkTarget")]
    fn walk_debug_refuses_symlink_target_role() {
        let mut probe = GraphProbe::new().link("a", "b");
        let _ = walk(
            &mut probe,
            request_for_role(
                WalkAnchor::GuestRoot,
                "a/b",
                true,
                OperandRole::SymlinkTarget,
            ),
        );
    }

    /// G2: a trailing `/` survives; `/.` is verbatim (J3).
    #[test]
    fn trailing_slash_and_slash_dot_preserved() {
        for (spelling, want) in [("file/", "/file/"), ("file/.", "/file/.")] {
            let mut probe = GraphProbe::new();
            let end = walk(
                &mut probe,
                request_for_role(WalkAnchor::GuestRoot, spelling, true, OperandRole::Lookup),
            );
            assert_eq!(
                end,
                WalkEnd::E2 {
                    path: want.as_bytes().to_vec(),
                    charge: 0,
                    final_is_link: false,
                    must_be_directory: true
                },
                "{spelling}"
            );
            assert!(end.must_be_directory());
        }
    }

    /// G2/G5 core: a remove/rename-source final never follows, and
    /// its trailing slash is kept so the staged call answers
    /// ENOTDIR at the link's name instead of following it.
    #[test]
    fn remove_and_rename_source_finals_never_follow() {
        for role in [OperandRole::RemoveFinal, OperandRole::RenameSource] {
            let mut probe = GraphProbe::new().link("link", "target");
            let mut req = request(WalkAnchor::GuestRoot, "link/", true);
            req.role = role;
            let end = walk(&mut probe, req);
            assert_eq!(
                end,
                WalkEnd::E2 {
                    path: b"/link/".to_vec(),
                    charge: 0,
                    final_is_link: true,
                    must_be_directory: true
                },
                "{role:?}"
            );
        }
    }

    /// A lookup whose final is not followed (the `creat link/`
    /// charge decision) keeps the slash: the staged call answers
    /// EISDIR at the link, it does not truncate its target.
    #[test]
    fn lookup_unfollowed_final_with_slash_keeps_slash() {
        let mut probe = GraphProbe::new().link("link", "target");
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "link/", false));
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/link/".to_vec(),
                charge: 0,
                final_is_link: true,
                must_be_directory: true
            }
        );
    }

    /// P8: an unfollowed final link costs zero.
    #[test]
    fn p8_unfollowed_final_costs_zero() {
        let mut probe = GraphProbe::new().link("l0", "/d1");
        let mut path = String::from("l0");
        for index in 1..38 {
            probe = probe.link(&format!("d{index}/l{index}"), &format!("/d{}", index + 1));
            path.push_str(&format!("/l{index}"));
        }
        probe = probe.link("d38/bin", "target");
        path.push_str("/bin");
        let req = WalkRequest {
            anchor: WalkAnchor::GuestRoot,
            components: split_components(path.as_bytes()),
            follows_final: false,
            role: OperandRole::Lookup,
            initial_charge: 0,
            spelling_len: path.len(),
            own: OWN,
            must_be_directory: false,
            verbatim_final: None,
        };
        let end = walk(&mut probe, req);
        assert_eq!(end.charge(), 38);
        assert!(
            matches!(
                end,
                WalkEnd::E2 {
                    final_is_link: true,
                    ..
                }
            ),
            "{end:?}"
        );
    }

    /// H7/P8 boundary: 40 followed links plus an unfollowed
    /// final still succeed at charge 40 (the unfollowed final
    /// costs zero even at the budget edge).
    #[test]
    fn p8_boundary_40_followed_plus_unfollowed_final() {
        let mut probe = GraphProbe::new().link("l0", "/d1");
        let mut path = String::from("l0");
        for index in 1..40 {
            probe = probe.link(&format!("d{index}/l{index}"), &format!("/d{}", index + 1));
            path.push_str(&format!("/l{index}"));
        }
        probe = probe.link("d40/bin", "target");
        path.push_str("/bin");
        let req = WalkRequest {
            anchor: WalkAnchor::GuestRoot,
            components: split_components(path.as_bytes()),
            follows_final: false,
            role: OperandRole::Lookup,
            initial_charge: 0,
            spelling_len: path.len(),
            own: OWN,
            must_be_directory: false,
            verbatim_final: None,
        };
        let end = walk(&mut probe, req);
        assert_eq!(end.charge(), 40, "{end:?}");
        assert!(
            matches!(
                end,
                WalkEnd::E2 {
                    final_is_link: true,
                    ..
                }
            ),
            "{end:?}"
        );
    }

    /// P7 boundary: the 41st followed link answers ELOOP.
    #[test]
    fn p7_link_budget_boundary() {
        for (links, want_eloop) in [(40u32, false), (41, true)] {
            let mut probe = GraphProbe::new();
            for index in 0..links {
                probe = probe.link(&format!("l{index}"), &format!("l{}", index + 1));
            }
            let req = WalkRequest {
                anchor: WalkAnchor::DirFd(9),
                components: split_components(b"l0"),
                follows_final: true,
                role: OperandRole::Lookup,
                initial_charge: 0,
                spelling_len: 2,
                own: OWN,
                must_be_directory: false,
                verbatim_final: None,
            };
            let end = walk(&mut probe, req);
            if want_eloop {
                assert!(
                    matches!(
                        end,
                        WalkEnd::E5 {
                            errno: Errno::ELOOP,
                            ..
                        } | WalkEnd::E4 {
                            errno: Errno::ELOOP,
                            ..
                        }
                    ),
                    "{end:?}"
                );
            } else {
                assert_eq!(end.charge(), 40);
            }
        }
    }

    /// True P12 shape: a descriptor prefix folded by
    /// `task/<tid>/../<tid>` charges the descriptor once and then
    /// every `bin` follow, identically to the unfolded
    /// descriptor-anchored walk plus the descriptor charge; no
    /// fresh budget is earned by folding.
    #[test]
    fn p12_descriptor_fold_charges_like_unfolded() {
        // F1: the route `proc/self/task/100/../100/fd/5` traverses
        // the `self` selector once and the magic link once, so the
        // descriptor identity is `ProcSelf` (selector charge 1 +
        // magic 1 = 2, as in the leading-descriptor charges); the
        // `self` component itself is modelled `NotLink` and is not
        // charged again as a link outcome (F1 convention above).
        let folded = |reps: usize| {
            let mut probe = GraphProbe::new()
                .descriptor(
                    "proc/self/task/100/fd/5",
                    ident(5, DescriptorSelector::ProcSelf, 100, Some(100)),
                )
                .link("bin", "/x/y");
            let mut path = String::from("proc/self/task/100/../100/fd/5/");
            for _ in 0..reps {
                path.push_str("bin/../../");
            }
            path.push_str("bin/");
            walk(&mut probe, request(WalkAnchor::GuestRoot, &path, true))
        };
        // Native counts: descriptor 2 + (reps + final) bin follows.
        // reps 37 → 40 (ok); reps 38 → 41 (ELOOP).
        assert_eq!(folded(37).charge(), 40);
        assert!(!matches!(
            folded(37),
            WalkEnd::E4 {
                errno: Errno::ELOOP,
                ..
            }
        ));
        // The unfolded descriptor-relative form charges only bins.
        let mut probe = GraphProbe::new().link("bin", "/x/y");
        let mut path = String::new();
        for _ in 0..37 {
            path.push_str("bin/../../");
        }
        path.push_str("bin/");
        let unfolded = walk(&mut probe, request(WalkAnchor::DirFd(5), &path, true));
        assert_eq!(unfolded.charge(), 38);
        assert_eq!(folded(37).charge(), unfolded.charge() + 2);
        // At the boundary the folded form ELOOPs, never restarting.
        assert!(matches!(
            folded(38),
            WalkEnd::E4 {
                errno: Errno::ELOOP,
                ..
            }
        ));
    }

    /// Left-to-right: ENOENT before later links wins; ELOOP before
    /// a later missing name wins (both halves).
    #[test]
    fn first_unprobeable_prefix_wins() {
        let mut probe = GraphProbe::new()
            .error("gone", Errno::ENOENT)
            .link("a", "b");
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "gone/a", true));
        assert_eq!(
            end,
            WalkEnd::E4 {
                errno: Errno::ENOENT,
                charge: 0
            }
        );
        let mut probe = GraphProbe::new().error("gone", Errno::ENOENT);
        for index in 0..41 {
            probe = probe.link(&format!("l{index}"), &format!("l{}", index + 1));
        }
        let mut path = (0..41)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("/");
        path.push_str("/gone");
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, &path, true));
        assert!(
            matches!(
                end,
                WalkEnd::E4 {
                    errno: Errno::ELOOP,
                    ..
                }
            ),
            "{end:?}"
        );
    }

    #[test]
    fn probe_errors_stop_at_position() {
        let mut probe = GraphProbe::new().link("a", "b").error("b", Errno::EACCES);
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "a/c", true));
        assert_eq!(
            end,
            WalkEnd::E4 {
                errno: Errno::EACCES,
                charge: 1
            }
        );
        let mut probe = GraphProbe::new().error("x", Errno::ENAMETOOLONG);
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "x/y", true));
        assert_eq!(
            end,
            WalkEnd::E4 {
                errno: Errno::ENAMETOOLONG,
                charge: 0
            }
        );
    }

    /// E5's remainder includes the stopping component and climbs.
    #[test]
    fn e5_remainder_includes_stopping_component() {
        let mut probe = GraphProbe::new().error("name", Errno::ENOTDIR);
        let end = walk(
            &mut probe,
            request(WalkAnchor::DirFd(4), "name/deeper", true),
        );
        assert_eq!(
            end,
            WalkEnd::E5 {
                anchor: WalkAnchor::DirFd(4),
                remainder: b"name/deeper".to_vec(),
                errno: Errno::ENOTDIR,
                charge: 0,
                must_be_directory: false
            }
        );
        let mut probe = GraphProbe::new().error("../name", Errno::ENOTDIR);
        let end = walk(
            &mut probe,
            request(WalkAnchor::DirFd(4), "../name/deeper", true),
        );
        assert!(
            matches!(end, WalkEnd::E5 { ref remainder, .. } if remainder == b"../name/deeper"),
            "{end:?}"
        );
    }

    /// After a nested re-entry splices back to the root, a probe
    /// stop is E4 (current anchor), never a sticky E5.
    #[test]
    fn nested_then_absolute_splice_stop_is_e4() {
        let mut probe = GraphProbe::new()
            .descriptor(
                "proc/self/fd/5",
                ident(5, DescriptorSelector::ProcSelf, 100, None),
            )
            .link("bin", "/x/y")
            .error("x/y", Errno::EACCES);
        let end = walk(
            &mut probe,
            request(WalkAnchor::GuestRoot, "proc/self/fd/5/bin/y", true),
        );
        assert!(
            matches!(
                end,
                WalkEnd::E4 {
                    errno: Errno::EACCES,
                    ..
                }
            ),
            "{end:?}"
        );
    }

    #[test]
    fn initial_spelling_at_path_max_refused_before_probes() {
        let mut probe = GraphProbe::new();
        let mut req = request(WalkAnchor::GuestRoot, "a", true);
        req.spelling_len = PATH_MAX_BYTES;
        let end = walk(&mut probe, req);
        assert_eq!(
            end,
            WalkEnd::E4 {
                errno: Errno::ENAMETOOLONG,
                charge: 0
            }
        );
        assert_eq!(probe.probes, 0);
    }

    #[test]
    fn e1_ends_at_starting_descriptor() {
        let mut probe = GraphProbe::new().link("sub/link", "../file");
        let end = walk(&mut probe, request(WalkAnchor::DirFd(4), "sub/link", true));
        assert_eq!(
            end,
            WalkEnd::E1 {
                fd: 4,
                remainder: b"file".to_vec(),
                charge: 1,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// E6: a ProcTask anchor ends Detcore-served, not as an
    /// absolute `/proc/...` spelling.
    #[test]
    fn proctask_anchor_ends_e6() {
        let mut probe = GraphProbe::new();
        let end = walk(
            &mut probe,
            request(
                WalkAnchor::ProcTask {
                    pid: 100,
                    tid: None,
                },
                "status",
                true,
            ),
        );
        assert_eq!(
            end,
            WalkEnd::E6 {
                pid: 100,
                tid: None,
                remainder: b"status".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// E7: an O_PATH helper anchor ends typed, never cast to an fd.
    #[test]
    fn opath_helper_anchor_ends_e7() {
        let mut probe = GraphProbe::new();
        let end = walk(
            &mut probe,
            request(WalkAnchor::OPathDir(5), "sub/file", true),
        );
        assert_eq!(
            end,
            WalkEnd::E7 {
                helper: 5,
                remainder: b"sub/file".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// E8: a cwd (`AT_FDCWD`) walk, climbs retained.
    #[test]
    fn cwd_anchor_ends_e8_with_climbs() {
        let mut probe = GraphProbe::new();
        let end = walk(&mut probe, request(WalkAnchor::Cwd, "../file", true));
        assert_eq!(
            end,
            WalkEnd::E8 {
                remainder: b"../file".to_vec(),
                charge: 0,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }

    /// A magic component anchors through `open_path_at` mid-walk.
    #[test]
    fn open_path_magic_anchor_transitions_mid_walk() {
        let mut probe = GraphProbe::new().open_path("cwd", WalkAnchor::DirFd(9));
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "cwd/file", true));
        assert_eq!(
            end,
            WalkEnd::E3 {
                fd: 9,
                remainder: b"file".to_vec(),
                charge: 1,
                final_is_link: false,
                must_be_directory: false,
                source: E3Source::StagedRemainder
            }
        );
        assert_eq!(probe.open_path_calls, 1);
    }

    /// A deleted cwd stops the walk at that component.
    #[test]
    fn open_path_deleted_cwd_stops() {
        let mut probe = GraphProbe::new().open_path_error("cwd", Errno::ENOENT);
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "cwd/file", true));
        assert_eq!(
            end,
            WalkEnd::E4 {
                errno: Errno::ENOENT,
                charge: 1
            }
        );
    }

    /// An oversize root spelling is `SplitNeeded`, never a fake fd.
    #[test]
    fn oversize_root_spelling_is_split_needed() {
        let mut probe = GraphProbe::new();
        let long = "a".repeat(PATH_MAX_BYTES);
        let mut req = request(WalkAnchor::GuestRoot, &long, true);
        req.spelling_len = 1;
        let end = walk(&mut probe, req);
        assert!(matches!(end, WalkEnd::SplitNeeded { .. }), "{end:?}");
    }

    /// The fixture is anchor-keyed: same prefix, different anchor,
    /// different object.
    #[test]
    fn graph_probe_is_anchor_keyed() {
        let mut probe = GraphProbe::new()
            .link_at(&WalkAnchor::GuestRoot, "bin", "/from-root")
            .link_at(&WalkAnchor::DirFd(4), "bin", "from-fd");
        let root = walk(&mut probe, request(WalkAnchor::GuestRoot, "bin", true));
        assert!(
            matches!(root, WalkEnd::E2 { ref path, .. } if path == b"/from-root"),
            "{root:?}"
        );
        let mut probe = GraphProbe::new()
            .link_at(&WalkAnchor::GuestRoot, "bin", "/from-root")
            .link_at(&WalkAnchor::DirFd(4), "bin", "from-fd");
        let fd = walk(&mut probe, request(WalkAnchor::DirFd(4), "bin", true));
        assert!(
            matches!(fd, WalkEnd::E1 { ref remainder, .. } if remainder == b"from-fd"),
            "{fd:?}"
        );
    }

    #[test]
    fn relative_splice_climbs_from_target_parent() {
        let mut probe = GraphProbe::new().link("d/link", "../sib/file");
        let end = walk(&mut probe, request(WalkAnchor::GuestRoot, "d/link", true));
        assert_eq!(
            end,
            WalkEnd::E2 {
                path: b"/sib/file".to_vec(),
                charge: 1,
                final_is_link: false,
                must_be_directory: false
            }
        );
    }
}
