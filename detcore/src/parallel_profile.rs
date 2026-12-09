/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Initial logical-progress capability profile. Every intercepted operation
//! is classified before its effects; unknown mechanisms refuse. This is not
//! a program-name allowlist, nor a proof against the separately documented
//! raw-vvar, raw CPU-identity or untraced-stub observation routes.

use reverie::Guest;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::fd::FdType;
use crate::record_or_replay::RecordOrReplay;
use crate::resources::Device;
use crate::resources::ResourceID;
use crate::tool_local::LiveTasks;
use crate::types::DetTid;

fn refusal(call: Sysno, reason: &str) -> reverie::Error {
    anyhow::anyhow!("logical-frontier-effect-unsupported: {call}: {reason}").into()
}

// The extra command is the old x86 CET-status probe. The existing
// handle_arch_prctl Other arm returns EINVAL without injection or memory writes.
// This admits that fixed result, not host CET controls or arbitrary commands.
fn startup_arch_prctl(command: usize) -> Result<(), reverie::Error> {
    match command {
        0x1001..=0x1004 | 0x3001 => Ok(()),
        _ => Err(refusal(
            Sysno::arch_prctl,
            &format!("unsupported opcode=0x{command:x}"),
        )),
    }
}

pub(crate) fn default_child_signal<T>(state: &crate::ThreadState<T>) -> bool {
    let Some(shadow) = &state.signal_shadow else {
        return false;
    };
    let actions = shadow.dispositions.lock().unwrap();
    let Some(actions) = actions.as_ref() else {
        return false;
    };
    actions.action(libc::SIGCHLD).is_ok_and(|action| {
        action.handler == 0
            && action.flags & libc::SA_NOCLDWAIT as u64 == 0
            && shadow.thread.blocked & crate::signal_state::sigbit(libc::SIGCHLD) == 0
            && shadow.thread.activations.is_empty()
    })
}

/// Read/write access is admitted only for the existing typed pipe model.
/// In particular fd 1 is not automatically safe: a caller may have made it
/// an alias of a file another process maps privately.
fn pipe<T>(state: &crate::ThreadState<T>, fd: i32, reading: bool) -> bool {
    state
        .with_detfd(fd, |descriptor| {
            descriptor.ty() == FdType::Pipe && (!reading || descriptor.is_guest_held())
        })
        .unwrap_or(false)
}

fn joined_output(
    resource: Option<ResourceID>,
    tasks: &LiveTasks,
    caller: DetTid,
    sole_scheduler_owner: bool,
) -> bool {
    sole_scheduler_owner
        && matches!(
            resource,
            Some(ResourceID::Device(
                Device::ContainerStdout | Device::ContainerStderr
            ))
        )
        && tasks.others(caller).is_none()
        && tasks.first_unreported().is_none()
}

/// Inherited stdio has a synthetic Regular type and a copied dummy stat;
/// neither proves its physical backing. Once the caller is the sole task,
/// its synchronous output cannot change a peer's already advanced mapping.
/// The existing task ledger includes clones in flight and unreaped children.
fn output_after_join<T>(
    state: &crate::ThreadState<T>,
    fd: i32,
    sole_scheduler_owner: bool,
) -> bool {
    let resource = state
        .with_detfd(fd, |descriptor| descriptor.resource())
        .unwrap_or(None);
    let tasks = state.live_tasks.lock().expect("live tasks mutex poisoned");
    joined_output(resource, &tasks, state.dettid, sole_scheduler_owner)
}

pub(crate) async fn syscall<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: &Syscall,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let (number, args) = (*call).into_parts();
    if guest.config().parallel_owned_files()
        && let Some(local) = &guest.thread_state().parallel_local_write
    {
        // Native operand and retained descriptor equality are checked again
        // immediately before the actual injection. Nothing else can borrow
        // this local effect's permission.
        return if local.handling
            && !local.completed
            && number == Sysno::write
            && args.arg0 as i32 == local.ticket.binding.slot.fd
            && args.arg2 == 1
        {
            Ok(())
        } else {
            Err(refusal(number, "logical-owned-file-wrong-local-dispatch"))
        };
    }
    let sole_scheduler_owner = crate::tool_global::logical_effect_check(guest).await?;
    if guest.config().parallel_owned_files() {
        let open_file = guest.thread_state().tracked_open_file_id(args.arg0 as i32);
        let (outstanding, owns, leased) =
            crate::tool_global::owned_file_status(guest, open_file).await?;
        let regular = guest
            .thread_state()
            .with_detfd(args.arg0 as i32, |fd| fd.ty() == FdType::Regular)
            .unwrap_or(false);
        let decision = match number {
            // Startup-only ordered permission lookup. Preserve the ordinary
            // procfs/name guards and Linux result under the run's existing
            // stable-filesystem/credential assumptions. Any retained output
            // keeps the observer fence; this does not grant local access.
            #[cfg(target_arch = "x86_64")]
            Sysno::access => Some(!outstanding),
            Sysno::openat => Some(
                crate::parallel_files::fresh_create_flags(args.arg2 as i32)
                    || (!outstanding
                        && args.arg2 as i32
                            & !(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_LARGEFILE)
                            == libc::O_RDONLY),
            ),
            Sysno::read if pipe(guest.thread_state(), args.arg0 as i32, true) => Some(true),
            Sysno::read | Sysno::pread64 => {
                if outstanding {
                    Some(false)
                } else {
                    crate::parallel_inputs::check(tool, guest, args.arg0 as i32).await?;
                    Some(true)
                }
            }
            Sysno::mmap if args.arg3 as i32 & libc::MAP_ANONYMOUS == 0 => {
                let flags = args.arg3 as i32;
                if outstanding || flags & libc::MAP_PRIVATE == 0 || flags & libc::MAP_SHARED != 0 {
                    Some(false)
                } else {
                    // MAP_PRIVATE is not a content snapshot. The proof binds
                    // an actual read-only regular input, while the retained
                    // output fence forbids admitting an output as input.
                    crate::parallel_inputs::check(tool, guest, args.arg4 as i32).await?;
                    Some(true)
                }
            }
            Sysno::close => Some(
                leased
                    || (!outstanding && regular)
                    || pipe(guest.thread_state(), args.arg0 as i32, false),
            ),
            Sysno::write if leased => Some(false), // A real backend entry grant is mandatory.
            Sysno::execve if outstanding => Some(false),
            Sysno::fork | Sysno::clone if owns => Some(false),
            Sysno::readlink
            | Sysno::readlinkat
            | Sysno::fstat
            | Sysno::newfstatat
            | Sysno::statx
                if outstanding =>
            {
                Some(false)
            }
            _ => None,
        };
        if let Some(allowed) = decision {
            return if allowed {
                Ok(())
            } else {
                Err(refusal(
                    number,
                    "logical-owned-file-observer-alias-or-ungranted-effect",
                ))
            };
        }
    }
    let allowed = match number {
        // Own private address space and read-only/emulated identity queries.
        Sysno::brk
        | Sysno::munmap
        | Sysno::mprotect
        | Sysno::getpid
        | Sysno::getppid
        | Sysno::gettid
        | Sysno::getuid
        | Sysno::geteuid
        | Sysno::getgid
        | Sysno::getegid
        | Sysno::getrandom
        | Sysno::uname
        | Sysno::readlink
        | Sysno::readlinkat
        | Sysno::fstat
        | Sysno::newfstatat
        | Sysno::statx
        | Sysno::set_tid_address
        | Sysno::set_robust_list
        | Sysno::execve
        | Sysno::exit
        | Sysno::exit_group => true,
        Sysno::mmap => {
            args.arg3 as i32 & libc::MAP_SHARED == 0 && args.arg3 as i32 & libc::MAP_ANONYMOUS != 0
        }
        Sysno::arch_prctl => return startup_arch_prctl(args.arg0),
        Sysno::prlimit64 => args.arg2 == 0,
        Sysno::rseq => guest.config().panic_on_unsupported_syscalls,
        Sysno::clock_gettime => matches!(
            args.arg0 as i32,
            libc::CLOCK_MONOTONIC | libc::CLOCK_REALTIME
        ),
        Sysno::gettimeofday | Sysno::time => true,
        Sysno::pipe => true,
        Sysno::pipe2 => args.arg1 as i32 & !libc::O_CLOEXEC == 0,
        Sysno::read | Sysno::readv => pipe(guest.thread_state(), args.arg0 as i32, true),
        Sysno::write | Sysno::writev => {
            pipe(guest.thread_state(), args.arg0 as i32, false)
                || output_after_join(guest.thread_state(), args.arg0 as i32, sole_scheduler_owner)
        }
        Sysno::close => pipe(guest.thread_state(), args.arg0 as i32, false),
        Sysno::fork => default_child_signal(guest.thread_state()),
        Sysno::clone => {
            let flags = args.arg0 as u64;
            let allowed =
                libc::CLONE_CHILD_SETTID as u64 | libc::CLONE_CHILD_CLEARTID as u64 | 0xff;
            flags & !allowed == 0
                && flags & 0xff == libc::SIGCHLD as u64
                && default_child_signal(guest.thread_state())
        }
        Sysno::wait4 => args.arg2 == 0 && default_child_signal(guest.thread_state()),
        // Queries install neither a handler nor a pending signal/deadline.
        Sysno::rt_sigaction | Sysno::rt_sigprocmask => args.arg1 == 0,
        // All file mutation, shared-memory creation, futexes, asynchronous
        // producers, affinity/PMU changes and unknown operations stop here.
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(refusal(
            number,
            "outside the initial private-process capability profile",
        ))
    }
}

/// The first profile admits only the ignored-by-default notification of an
/// ordered child exit. No asynchronous user handler or deadline is admitted.
pub(crate) async fn signal<G, T>(guest: &mut G, signal: i32) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::tool_global::logical_effect_check(guest).await?;
    if signal == libc::SIGCHLD && default_child_signal(guest.thread_state()) {
        Ok(())
    } else {
        Err(anyhow::anyhow!("logical-frontier-signal-unsupported: {signal}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_arch_prctl_keeps_other_commands_named_and_refused() {
        for command in [0x1001, 0x1002, 0x1003, 0x1004, 0x3001] {
            startup_arch_prctl(command).unwrap();
        }
        for command in [0x1012, 0x3002, usize::MAX] {
            assert_eq!(
                startup_arch_prctl(command).unwrap_err().to_string(),
                format!(
                    "logical-frontier-effect-unsupported: arch_prctl: unsupported opcode=0x{command:x}"
                )
            );
        }
    }

    #[test]
    fn inherited_output_requires_ordered_join_and_complete_task_inventory() {
        let parent = DetTid::from_raw(3);
        let child = DetTid::from_raw(5);
        let tasks = LiveTasks::of_first_task(parent, parent);
        let mut tasks = tasks.lock().unwrap();
        let output = Some(ResourceID::Device(Device::ContainerStdout));
        let allowed = |tasks: &LiveTasks| joined_output(output.clone(), tasks, parent, true);
        assert!(allowed(&tasks));
        assert!(!joined_output(output.clone(), &tasks, parent, false));
        assert!(!joined_output(
            Some(ResourceID::Device(Device::ContainerStdin)),
            &tasks,
            parent,
            true,
        ));
        assert!(!joined_output(None, &tasks, parent, true));
        tasks.begin_clone(parent);
        assert!(!allowed(&tasks), "an in-flight clone is an observer");
        tasks.end_clone(parent, Some((child, child)));
        assert!(!allowed(&tasks), "a held or running child is an observer");
        tasks.note_process_exit(child);
        assert!(
            !allowed(&tasks),
            "exit without a committed reap cannot permit output"
        );
        tasks.reaped(child);
        assert!(allowed(&tasks), "the ordered reap ends this observer");

        // A committed non-leader exit can still have kernel writes pending.
        // Those are separately tracked after it leaves the task set.
        tasks.begin_clone(parent);
        tasks.end_clone(parent, Some((child, parent)));
        tasks.note_exit(child);
        assert!(tasks.commit_thread_exit(child, parent));
        assert!(tasks.others(parent).is_none());
        assert!(!allowed(&tasks), "pending terminal writes remain observers");
        tasks.exit_reported(child);
        assert!(allowed(&tasks));
        assert!(!allowed(&LiveTasks::unknown().lock().unwrap()));
    }
}
