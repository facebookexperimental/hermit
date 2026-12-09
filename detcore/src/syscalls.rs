/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module just aggregates submodules.

mod accept_in_turn;
pub(crate) mod chosen_ids;
pub(crate) mod entry_import;
mod files;
/// The `SigBlk` a `/proc` status snapshot reports in place of the kernel's,
/// for the guest-mask publication tests (`initialize_procfs_snapshot` calls it
/// directly).
#[cfg(test)]
pub(crate) use files::status_published_sigblk;
pub(crate) mod guest_siginfo;
pub mod helpers;

pub(crate) use files::NameRemovals;
pub(crate) use files::SyscallCwd;
pub(crate) use files::descriptor_directory::SendInspection;
/// Re-exported so `procfs` can report the SAME ceiling that `F_SETPIPE_SZ`
/// enforces. Two values that must agree are one value.
pub(crate) use files::deterministic_pipe_capacity_bytes;
pub(crate) use files::entry_mtime::changes_entries;
pub(crate) use files::may_name_file_or_descriptor;
pub(crate) use files::procfs_levels::take_proc_device;
pub(crate) use files::read_guest_exact;
pub(crate) use files::read_guest_prefix;
pub(crate) use files::rendered_procfs;
pub(crate) use files::vectored_offset;
pub(crate) use threads::VIRTUAL_CPUSET_BYTES;
mod io;
#[cfg(test)]
pub(crate) use io::batch_results_may_feed_control;
#[cfg(test)]
pub(crate) use io::sent_descriptors;
#[cfg(test)]
pub(crate) use io::tool_runs_in_guest_process;
pub(crate) mod memory;
mod misc;
mod namespace;
pub(crate) mod namespace_refusal;
pub(crate) mod net_namespaces;
pub(crate) use namespace::GUEST_MOUNT_NAMESPACE_INODE_BASE;
pub(crate) use namespace::INITIAL_MOUNT_NAMESPACE_INODE;
pub(crate) use namespace::anonymous_object_devices;
pub(crate) use namespace::guest_task_procfs;
pub(crate) mod binder;
pub(crate) mod guest_mounts;
mod network_trace;
pub(crate) mod pi_futex;
pub(crate) mod pty_io;
pub(crate) mod robust_list;
pub(crate) mod scm_rights;
/// A buffer for an injected syscall, in the stack scratch or a transient page.
pub(crate) mod scratch;
mod signal;
pub(crate) mod signal_shadow;
/// The guest's virtual SIGALRM blocked bit (signal phase 1).
pub(crate) use signal::ClaimFault;
/// A send's `siginfo`, for the in-guest delivery gate's tests (A5 step
/// 3c.1c).
#[cfg(test)]
pub(crate) use signal::ReservedSendSiginfo;
/// A send's target, for the in-guest delivery gate's tests (A5 step 3c.1c).
#[cfg(test)]
pub(crate) use signal::ReservedSendTarget;
/// An emulated sleep's own check, for the in-guest delivery gate's tests (A5
/// step 3c.1c).
#[cfg(test)]
pub(crate) use signal::SleepCheck;
/// An emulated sleep's own verdict, for the in-guest delivery gate's tests (A5
/// step 3c.1c).
#[cfg(test)]
pub(crate) use signal::SleepSignal;
pub(crate) use signal::claim_still_pending;
pub(crate) use signal::sigchld_info_with_cpu_times;
/// An emulated sleep's own check, for the in-guest delivery gate's tests (A5
/// step 3c.1c).
#[cfg(test)]
pub(crate) use signal::sleep_signal;
pub(crate) use signal::take_claim_fault;
pub(crate) use signal::take_pending_signal;
pub(crate) use signal::virtual_sigalrm_blocked;
/// Rename cookies in inotify events, renumbered by first observation.
pub(crate) mod inotify;
pub(crate) mod kcmp;
pub(crate) mod socket_timestamp_ioctl;
pub(crate) mod sysinfo;
pub(crate) mod sysv_ipc;
mod threads;
pub(crate) mod unshare_namespaces;
pub(crate) use threads::FatalDeliveryObservation;
/// Where a futex wait takes its deadline from; a `restart_syscall` resumes an
/// interrupted wait with the deadline it kept.
pub(crate) use threads::FutexDeadline;
/// The kernel's view of a guest thread's signals, which the scheduler reads when
/// it commits a wake for a parked precise-mode futex waiter or an emulated sleep.
pub(crate) use threads::KernelSignalState;
/// One of a thread's two queues of pending signals.
pub(crate) use threads::SignalQueue;
pub(crate) use threads::backend_delivery_ends_parked_waits;
pub(crate) use threads::default_action_ends_process;
pub(crate) use threads::fatal_default_delivery;
pub(crate) use threads::fatal_delivery_observation;
pub(crate) use threads::forget_thread_status;
pub(crate) use threads::host_signal_send_refusal;
pub(crate) use threads::host_signal_send_refused;
pub(crate) use threads::host_signal_state_reads_refused;
pub(crate) use threads::ignored_at_generation;
pub(crate) use threads::keep_status_files_open;
pub(crate) use threads::kernel_delivery_ends_blocked_waits;
pub(crate) use threads::kernel_sigset_bit;
pub(crate) use threads::read_guest_group_wait_signal_state;
pub(crate) use threads::read_guest_signal_state;
pub(crate) use threads::read_guest_task_signal_state;
pub(crate) use threads::read_guest_thread_signal_state;
pub(crate) use threads::read_guest_wait_signal_state;
pub(crate) use threads::read_kernel_signal_state;
pub(crate) use threads::read_thread_signal_state;
pub(crate) use threads::reads_signal_state_from_backend;
pub(crate) use threads::real_uid;
pub(crate) use threads::refuse_host_signal_state_reads;
pub(crate) use threads::refuses_host_signal_state_reads;
pub(crate) use threads::restarts_woken_calls_only_through_erestartsys;
pub(crate) use threads::retires_others_at_fatal_delivery;
pub(crate) use threads::signal_sets_errno;
#[cfg(test)]
pub(crate) use threads::signal_state_read_seam;
pub(crate) use threads::thread_is_gone;
pub(crate) mod time;
pub(crate) mod timerfd;

use crate::config::Config;
use crate::consts::DET_SPECIAL_INODE_OFFSET;
use crate::resources::Device;
use crate::resources::ResourceID;
use crate::types::DetInode;
use crate::types::RawFd;
use crate::types::RawInode;

/// Give inherited standard streams identities that do not depend on backend
/// loader activity observed before the guest reaches its entry point.
fn deterministic_stdio_inode(fd: RawFd) -> Option<DetInode> {
    (libc::STDIN_FILENO..=libc::STDERR_FILENO)
        .contains(&fd)
        .then_some(DetInode::mint(
            DET_SPECIAL_INODE_OFFSET.as_raw() + fd as u64,
        ))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-inherited-terminal): one identity for
// an inherited terminal, whatever path or descriptor reaches it.
/// The inode Detcore presents for an inherited terminal
/// (`Config::inherited_terminals`) whose node has host identity `raw`: the
/// fixed number of the lowest standard stream that is it
/// ([`deterministic_stdio_inode`]), in the `fstat` of any descriptor on it
/// and the `stat` of any path to it alike, so glibc's `ttyname`, which takes
/// a name only when its stat is the descriptor's, finds the terminal's name.
/// The terminal is recognized by its host identity alone, which no guest
/// sees; the number shown comes from the run's record of the terminal, never
/// from the host's numbers. `None` for any other file.
pub(crate) fn inherited_terminal_inode(cfg: &Config, raw: RawInode) -> Option<DetInode> {
    cfg.inherited_terminals
        .iter()
        .find(|terminal| (terminal.dev, terminal.ino) == (raw.dev, raw.ino))
        .and_then(|terminal| deterministic_stdio_inode(RawFd::from(terminal.lowest_stream())))
}

/// The inherited terminal (`Config::inherited_terminals`) that a descriptor
/// whose resource is `resource` is on, where the descriptor is one of the
/// container's standard streams or a copy of one: the terminal whose streams
/// include that stream. Known from the run's record alone, without the
/// descriptor's host identity, so a replay, whose descriptors stand in for
/// its recording's, answers as its recording did.
pub(crate) fn inherited_terminal_of_stream(
    cfg: &Config,
    resource: Option<&ResourceID>,
) -> Option<crate::config::InheritedTerminal> {
    let stream = match resource? {
        ResourceID::Device(Device::ContainerStdin) => 0,
        ResourceID::Device(Device::ContainerStdout) => 1,
        ResourceID::Device(Device::ContainerStderr) => 2,
        _ => return None,
    };
    cfg.inherited_terminals
        .iter()
        .copied()
        .find(|terminal| terminal.streams & (1 << stream) != 0)
}

/// Preserve the existing inherited-stdio slot identities, but do not assign one
/// to an ordinary file or pipe that has replaced that slot. Aliases above fd 2
/// retain their existing pooled identity, except an inherited terminal's
/// ([`inherited_terminal_inode`]), whose path stat agrees with its streams.
pub(crate) fn deterministic_stdio_inode_for_resource(
    fd: RawFd,
    resource: Option<ResourceID>,
) -> Option<DetInode> {
    match resource {
        Some(ResourceID::Device(
            Device::ContainerStdin | Device::ContainerStdout | Device::ContainerStderr,
        )) => deterministic_stdio_inode(fd),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An inherited terminal presents the fixed number of the lowest
    /// standard stream that is it, for its node's host identity alone.
    #[test]
    fn an_inherited_terminal_presents_its_lowest_streams_number() {
        let terminal = |streams| crate::config::InheritedTerminal {
            dev: 25,
            ino: 35,
            streams,
        };
        let presented = |terminals: Vec<crate::config::InheritedTerminal>, raw| {
            let cfg = Config {
                inherited_terminals: terminals,
                ..Default::default()
            };
            inherited_terminal_inode(&cfg, raw)
        };
        let node = RawInode::new(25, 35);
        assert_eq!(
            presented(vec![terminal(0b111)], node),
            Some(DetInode::mint(1000))
        );
        assert_eq!(
            presented(vec![terminal(0b110)], node),
            Some(DetInode::mint(1001))
        );
        assert_eq!(
            presented(vec![terminal(0b100)], node),
            Some(DetInode::mint(1002))
        );
        // Another node, the same inode number on another device, or no
        // terminal: none.
        assert_eq!(
            presented(vec![terminal(0b001)], RawInode::new(25, 36)),
            None
        );
        assert_eq!(
            presented(vec![terminal(0b001)], RawInode::new(26, 35)),
            None
        );
        assert_eq!(presented(Vec::new(), node), None);
        // A record naming no stream presents nothing.
        assert_eq!(presented(vec![terminal(0)], node), None);
    }

    /// A standard stream, or a copy of one, is on the inherited terminal
    /// whose streams include it, known from its resource alone.
    #[test]
    fn a_standard_stream_names_its_inherited_terminal() {
        let terminal = crate::config::InheritedTerminal {
            dev: 25,
            ino: 35,
            streams: 0b101,
        };
        let cfg = Config {
            inherited_terminals: vec![terminal],
            ..Default::default()
        };
        let of = |device| inherited_terminal_of_stream(&cfg, Some(&ResourceID::Device(device)));
        assert_eq!(of(Device::ContainerStdin), Some(terminal));
        assert_eq!(of(Device::ContainerStdout), None);
        assert_eq!(of(Device::ContainerStderr), Some(terminal));
        assert_eq!(inherited_terminal_of_stream(&cfg, None), None);
        assert_eq!(
            inherited_terminal_of_stream(
                &cfg,
                Some(&ResourceID::FileContents(DetInode::mint(1000)))
            ),
            None
        );
    }

    #[test]
    fn stdio_inode_namespace_is_fixed() {
        assert_eq!(
            deterministic_stdio_inode(libc::STDIN_FILENO),
            Some(DetInode::mint(1000))
        );
        assert_eq!(
            deterministic_stdio_inode(libc::STDOUT_FILENO),
            Some(DetInode::mint(1001))
        );
        assert_eq!(
            deterministic_stdio_inode(libc::STDERR_FILENO),
            Some(DetInode::mint(1002))
        );
        assert_eq!(deterministic_stdio_inode(3), None);

        for resource in [
            ResourceID::Device(Device::ContainerStdin),
            ResourceID::Device(Device::ContainerStdout),
            ResourceID::Device(Device::ContainerStderr),
        ] {
            for fd in 0..=2 {
                assert_eq!(
                    deterministic_stdio_inode_for_resource(fd, Some(resource.clone())),
                    Some(DetInode::mint(1000 + fd as u64))
                );
            }
            assert_eq!(
                deterministic_stdio_inode_for_resource(3, Some(resource)),
                None
            );
        }
        for fd in 0..=2 {
            assert_eq!(deterministic_stdio_inode_for_resource(fd, None), None);
            assert_eq!(
                deterministic_stdio_inode_for_resource(
                    fd,
                    Some(ResourceID::FileContents(DetInode::mint(1000))),
                ),
                None
            );
        }
    }
}
