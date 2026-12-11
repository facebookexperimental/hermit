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
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Config;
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

// Linux consumes unsigned int cmd, but retain the raw register in refusals.
fn startup_ioctl_command(raw: usize) -> bool {
    matches!(raw as u32, 0x5401 | 0x540f) // TCGETS, TIOCGPGRP only.
}

fn ioctl_refusal(fd: i32, raw: usize, reason: &str) -> reverie::Error {
    refusal(
        Sysno::ioctl,
        &format!(
            "fd={fd} request=0x{:08x} raw-request=0x{raw:x}: {reason}",
            raw as u32
        ),
    )
}

fn startup_install_only_signal(signal: i32) -> bool {
    matches!(
        signal,
        libc::SIGHUP
            | libc::SIGINT
            | libc::SIGTERM
            | libc::SIGPIPE
            | libc::SIGSEGV
            | libc::SIGILL
            | libc::SIGBUS
            | libc::SIGABRT
            | libc::SIGFPE
    )
}

fn startup_sigaction_target(signal: i32) -> bool {
    startup_install_only_signal(signal) || signal == libc::SIGCHLD
}

/// The backend can pass a held signal or a syscall-skip interruption through
/// its unreported hook instead of the ordinary delivery callback. The targets
/// whose actions this profile admits must still refuse before that resume.
/// CHLD and the backend's reserved transport signals keep their existing path.
pub(crate) fn validate_unreported_startup_signal(signal: i32) -> Result<(), reverie::Error> {
    if startup_install_only_signal(signal) {
        Err(anyhow::anyhow!("logical-frontier-signal-unsupported: {signal}").into())
    } else {
        Ok(())
    }
}

/// Called only after handle_rt_sigaction's existing size validation and actual
/// kernel-action copy, before any disposition change or pending-signal work.
/// Installation does not authorize delivery: these nine non-CHLD targets
/// refuse in both signal() and validate_unreported_startup_signal() before
/// the backend resumes them. Other signal routes are not broadened here.
pub(crate) fn validate_startup_sigaction(
    signal: i32,
    handler: u64,
    flags: u64,
) -> Result<(), reverie::Error> {
    if startup_sigaction_target(signal)
        && (signal != libc::SIGCHLD
            || (handler == libc::SIG_DFL as u64 && flags & libc::SA_NOCLDWAIT as u64 == 0))
    {
        Ok(())
    } else {
        Err(refusal(
            Sysno::rt_sigaction,
            &format!(
                "signal={signal} handler=0x{handler:x} flags=0x{flags:x}: outside startup disposition profile"
            ),
        ))
    }
}

fn startup_stack_limit(pid: i32, resource: u32) -> bool {
    pid == 0 && resource == reverie::syscalls::linux_abi::RLIMIT_STACK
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

/// Registry facts are supplied by the scheduler while the caller has the
/// exclusive effect grant. Descriptor type is only model metadata: Regular
/// is the default and is never accepted as an input proof by this classifier.
#[derive(Clone, Copy, Debug)]
struct OwnedAccess {
    outstanding: bool,
    owns: bool,
    leased: bool,
    fd_type: Option<FdType>,
    guest_held: bool,
}

impl OwnedAccess {
    fn from_state<T>(
        state: &crate::ThreadState<T>,
        fd: i32,
        outstanding: bool,
        owns: bool,
        leased: bool,
    ) -> Self {
        let (fd_type, guest_held) = state
            .with_detfd(fd, |fd| {
                let kind = fd.ty();
                (Some(kind), kind == FdType::Pipe && fd.is_guest_held())
            })
            .unwrap_or((None, false));
        Self {
            outstanding,
            owns,
            leased,
            fd_type,
            guest_held,
        }
    }

    fn pipe(self, reading: bool) -> bool {
        self.fd_type == Some(FdType::Pipe) && (!reading || self.guest_held)
    }
}

/// A classifier result is not an execution grant. Proof outcomes must reach
/// their real runtime checks, and BaseProfile must still pass the ordinary
/// capability profile; it does not mean an unknown alias is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnedEffect {
    Allow,
    Refuse,
    RequireInputFd(i32),
    RequireReadOnlyOpenProof,
    RequireDirectoryOpenProof,
    RequireFreshCreateEligibility,
    RequireMetadataGrant,
    BaseProfile,
}

fn classify_owned_effect(number: Sysno, args: &SyscallArgs, access: OwnedAccess) -> OwnedEffect {
    use OwnedEffect::*;
    match number {
        // This remains an ordered permission lookup under the existing
        // stable-filesystem/credential assumptions, not local file access.
        #[cfg(target_arch = "x86_64")]
        Sysno::access => {
            if access.outstanding {
                Refuse
            } else {
                Allow
            }
        }
        #[cfg(target_arch = "x86_64")]
        Sysno::open if crate::parallel_directories::open_flags(args.arg1 as i32) => {
            RequireDirectoryOpenProof
        }
        Sysno::openat => {
            if crate::parallel_directories::open_flags(args.arg2 as i32) {
                RequireDirectoryOpenProof
            } else if crate::parallel_files::fresh_create_flags(args.arg2 as i32) {
                RequireFreshCreateEligibility
            } else if !access.outstanding && crate::parallel_inputs::open_flags(args.arg2 as i32) {
                RequireReadOnlyOpenProof
            } else {
                Refuse
            }
        }
        Sysno::read if access.pipe(true) => Allow,
        Sysno::read | Sysno::pread64 => {
            if access.outstanding {
                Refuse
            } else {
                RequireInputFd(args.arg0 as i32)
            }
        }
        Sysno::mmap if args.arg3 as i32 & libc::MAP_ANONYMOUS == 0 => {
            let flags = args.arg3 as i32;
            if access.outstanding || flags & libc::MAP_PRIVATE == 0 || flags & libc::MAP_SHARED != 0
            {
                Refuse
            } else {
                // MAP_PRIVATE is not a snapshot: authenticate the real input.
                RequireInputFd(args.arg4 as i32)
            }
        }
        Sysno::close => {
            if access.leased
                || (!access.outstanding && access.fd_type == Some(FdType::Regular))
                || access.pipe(false)
            {
                Allow
            } else {
                Refuse
            }
        }
        // A backend entry grant is mandatory; syscall dispatch cannot mint it.
        Sysno::write if access.leased => Refuse,
        Sysno::execve if access.outstanding => Refuse,
        Sysno::fork | Sysno::clone if access.owns => Refuse,
        number if access.outstanding && crate::parallel_metadata::is_query(number) => {
            RequireMetadataGrant
        }
        Sysno::readlink | Sysno::readlinkat if access.outstanding => Refuse,
        _ => BaseProfile,
    }
}

/// Only selects a proof path, never bypasses the ordinary unclassified fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetainedInput {
    Opening,
    Descriptor(i32),
}

fn retained_input(
    number: Sysno,
    args: &SyscallArgs,
    access: OwnedAccess,
    has_proof: bool,
) -> Option<RetainedInput> {
    if !access.outstanding {
        return None;
    }
    if number == Sysno::openat && crate::parallel_inputs::open_flags(args.arg2 as i32) {
        return Some(RetainedInput::Opening);
    }
    if access.leased || !has_proof || access.fd_type != Some(FdType::Regular) {
        return None;
    }
    match number {
        Sysno::read | Sysno::pread64 | Sysno::close => {
            Some(RetainedInput::Descriptor(args.arg0 as i32))
        }
        Sysno::mmap
            if args.arg3 as i32 & (libc::MAP_ANONYMOUS | libc::MAP_SHARED | libc::MAP_PRIVATE)
                == libc::MAP_PRIVATE =>
        {
            Some(RetainedInput::Descriptor(args.arg4 as i32))
        }
        _ => None,
    }
}

fn owned_effect_refusal(number: Sysno) -> reverie::Error {
    refusal(
        number,
        "logical-owned-file-observer-alias-or-ungranted-effect",
    )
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
            && args.arg2 == local.ticket.length
        {
            Ok(())
        } else {
            Err(if number == Sysno::ioctl {
                ioctl_refusal(
                    args.arg0 as i32,
                    args.arg1,
                    "logical-owned-file-wrong-local-dispatch",
                )
            } else {
                refusal(number, "logical-owned-file-wrong-local-dispatch")
            })
        };
    }
    let sole_scheduler_owner = crate::tool_global::logical_effect_check(guest).await?;
    // Extend only the prototype classifier: admit native negative terminal
    // queries after real backing/owner probes. The existing ioctl handler and
    // its Linux result remain unchanged.
    if number == Sysno::ioctl {
        let fd = args.arg0 as i32;
        if !guest.config().parallel_owned_files() || !startup_ioctl_command(args.arg1) {
            return Err(ioctl_refusal(
                fd,
                args.arg1,
                "outside the negative terminal-query profile",
            ));
        }
        return Box::pin(crate::parallel_inputs::nonterminal_ioctl(tool, guest, fd))
            .await
            .map_err(|error| ioctl_refusal(fd, args.arg1, &error.to_string()));
    }
    if guest.config().parallel_owned_files() {
        let open_file = guest.thread_state().tracked_open_file_id(args.arg0 as i32);
        let (outstanding, owns, leased) =
            crate::tool_global::owned_file_status(guest, open_file).await?;
        let access = OwnedAccess::from_state(
            guest.thread_state(),
            args.arg0 as i32,
            outstanding,
            owns,
            leased,
        );
        // A proof outcome is not a generic observer exemption. The actual
        // accounted handler repeats the registry and fresh kernel validation;
        // unknown paths still refuse before any native permission query.
        if crate::parallel_access::is_query(number) {
            Box::pin(crate::parallel_access::check(guest, call)).await?;
            return Ok(());
        }
        if guest.config().backend.provides_native_process_lifecycle
            && matches!(
                number,
                Sysno::fork | Sysno::vfork | Sysno::clone | Sysno::execve
            )
        {
            // AUTONOMOUS-BOT-IMPLEMENTED: causal creation / retained exec grant.
            // TODO-HUMAN-REVIEW(PR-pending): native birth and mapped-image binding.
            // No permission is minted here. The unchanged syscall dispatch
            // must enter parallel_process / parallel_exec before native effects.
            if guest.thread_state().nested_pid_namespace
                || matches!(guest.config().guest_ids, detcore_model::pid::GuestIds::Host)
            {
                return Err(refusal(number, "parallel-process-id-mode-unproven"));
            }
            return Ok(());
        }
        // AUTONOMOUS-BOT-IMPLEMENTED: ordered disjoint regular-file inputs.
        // TODO-HUMAN-REVIEW(parallel-hermit): no concurrent input-effect grant.
        let input_fd = if number == Sysno::mmap {
            args.arg4 as i32
        } else {
            args.arg0 as i32
        };
        let input_access = if number == Sysno::mmap {
            let description = guest.thread_state().tracked_open_file_id(input_fd);
            let (outstanding, owns, leased) =
                crate::tool_global::owned_file_status(guest, description).await?;
            OwnedAccess::from_state(guest.thread_state(), input_fd, outstanding, owns, leased)
        } else {
            access
        };
        let has_proof = guest
            .thread_state()
            .parallel_input_descriptors
            .contains_key(&input_fd);
        match retained_input(number, &args, input_access, has_proof) {
            // The existing open handler is the only route to actual kernel
            // probes, registry disjointness and the original-result binding.
            Some(RetainedInput::Opening) => return Ok(()),
            Some(RetainedInput::Descriptor(fd)) => {
                return crate::parallel_inputs::check_retained(tool, guest, fd).await;
            }
            None => {}
        }
        if number == Sysno::close
            && guest
                .thread_state()
                .parallel_directory_descriptors
                .contains_key(&(args.arg0 as i32))
        {
            return crate::parallel_directories::check(tool, guest, args.arg0 as i32).await;
        }
        match classify_owned_effect(number, &args, access) {
            OwnedEffect::Allow => return Ok(()),
            OwnedEffect::Refuse => {
                if number == Sysno::openat {
                    use std::os::unix::ffi::OsStrExt;
                    let path = crate::parallel_access::read_path(guest, args.arg1).ok();
                    return Err(refusal(
                        number,
                        &format!(
                            "logical-owned-file-observer-alias-or-ungranted-effect: path={} dirfd={} flags={:#x}",
                            path.as_deref()
                                .map(|p| format!("{:?}", std::ffi::OsStr::from_bytes(p)))
                                .unwrap_or_else(|| "<unreadable>".to_owned()),
                            args.arg0 as i32,
                            args.arg2,
                        ),
                    ));
                }
                return Err(owned_effect_refusal(number));
            }
            OwnedEffect::RequireInputFd(fd) => {
                return crate::parallel_inputs::check(tool, guest, fd).await;
            }
            OwnedEffect::RequireDirectoryOpenProof => {
                // AUTONOMOUS-BOT-IMPLEMENTED: read-only directory observation.
                // TODO-HUMAN-REVIEW(parallel-hermit): retained lookup and actual open required.
                // No input bytes, mmap, enumeration, alias or write permission.
                return Ok(());
            }
            OwnedEffect::RequireReadOnlyOpenProof => {
                // This is only the allowed argument shape. The normal open
                // handler must authenticate the actual object/filesystem;
                // no path or catch-all descriptor type is proof here.
                return Ok(());
            }
            OwnedEffect::RequireFreshCreateEligibility => {
                // Derived from the real scheduler/task/file-table state,
                // before the native O_EXCL create; Mint checks it again.
                return crate::tool_global::owned_file_prepare_create(guest).await;
            }
            // AUTONOMOUS-BOT-IMPLEMENTED: ordered regular-object metadata.
            OwnedEffect::RequireMetadataGrant => {
                return crate::parallel_metadata::check_shape(*call);
            }
            OwnedEffect::BaseProfile => {}
        }
    }
    base_profile(
        guest.thread_state(),
        guest.config(),
        number,
        &args,
        sole_scheduler_owner,
    )
}

/// The existing private-process profile, shared by production dispatch and
/// row controls. Falling through the owned fence still executes this check.
fn base_profile<T>(
    state: &crate::ThreadState<T>,
    config: &Config,
    number: Sysno,
    args: &SyscallArgs,
    sole_scheduler_owner: bool,
) -> Result<(), reverie::Error> {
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
        // AUTONOMOUS-BOT-IMPLEMENTED: existing virtual sysinfo fields only.
        // No host query, native effect grant, or change to clock publication.
        | Sysno::sysinfo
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
        // The existing handler keeps self STACK changes entirely virtual;
        // this does not authorize physical CPU timers or another process.
        Sysno::prlimit64 => {
            args.arg2 == 0
                || (config.parallel_owned_files()
                    && startup_stack_limit(args.arg0 as i32, args.arg1 as u32))
        }
        Sysno::rseq => config.panic_on_unsupported_syscalls,
        Sysno::clock_gettime => matches!(
            args.arg0 as i32,
            libc::CLOCK_MONOTONIC | libc::CLOCK_REALTIME
        ),
        Sysno::gettimeofday | Sysno::time => true,
        Sysno::pipe => true,
        Sysno::pipe2 => args.arg1 as i32 & !libc::O_CLOEXEC == 0,
        Sysno::read | Sysno::readv => pipe(state, args.arg0 as i32, true),
        Sysno::write | Sysno::writev => {
            pipe(state, args.arg0 as i32, false)
                || output_after_join(state, args.arg0 as i32, sole_scheduler_owner)
        }
        Sysno::close => pipe(state, args.arg0 as i32, false),
        Sysno::fork => default_child_signal(state),
        Sysno::clone => {
            let flags = args.arg0 as u64;
            let allowed =
                libc::CLONE_CHILD_SETTID as u64 | libc::CLONE_CHILD_CLEARTID as u64 | 0xff;
            flags & !allowed == 0
                && flags & 0xff == libc::SIGCHLD as u64
                && default_child_signal(state)
        }
        Sysno::wait4 => args.arg2 == 0 && default_child_signal(state),
        // Candidate action targets only. The real copied action is checked
        // in handle_rt_sigaction, preserving size/pointer error precedence.
        Sysno::rt_sigaction => {
            args.arg1 == 0
                || (config.parallel_owned_files() && startup_sigaction_target(args.arg0 as i32))
        }
        // Mask mutations remain excluded; these are queries only.
        Sysno::rt_sigprocmask => args.arg1 == 0,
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

    fn effect_args(values: [usize; 6]) -> SyscallArgs {
        SyscallArgs::new(
            values[0], values[1], values[2], values[3], values[4], values[5],
        )
    }

    fn owned_access(outstanding: bool) -> OwnedAccess {
        OwnedAccess {
            outstanding,
            owns: false,
            leased: false,
            fd_type: Some(FdType::Regular),
            guest_held: false,
        }
    }

    fn profile_state() -> (Config, crate::ThreadState<()>) {
        let config = Config::default();
        let mut state = crate::ThreadState::new(DetTid::from_raw(3), &config, ());
        state.signal_shadow = Some(crate::signal_state::SignalShadow::seeded(0, 0));
        state
            .add_fd(10, reverie::syscalls::OFlag::O_RDWR, FdType::Regular, None)
            .unwrap();
        state
            .add_fd(11, reverie::syscalls::OFlag::O_RDWR, FdType::Pipe, None)
            .unwrap();
        state.with_detfd(11, |fd| fd.set_guest_held()).unwrap();
        (config, state)
    }

    fn assert_owned_refused(number: Sysno, args: &SyscallArgs, access: OwnedAccess) {
        assert_eq!(
            classify_owned_effect(number, args, access),
            OwnedEffect::Refuse,
            "{number}"
        );
        assert_eq!(
            owned_effect_refusal(number).to_string(),
            format!(
                "logical-frontier-effect-unsupported: {number}: logical-owned-file-observer-alias-or-ungranted-effect"
            )
        );
    }

    #[test]
    fn directory_open_dispatch_requires_a_separate_proof() {
        for outstanding in [false, true] {
            for flags in [
                libc::O_DIRECTORY,
                libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            ] {
                let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0, 0, 0]);
                assert_eq!(
                    classify_owned_effect(Sysno::openat, &args, owned_access(outstanding)),
                    OwnedEffect::RequireDirectoryOpenProof
                );
                assert_eq!(
                    retained_input(Sysno::openat, &args, owned_access(outstanding), false),
                    None
                );
                #[cfg(target_arch = "x86_64")]
                assert_eq!(
                    classify_owned_effect(
                        Sysno::open,
                        &effect_args([0x1234, flags as usize, 0, 0, 0, 0]),
                        owned_access(outstanding)
                    ),
                    OwnedEffect::RequireDirectoryOpenProof
                );
            }
        }
    }

    #[test]
    fn retained_input_dispatch_never_admits_an_unproved_or_owned_descriptor() {
        let args = effect_args([3, 0x1000, 8, 0, 0, 0]);
        for number in [Sysno::read, Sysno::pread64, Sysno::close] {
            assert_eq!(
                retained_input(number, &args, owned_access(true), false),
                None
            );
            assert_eq!(
                retained_input(number, &args, owned_access(false), true),
                None
            );
            let mut owned = owned_access(true);
            owned.leased = true;
            assert_eq!(retained_input(number, &args, owned, true), None);
            assert_eq!(
                retained_input(number, &args, owned_access(true), true),
                Some(RetainedInput::Descriptor(3))
            );
        }
        for flags in [
            libc::MAP_SHARED,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            libc::MAP_PRIVATE | libc::MAP_SHARED,
        ] {
            let args = effect_args([0, 4096, 1, flags as usize, 3, 0]);
            assert_eq!(
                retained_input(Sysno::mmap, &args, owned_access(true), true),
                None
            );
        }
        let args = effect_args([0, 4096, 1, libc::MAP_PRIVATE as usize, 3, 0]);
        assert_eq!(
            retained_input(Sysno::mmap, &args, owned_access(true), true),
            Some(RetainedInput::Descriptor(3))
        );
        let args = effect_args([
            libc::AT_FDCWD as usize,
            0x1000,
            libc::O_CLOEXEC as usize,
            0,
            0,
            0,
        ]);
        assert_eq!(
            retained_input(Sysno::openat, &args, owned_access(true), false),
            Some(RetainedInput::Opening)
        );
        let args = SyscallArgs {
            arg2: libc::O_RDWR as usize,
            ..args
        };
        assert_eq!(
            retained_input(Sysno::openat, &args, owned_access(true), true),
            None
        );
    }

    #[test]
    fn owned_readonly_open_requires_proof_and_no_outstanding_lease() {
        for flags in [
            libc::O_RDONLY,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_LARGEFILE,
        ] {
            let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0, 0, 0]);
            assert_eq!(
                classify_owned_effect(Sysno::openat, &args, owned_access(false)),
                OwnedEffect::RequireReadOnlyOpenProof
            );
            assert_owned_refused(Sysno::openat, &args, owned_access(true));
        }
        for flags in [
            libc::O_RDWR,
            libc::O_WRONLY,
            libc::O_RDONLY | libc::O_PATH,
            libc::O_RDONLY | libc::O_CREAT,
            libc::O_RDONLY | libc::O_TRUNC,
        ] {
            let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0, 0, 0]);
            for outstanding in [false, true] {
                assert_owned_refused(Sysno::openat, &args, owned_access(outstanding));
            }
        }
    }

    #[test]
    fn owned_fresh_create_requires_runtime_eligibility_before_effect() {
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY;
        let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0o600, 0, 0]);
        for outstanding in [false, true] {
            // This result is deliberately not Allow. The production caller
            // must obtain eligibility from the actual scheduler before open.
            assert_eq!(
                classify_owned_effect(Sysno::openat, &args, owned_access(outstanding)),
                OwnedEffect::RequireFreshCreateEligibility
            );
        }
        let nonexclusive = SyscallArgs {
            arg2: (flags & !libc::O_EXCL) as usize,
            ..args
        };
        assert_owned_refused(Sysno::openat, &nonexclusive, owned_access(false));
    }

    fn assert_exclusive_create_mode_requires_eligibility(mode: i32) {
        for extra in [0, libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_LARGEFILE] {
            let flags = libc::O_CREAT | libc::O_EXCL | mode | extra;
            let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0o600, 0, 0]);
            for outstanding in [false, true] {
                assert_eq!(
                    classify_owned_effect(Sysno::openat, &args, owned_access(outstanding)),
                    OwnedEffect::RequireFreshCreateEligibility,
                    "exclusive create access mode {mode}, flags {flags:#x}, outstanding {outstanding}"
                );
            }
            let nonexclusive = SyscallArgs {
                arg2: (flags & !libc::O_EXCL) as usize,
                ..args
            };
            assert_owned_refused(Sysno::openat, &nonexclusive, owned_access(false));
        }
    }

    #[test]
    fn owned_readonly_exclusive_create_requires_runtime_eligibility_before_effect() {
        assert_exclusive_create_mode_requires_eligibility(libc::O_RDONLY);
    }

    #[test]
    fn owned_readwrite_exclusive_create_requires_runtime_eligibility_before_effect() {
        assert_exclusive_create_mode_requires_eligibility(libc::O_RDWR);
    }

    #[test]
    fn owned_exclusive_create_refuses_invalid_access_mode() {
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_RDWR;
        let args = effect_args([libc::AT_FDCWD as usize, 0x1234, flags as usize, 0o600, 0, 0]);
        for outstanding in [false, true] {
            assert_owned_refused(Sysno::openat, &args, owned_access(outstanding));
        }
    }

    #[test]
    fn owned_fresh_file_read_refuses_before_input_proof() {
        let (_, state) = profile_state();
        let args = effect_args([10, 0x1234, 32, 0, 0, 0]);
        assert_owned_refused(
            Sysno::read,
            &args,
            OwnedAccess::from_state(&state, 10, true, true, true),
        );
    }

    #[test]
    fn owned_fresh_file_pread_refuses_before_input_proof() {
        let (_, state) = profile_state();
        let args = effect_args([10, 0x1234, 32, 0, 0, 0]);
        assert_owned_refused(
            Sysno::pread64,
            &args,
            OwnedAccess::from_state(&state, 10, true, true, true),
        );
    }

    #[test]
    fn owned_fresh_file_mmap_refuses_before_input_proof() {
        let (_, state) = profile_state();
        let args = effect_args([
            0,
            4096,
            libc::PROT_READ as usize,
            libc::MAP_PRIVATE as usize,
            10,
            0,
        ]);
        assert_owned_refused(
            Sysno::mmap,
            &args,
            OwnedAccess::from_state(&state, 10, true, true, true),
        );
    }

    #[test]
    fn owned_reads_require_actual_input_proof_except_guest_held_pipe() {
        let args = effect_args([10, 0x1234, 32, 0, 0, 0]);
        for number in [Sysno::read, Sysno::pread64] {
            for fd_type in [Some(FdType::Regular), Some(FdType::Socket), None] {
                let access = OwnedAccess {
                    fd_type,
                    ..owned_access(false)
                };
                assert_eq!(
                    classify_owned_effect(number, &args, access),
                    OwnedEffect::RequireInputFd(10)
                );
                assert_owned_refused(
                    number,
                    &args,
                    OwnedAccess {
                        outstanding: true,
                        ..access
                    },
                );
            }
        }
        let (_, state) = profile_state();
        let pipe_args = SyscallArgs { arg0: 11, ..args };
        for outstanding in [false, true] {
            let access = OwnedAccess::from_state(&state, 11, outstanding, false, false);
            assert_eq!(
                classify_owned_effect(Sysno::read, &pipe_args, access),
                OwnedEffect::Allow
            );
        }
        state.with_detfd(11, |fd| fd.clear_guest_held()).unwrap();
        assert_eq!(
            classify_owned_effect(
                Sysno::read,
                &pipe_args,
                OwnedAccess::from_state(&state, 11, false, false, false)
            ),
            OwnedEffect::RequireInputFd(11)
        );
        assert_owned_refused(
            Sysno::read,
            &pipe_args,
            OwnedAccess::from_state(&state, 11, true, false, false),
        );
    }

    #[test]
    fn owned_file_mmap_requires_private_input_proof_and_no_lease() {
        let args = effect_args([
            0,
            4096,
            libc::PROT_READ as usize,
            libc::MAP_PRIVATE as usize,
            10,
            0,
        ]);
        assert_eq!(
            classify_owned_effect(Sysno::mmap, &args, owned_access(false)),
            OwnedEffect::RequireInputFd(10)
        );
        assert_owned_refused(Sysno::mmap, &args, owned_access(true));
        for flags in [0, libc::MAP_SHARED, libc::MAP_SHARED | libc::MAP_PRIVATE] {
            let args = SyscallArgs {
                arg3: flags as usize,
                ..args
            };
            for outstanding in [false, true] {
                assert_owned_refused(Sysno::mmap, &args, owned_access(outstanding));
            }
        }
        let (config, state) = profile_state();
        for outstanding in [false, true] {
            let private = SyscallArgs {
                arg3: (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE) as usize,
                ..args
            };
            assert_eq!(
                classify_owned_effect(Sysno::mmap, &private, owned_access(outstanding)),
                OwnedEffect::BaseProfile
            );
            base_profile(&state, &config, Sysno::mmap, &private, false).unwrap();
            let shared = SyscallArgs {
                arg3: (libc::MAP_ANONYMOUS | libc::MAP_SHARED) as usize,
                ..args
            };
            assert_eq!(
                classify_owned_effect(Sysno::mmap, &shared, owned_access(outstanding)),
                OwnedEffect::BaseProfile
            );
            assert!(base_profile(&state, &config, Sysno::mmap, &shared, false).is_err());
        }
    }

    #[test]
    fn owned_close_distinguishes_leases_inputs_pipes_and_unknown_fds() {
        let args = effect_args([10, 0, 0, 0, 0, 0]);
        let (_, state) = profile_state();
        assert_eq!(
            classify_owned_effect(
                Sysno::close,
                &args,
                OwnedAccess::from_state(&state, 10, false, false, false)
            ),
            OwnedEffect::Allow
        );
        assert_owned_refused(
            Sysno::close,
            &args,
            OwnedAccess::from_state(&state, 10, true, false, false),
        );
        assert_eq!(
            classify_owned_effect(
                Sysno::close,
                &args,
                OwnedAccess::from_state(&state, 10, true, true, true)
            ),
            OwnedEffect::Allow
        );
        for outstanding in [false, true] {
            let pipe_args = SyscallArgs { arg0: 11, ..args };
            assert_eq!(
                classify_owned_effect(
                    Sysno::close,
                    &pipe_args,
                    OwnedAccess::from_state(&state, 11, outstanding, false, false)
                ),
                OwnedEffect::Allow
            );
            let unknown_args = SyscallArgs { arg0: 99, ..args };
            assert_owned_refused(
                Sysno::close,
                &unknown_args,
                OwnedAccess::from_state(&state, 99, outstanding, false, false),
            );
        }
    }

    #[test]
    fn sysinfo_uses_the_existing_virtual_model_with_or_without_owned_files() {
        let (config, state) = profile_state();
        for outstanding in [false, true] {
            for address in [0, 1, 0x1234] {
                let args = effect_args([address, 0, 0, 0, 0, 0]);
                assert_eq!(
                    classify_owned_effect(Sysno::sysinfo, &args, owned_access(outstanding)),
                    OwnedEffect::BaseProfile,
                    "sysinfo stays on the ordered model handler, never a native file grant"
                );
                base_profile(&state, &config, Sysno::sysinfo, &args, false).unwrap();
                // Admission does not classify pointers. The model handler retains
                // its EFAULT behavior; the raw syscall runtime control tests it.
                for host_observer in [Sysno::syslog, Sysno::perf_event_open] {
                    assert!(
                        base_profile(&state, &config, host_observer, &args, false).is_err(),
                        "admitting virtual sysinfo must not admit other host observers"
                    );
                }
            }
        }
    }

    #[test]
    fn owned_metadata_requires_grant_and_readlink_stays_refused() {
        let args = effect_args([10, 0x1234, 32, 0, 0, 0]);
        let (config, state) = profile_state();
        for number in [Sysno::readlink, Sysno::readlinkat] {
            assert_eq!(
                classify_owned_effect(number, &args, owned_access(false)),
                OwnedEffect::BaseProfile
            );
            base_profile(&state, &config, number, &args, false).unwrap();
            assert_owned_refused(number, &args, owned_access(true));
        }
        for number in [Sysno::fstat, Sysno::newfstatat, Sysno::statx] {
            assert_eq!(
                classify_owned_effect(number, &args, owned_access(false)),
                OwnedEffect::BaseProfile
            );
            base_profile(&state, &config, number, &args, false).unwrap();
            assert_eq!(
                classify_owned_effect(number, &args, owned_access(true)),
                OwnedEffect::RequireMetadataGrant,
                "metadata cannot dispatch without an object grant"
            );
        }
        #[cfg(target_arch = "x86_64")]
        for number in [Sysno::stat, Sysno::lstat] {
            assert_eq!(
                classify_owned_effect(number, &args, owned_access(true)),
                OwnedEffect::RequireMetadataGrant
            );
            assert!(
                base_profile(&state, &config, number, &args, false).is_err(),
                "no-lease legacy profile unchanged"
            );
        }
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(
                classify_owned_effect(Sysno::access, &args, owned_access(false)),
                OwnedEffect::Allow
            );
            assert_owned_refused(Sysno::access, &args, owned_access(true));
        }
    }

    #[test]
    fn owned_fork_and_clone_refuse_the_owner_but_keep_base_child_policy() {
        let (config, mut state) = profile_state();
        for number in [Sysno::fork, Sysno::clone] {
            let args = effect_args([libc::SIGCHLD as usize, 0, 0, 0, 0, 0]);
            for outstanding in [false, true] {
                assert_eq!(
                    classify_owned_effect(number, &args, owned_access(outstanding)),
                    OwnedEffect::BaseProfile
                );
                base_profile(&state, &config, number, &args, false).unwrap();
            }
            assert_owned_refused(
                number,
                &args,
                OwnedAccess {
                    owns: true,
                    ..owned_access(true)
                },
            );
        }
        let args = effect_args([(libc::SIGCHLD | libc::CLONE_VM) as usize, 0, 0, 0, 0, 0]);
        assert!(base_profile(&state, &config, Sysno::clone, &args, false).is_err());
        state.signal_shadow = None;
        assert!(base_profile(&state, &config, Sysno::fork, &args, false).is_err());
    }

    #[test]
    fn owned_exec_refuses_outstanding_lease_before_base_allow() {
        let args = effect_args([0x1234, 0x5678, 0, 0, 0, 0]);
        let (config, state) = profile_state();
        assert_eq!(
            classify_owned_effect(Sysno::execve, &args, owned_access(false)),
            OwnedEffect::BaseProfile
        );
        base_profile(&state, &config, Sysno::execve, &args, false).unwrap();
        assert_owned_refused(Sysno::execve, &args, owned_access(true));
    }

    #[test]
    fn owned_ungranted_writes_and_unknown_aliases_reach_named_refusals() {
        let args = effect_args([10, 0x1234, 32, 0, 0, 0]);
        let (config, state) = profile_state();
        for leased in [false, true] {
            let access = OwnedAccess::from_state(&state, 10, leased, leased, leased);
            if leased {
                assert_owned_refused(Sysno::write, &args, access);
            } else {
                assert_eq!(
                    classify_owned_effect(Sysno::write, &args, access),
                    OwnedEffect::BaseProfile
                );
                assert_eq!(
                    base_profile(&state, &config, Sysno::write, &args, false)
                        .unwrap_err()
                        .to_string(),
                    "logical-frontier-effect-unsupported: write: outside the initial private-process capability profile"
                );
            }
            for number in [
                Sysno::writev,
                Sysno::pwrite64,
                Sysno::dup,
                Sysno::dup2,
                Sysno::dup3,
                Sysno::fcntl,
                Sysno::lseek,
                Sysno::sendfile,
            ] {
                assert_eq!(
                    classify_owned_effect(number, &args, access),
                    OwnedEffect::BaseProfile,
                    "{number}"
                );
                assert_eq!(
                    base_profile(&state, &config, number, &args, false)
                        .unwrap_err()
                        .to_string(),
                    format!(
                        "logical-frontier-effect-unsupported: {number}: outside the initial private-process capability profile"
                    )
                );
            }
        }
        let pipe_args = SyscallArgs { arg0: 11, ..args };
        for outstanding in [false, true] {
            let access = OwnedAccess::from_state(&state, 11, outstanding, false, false);
            for number in [Sysno::write, Sysno::writev] {
                assert_eq!(
                    classify_owned_effect(number, &pipe_args, access),
                    OwnedEffect::BaseProfile
                );
                base_profile(&state, &config, number, &pipe_args, false).unwrap();
            }
        }
    }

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
    fn startup_sigaction_admits_only_install_targets_and_default_child() {
        for signal in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGPIPE,
            libc::SIGSEGV,
            libc::SIGILL,
            libc::SIGBUS,
            libc::SIGABRT,
            libc::SIGFPE,
        ] {
            assert!(startup_sigaction_target(signal));
            for handler in [libc::SIG_DFL as u64, libc::SIG_IGN as u64, 0x401000] {
                validate_startup_sigaction(signal, handler, libc::SA_RESTART as u64).unwrap();
            }
        }
        assert!(startup_sigaction_target(libc::SIGCHLD));
        for signal in [
            0,
            libc::SIGKILL,
            libc::SIGSTOP,
            libc::SIGTRAP,
            libc::SIGSTKFLT,
            libc::SIGALRM,
            libc::SIGIO,
            libc::SIGURG,
            libc::SIGUSR1,
            64,
            65,
        ] {
            assert!(!startup_sigaction_target(signal));
            assert!(validate_startup_sigaction(signal, libc::SIG_DFL as u64, 0).is_err());
        }
    }

    #[test]
    fn startup_unreported_install_targets_refuse_before_delivery() {
        for signal in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGPIPE,
            libc::SIGSEGV,
            libc::SIGILL,
            libc::SIGBUS,
            libc::SIGABRT,
            libc::SIGFPE,
        ] {
            assert_eq!(
                validate_unreported_startup_signal(signal)
                    .unwrap_err()
                    .to_string(),
                format!("logical-frontier-signal-unsupported: {signal}")
            );
        }
        for signal in [
            libc::SIGCHLD,
            libc::SIGTRAP,
            libc::SIGSTKFLT,
            libc::SIGSTOP,
            libc::SIGALRM,
            libc::SIGIO,
            libc::SIGURG,
        ] {
            // This hook adds no new policy for excluded or reserved targets.
            validate_unreported_startup_signal(signal).unwrap();
        }
    }

    #[test]
    fn startup_sigchld_keeps_default_and_forbids_auto_reap() {
        validate_startup_sigaction(libc::SIGCHLD, libc::SIG_DFL as u64, 0).unwrap();
        validate_startup_sigaction(
            libc::SIGCHLD,
            libc::SIG_DFL as u64,
            libc::SA_NOCLDSTOP as u64,
        )
        .unwrap();
        for (handler, flags) in [
            (libc::SIG_IGN as u64, 0),
            (0x401000, 0),
            (libc::SIG_DFL as u64, libc::SA_NOCLDWAIT as u64),
        ] {
            assert_eq!(
                validate_startup_sigaction(libc::SIGCHLD, handler, flags)
                    .unwrap_err()
                    .to_string(),
                format!(
                    "logical-frontier-effect-unsupported: rt_sigaction: signal={} handler=0x{handler:x} flags=0x{flags:x}: outside startup disposition profile",
                    libc::SIGCHLD
                )
            );
        }
    }

    #[test]
    fn startup_prlimit_mutation_is_only_self_stack() {
        let stack = reverie::syscalls::linux_abi::RLIMIT_STACK;
        assert!(startup_stack_limit(0, stack));
        for pid in [-1, 1, 5] {
            assert!(!startup_stack_limit(pid, stack));
        }
        for resource in [
            reverie::syscalls::linux_abi::RLIMIT_CPU,
            reverie::syscalls::linux_abi::RLIMIT_NOFILE,
            reverie::syscalls::linux_abi::RLIMIT_CORE,
            u32::MAX,
        ] {
            assert!(!startup_stack_limit(0, resource));
        }
    }

    #[test]
    fn startup_ioctl_requests_are_narrow_and_kernel_sized() {
        for command in [0x5401, 0x540f, 0xdead_beef_0000_5401usize] {
            assert!(startup_ioctl_command(command));
        }
        for command in [0, 0x5402, 0x5405, 0x5410, 0x5413, 0x541b, usize::MAX] {
            assert!(!startup_ioctl_command(command));
        }
    }

    #[test]
    fn ioctl_refusal_keeps_exact_fd_and_request() {
        assert_eq!(
            ioctl_refusal(-7, 0xdead_beef_0000_5413, "unknown").to_string(),
            "logical-frontier-effect-unsupported: ioctl: fd=-7 request=0x00005413 raw-request=0xdeadbeef00005413: unknown"
        );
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
    #[test]
    fn permission_context_mutations_stay_outside_the_closed_profile() {
        let (config, state) = profile_state();
        let args = effect_args([0; 6]);
        for number in [
            Sysno::setuid,
            Sysno::setgid,
            Sysno::setreuid,
            Sysno::setregid,
            Sysno::setresuid,
            Sysno::setresgid,
            Sysno::setfsuid,
            Sysno::setfsgid,
            Sysno::setgroups,
            Sysno::capset,
            Sysno::prctl,
            Sysno::unshare,
            Sysno::setns,
            Sysno::mount,
            Sysno::umount2,
            Sysno::pivot_root,
            Sysno::chdir,
            Sysno::fchdir,
            Sysno::chroot,
            Sysno::chmod,
            Sysno::fchmod,
            Sysno::fchmodat,
            Sysno::chown,
            Sysno::fchown,
            Sysno::fchownat,
            Sysno::lchown,
            Sysno::setxattr,
            Sysno::lsetxattr,
            Sysno::fsetxattr,
            Sysno::removexattr,
            Sysno::lremovexattr,
            Sysno::fremovexattr,
            Sysno::umask,
            Sysno::link,
            Sysno::linkat,
            Sysno::unlink,
            Sysno::unlinkat,
            Sysno::rename,
            Sysno::renameat,
            Sysno::renameat2,
            Sysno::symlink,
            Sysno::symlinkat,
        ] {
            assert!(
                base_profile(&state, &config, number, &args, false).is_err(),
                "{number}"
            );
        }
        let clone_fs = effect_args([(libc::CLONE_FS | libc::SIGCHLD) as usize, 0, 0, 0, 0, 0]);
        assert!(base_profile(&state, &config, Sysno::clone, &clone_fs, false).is_err());
        assert_owned_refused(Sysno::execve, &args, owned_access(true));
    }

    #[test]
    fn missing_metadata_namespace_mutations_keep_the_exact_default_refusal() {
        let (config, state) = profile_state();
        // Unit coverage of the production dispatch predicates. The bind row
        // covers every socket address, including a pathname AF_UNIX address;
        // it is not a runtime socket-creation witness.
        for (number, values) in [
            (Sysno::mkdir, [0x1000, 0o700, 0, 0, 0, 0]),
            (
                Sysno::mkdirat,
                [libc::AT_FDCWD as usize, 0x1000, 0o700, 0, 0, 0],
            ),
            (Sysno::rmdir, [0x1000, 0, 0, 0, 0, 0]),
            (Sysno::mknod, [0x1000, 0o10600, 0, 0, 0, 0]),
            (
                Sysno::mknodat,
                [libc::AT_FDCWD as usize, 0x1000, 0o10600, 0, 0, 0],
            ),
            (Sysno::bind, [10, 0x1000, 110, 0, 0, 0]),
        ] {
            let args = effect_args(values);
            for outstanding in [false, true] {
                assert_eq!(
                    classify_owned_effect(number, &args, owned_access(outstanding)),
                    OwnedEffect::BaseProfile,
                    "MISSING-META-NAMESPACE-DENY: namespace mutations cannot acquire an owned grant"
                );
                assert_eq!(
                    base_profile(&state, &config, number, &args, false)
                        .err()
                        .map(|error| error.to_string()),
                    Some(format!(
                        "logical-frontier-effect-unsupported: {number}: outside the initial private-process capability profile"
                    )),
                    "MISSING-META-NAMESPACE-DENY: every mutation keeps its precise refusal"
                );
            }
        }
    }
}
