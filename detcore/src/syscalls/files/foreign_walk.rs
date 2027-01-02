/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The foreign-task boundary, enforced on Linux's walk of every path a call
//! looks up (<https://github.com/rrnewton/hermit/issues/4071>).
//!
//! Pid 1 in the container is Hermit's own init where no guest holds it, and
//! the supervisor forked it without an exec, so every file the kernel has
//! below `/proc/1` is the supervisor's: its environment, its address space,
//! its descriptors, its memory. The supervisor's tracer threads sit beside
//! it. A check on the spelling can't hold that line, because a guest reaches
//! the same object through a symbolic link in any position, a `..` anywhere,
//! a descriptor on a link, a working directory or root inside procfs, a
//! chroot, and a bind mount, and a check after the open can't hold it either,
//! since the links that leave procfs land on ordinary objects and `readlink`
//! opens nothing at all. So Detcore walks the path itself, one name at a
//! time, before the kernel acts, and decides each name before it probes it.
//!
//! The walk carries a logical position, ordinary or one internal procfs path
//! in the guest's numbers, beside the means to probe below it. Once it's in
//! procfs the process table decides task numbers, never the kernel, whose
//! `/proc` holds supervisor threads on some backends and numbers the guest's
//! tasks differently on others. Below the init an allowlist decides: the
//! modeled files, `task`, `ns`, `net`, `root` and the served files go
//! through with the walk continuing below them, the supervisor's state is
//! EACCES, and an omitted or unknown name is absent, derived from the level
//! table rather than listed here. Only an omitted `--proc` level entry below an
//! existing task or system directory (`AbsentKind::OmittedLevel`) is deferred
//! in the absence mask to the level check that substitutes dashes for it, and
//! that check may issue its substituted call only where it dashes every operand
//! in the mask; an absent task (`/proc/<T>`, `/proc/1/task/<T>`) or other
//! un-dashable missing entry (`AbsentKind::NotDashable`) answers `ENOENT`
//! directly. That's what keeps Linux's own answers for a dashed name -- a
//! rename's `EXDEV`, a removal's `EROFS` -- without ever probing host
//! `/proc/<T>` or sending Linux an operand nobody decided, since an alias the
//! level check can't dash lexically leaves the walk's `ENOENT` standing. A
//! name the walk can't prove is refused, by name where a clean errno would
//! lie; a walk that ends where Linux's would fail anyway decides nothing.
//! Which operands get walked at all is Linux's order for the call rather than
//! a shared approximation: a rename resolves the second name's directory
//! where the first name is merely missing, because the kernel compares
//! mounts before it complains, while a link looks its first name up whole
//! before it even copies the second spelling.
//!
//! One policy runs over tool-side anchors. In both run mode and record mode
//! the tool probes from anchors it can name: a separate tracer opens the
//! caller's root, working directory and descriptors through its procfs entry,
//! a tool inside the guest uses the guest's own root, working directory and
//! descriptors (falling back to a descriptor-free `Handle::Path` walk on
//! `EMFILE` when the guest fills `RLIMIT_NOFILE`), and a backend whose guest
//! threads aren't host tasks walks the ordinary filesystem in the tool and
//! procfs from the model. Under record, the tool-side walk emits zero probe
//! syscalls into `stream-*.events` and allocates zero guest descriptors,
//! writing every phase's full decision (`PreDispatch`, `Rewalk`, `PostOpen`,
//! `Auth`, `Fchdir`) into the sibling `<replay_data>/foreign_walks` log, which
//! `Scheduler` seals explicitly on completed runs (normal exit, deadlock, or
//! virtual timeout) with an exact entry count and SHA-256 footer; replay
//! validates the log fail-closed at startup, replays every decision by exact
//! `(dettid, syscall_seq, sysno, phase[, fd])` without ever defaulting absence
//! to ordinary, and refuses unconsumed entries at run end. Every `PROC_SUPER_MAGIC`
//! superblock is classified into [`ProcfsSuperblock`] (`Container` matching
//! `rendered_procfs::proc_device()` or a second genuine `proc` superblock in the
//! same PID namespace proved against pre-chroot `rendered_procfs::container_proc_pid_ns()`,
//! `ProvedOuter` matching launcher
//! `outer_proc_root_dev()` opened `O_CLOEXEC` before `CLONE_NEWPID`, or
//! fail-closed `UnprovedForeign`); outer bind mounts carry
//! [`WalkedIdentity::OuterProcfs`] through walks, stamps, authentication, and
//! the post-open backstop, kernel-following every magic link below an outer
//! task directory (`LinkKind::OuterMagic`) and refusing every supervisor thread
//! (`ids[0]` of `NStgid:`/`NSpid:` from `outer_proc_root`) while preserving
//! host-task bind mounts. Container procfs identities distinguish canonical
//! top-level `/proc` ([`WalkedIdentity::Procfs`]) from bind-mounted or
//! post-chroot procfs ([`WalkedIdentity::BoundProcfs`]) so logical KVM `..`
//! fails closed whenever the parent mountpoint is unproved. Both run
//! and record hold a descriptor for the directory the walk has reached and
//! probe each name below it, as the kernel looks a name up below the directory
//! before it: a prefix the walk materialized itself could outgrow `PATH_MAX`
//! through two ordinary symbolic links, although every spelling and link
//! target stayed inside it, and the walk then had nothing honest to say about
//! a lookup Linux resolves fine. The kernel handles `..` across mounts and
//! magic links itself, and the walk clamps a `..` at the guest's own root,
//! which a descriptor on that root doesn't do for it where the tool's root
//! is another. Mount identity says when a step crosses into procfs or back
//! out, which covers bind mounts; where the task view is gone, the identity
//! the walk stamped when the guest acquired the anchor answers instead.
//!
//! Every probe error has one home ([`probe_failed`], and
//! [`contents_failed`] for a file's contents, whose proving set differs
//! because the kernel runs descriptors it won't read). An error that proves
//! the guest's own lookup fails -- a missing name, an unsearchable
//! directory, a closed descriptor -- ends the walk undecided, since the
//! kernel's error is the right answer. A resource error, an unknown error
//! and anything the walk synthesized itself fail closed by name, because
//! none of them says what the guest's lookup would do.
//!
//! Most lookups never walk. One `openat2` with `RESOLVE_NO_XDEV` from an
//! ordinary anchor proves that the lookup crossed no mount, and therefore
//! never entered procfs, whatever links it followed on the way. The screen
//! runs only where it's honest: the anchor has to be ordinary, and a tool
//! outside the guest has to prove the guest's root is its own root -- by
//! mount, device and inode, not by a shadow of whether the guest chrooted,
//! which a `CLONE_FS` sibling can move after any copy of it was taken. A
//! recorded probe and a tool inside the guest run in the guest's root by
//! construction, so they keep the screen.
//!
//! A path isn't the only way a description arrives, and the walk isn't the
//! only moment a lookup can move. Every descriptor a table acquires without
//! a lookup the walk decided -- a receipt that joins nothing, one
//! rediscovered after an exec, a standard stream, one a call names that no
//! record claims -- is authenticated from its mount identity and classified
//! by the one classification above ([`Detcore::authenticate_descriptor_inner`]),
//! so its stamp comes from the object rather than from whichever process
//! happened to create it. Thread identity gets the same treatment inside
//! procfs: the name describes one thread, and the caller's directories or
//! descriptor table answer for it only where clone-time sharing is proved
//! ([`TaskRelation`]), since a thread without `CLONE_FS` or `CLONE_FILES`
//! holds objects of its own. And a handler that yields before the kernel
//! acts -- an open at its path grant, a bind or connect at the scheduling
//! heuristic's request -- walks again inside its own turn
//! ([`Detcore::foreign_walk_again`]), with the open backstops comparing an
//! unnameable procfs descriptor against the identity a probe reported for
//! the object the walk decided.
//!
//! What remains outside the boundary, named rather than left to read as
//! covered. Without sequentialized threads a sibling can still change a
//! link, a working directory or a descriptor between the last walk and the
//! kernel's lookup, and under record and replay of a run without turns the
//! recorded probes decide a lookup the kernel then makes at another moment;
//! the backstops catch a procfs object whose identity a probe reported, but
//! not a magic link that lands on an ordinary one, and not a logical walk
//! over the model, which has no identity to compare. A blocking connect
//! files a request before every polling attempt or runs in the background
//! while other guests run, so no single walk covers its attempts either,
//! and a socket call that yields and resumes inside its own handler is the
//! same shape. A mount installed after launch is one no launch table
//! places. A working directory or root a `CLONE_FS` process moves on a
//! backend whose tool runs in each guest process leaves a stale stamp copy,
//! and only a live task view can correct it, so an unnameable landing there
//! can still take the copy's word. Where the tool holds no guest descriptor,
//! a directory renamed and recreated at its old path is reached at the new
//! object. A descriptor a handler discovers from guest memory, a poll set
//! or a send's descriptors, settles its authentication at the next entry
//! rather than in the call that found it, and an in-guest socket's abstract
//! or unnamed address names no path at all. A directory the tool can't
//! search ends the walk undecided on the probe's `EACCES`, which assumes
//! the guest can't search it either; a guest holding credentials the tool
//! hasn't got would walk straight through that assumption, and nothing in
//! the walk can ask as the guest where the tool runs outside it. Pumped and
//! background I/O
//! reaches a description only through one of the creation routes above, but
//! a description nothing recorded and no call has named yet isn't proved
//! until something names it. Three smaller ones sit beside those: a
//! `sendmmsg` batch with an absent address after messages that reached
//! objects answers `ENOENT` for the whole batch where Linux returns the
//! count it sent; the level check's parent stat still reads the host in both
//! recording phases, which predates the mask but costs more with it; and the
//! removal probes in dispatch (`last_names_removed_by`) still ask the kernel
//! about a call's operands before the walk, although their answers only
//! retire inodes where the call succeeds, so a refused call gives the guest
//! nothing from them.
//!
//! Three divergences are the price of not guessing: a foreign ELF whose
//! interpreter the walk refuses gets that refusal instead of `ENOEXEC`,
//! since the parser doesn't mirror the kernel's architecture tables; a file
//! with an execute bit the guest can't use, or one on a `noexec` mount,
//! still walks the chain where a separate tool can't ask as the guest; and
//! an unreadable descriptor in a chroot with no `/proc` can't be reopened,
//! so its exec stops by name. The middle one's price isn't one errno either,
//! since the chain it walks can refuse an interpreter Linux wouldn't have
//! looked up, or stop the run by name where that interpreter can't be
//! proved, the image can't be read, or its program-header count is
//! `PN_XNUM`. The lookup
//! order has prices of its own, all of them a wrong errno in the safe
//! direction. The screen can't say where an ordinary lookup met `ENOENT`, so
//! a rename from below a missing name still walks its second operand and can
//! refuse it where Linux would have stopped at the first. The walk also
//! classifies a last name before Linux would: a rename whose first name is
//! the init's refused file gets the refusal where Linux, which resolves both
//! directories and compares mounts first, would give the second directory's
//! error, and only a bad second spelling still comes first, since the kernel
//! copies that name in between. Neither tells a supervisor thread from a
//! number that names nothing, because both classify as absent. Proving
//! descriptors has its own costs, in the same direction: a procfs descriptor
//! nobody can name stops the run by name where it once read through, a
//! sibling's directories or table stop the same way wherever the landing
//! can't be named, and an ordinary descriptor acquired in a chroot is
//! unaffected, since its mount says what it is before any naming is needed.

#[allow(
    dead_code,
    reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
)]
mod types;
