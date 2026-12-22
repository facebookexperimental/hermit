/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use procfs::process::Process;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::run_mode::RunMode;
use crate::tool_global::thread_observe_time;
use crate::tool_local::ResourceLimit;
use crate::r#unsafe::GuestCopies;
use crate::r#unsafe::ReportedUsage;
use crate::r#unsafe::write_rusage;

// Linux exposes USER_HZ, not the kernel's configurable scheduler HZ, through times(2).
const CLOCK_TICKS_PER_SECOND: u64 = 100;
const NANOS_PER_CLOCK_TICK: u64 = 1_000_000_000 / CLOCK_TICKS_PER_SECOND;

/// `duration` in clock ticks (`USER_HZ`), truncated, as Linux's
/// `nsec_to_clock_t` converts the CPU times `times(2)` and a process's `stat`
/// report (kernel/time/time.c:733-736 at v6.16).
pub(crate) fn clock_ticks(duration: crate::types::LogicalTime) -> u64 {
    duration.as_nanos() / NANOS_PER_CLOCK_TICK
}

fn clock_t_from_ticks(ticks: u64) -> libc::clock_t {
    ticks as libc::clock_t
}

const NANOS_PER_SECOND: u64 = 1_000_000_000;
const NANOS_PER_MICROSECOND: u64 = 1_000;

/// Render a logical CPU duration as the `timeval` `getrusage(2)` reports.
///
/// Linux truncates rusage CPU times to microsecond granularity, so the sub-microsecond
/// remainder of the logical duration is discarded rather than rounded. Truncation (not
/// rounding) is what keeps the value monotonic: a duration that grows by less than a
/// microsecond must never make the reported total go backwards, and rounding-to-nearest
/// on a shrinking remainder can do exactly that.
fn timeval_from_logical(duration: crate::types::LogicalTime) -> libc::timeval {
    let nanos = duration.as_nanos();
    libc::timeval {
        tv_sec: (nanos / NANOS_PER_SECOND) as libc::time_t,
        tv_usec: ((nanos % NANOS_PER_SECOND) / NANOS_PER_MICROSECOND) as libc::suseconds_t,
    }
}

/// A virtual time as the time since the run's virtual boot instant, which is
/// `offset_seconds` (`--sysinfo-uptime-offset`, 120 by default) before the
/// run's epoch, where the first guest task starts. It is the one projection
/// of Detcore's virtual clock that `/proc/uptime` prints
/// ([`Self::proc_uptime_field`]), that a task's `stat` shows as its start
/// time (field 22, `procfs::task_stat::TaskStat::start_ticks`,
/// [`Self::stat_ticks`]) and that `times(2)` returns
/// ([`Self::clock_t_ticks`]), so the three agree tick for tick wherever
/// field 22 can hold the ticks; `/proc/stat`'s `btime` names the same
/// instant ([`procfs_boot_time_seconds`]). Field 22 and `times(2)` part only
/// past field 22's range, an offset above `u64::MAX / 100` seconds: field 22
/// is unsigned and is refused there, where `times(2)` wraps as `clock_t`
/// does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VirtualUptime {
    /// The whole seconds from the virtual boot instant to the epoch.
    pub(crate) offset_seconds: u64,
    /// The clock ticks (`USER_HZ`, so centiseconds) from the epoch to the
    /// time, truncated, as Linux's `nsec_to_clock_t` truncates
    /// (kernel/time/time.c:733-736 at v6.16). The offset is whole seconds,
    /// so with it this is the truncation of the whole time since the virtual
    /// boot. A first read's snapshot carries this alone
    /// (`Detcore::first_read_uptime`): the offset is fixed for the run.
    pub(crate) elapsed_ticks: u64,
}

impl VirtualUptime {
    /// `time` since the virtual boot, `boot` being the run's epoch: the
    /// elapsed time is subtracted before it is truncated, so a fractional
    /// epoch never makes a run look a tick older than it is.
    pub(crate) fn at(
        time: crate::types::LogicalTime,
        boot: crate::types::LogicalTime,
        offset_seconds: u64,
    ) -> Self {
        Self {
            offset_seconds,
            elapsed_ticks: clock_ticks(time - boot),
        }
    }

    /// In clock ticks, what `times(2)` returns at this time: the offset
    /// multiplies and adds with wrapping, as `clock_t` arithmetic does in
    /// Linux, and the caller casts the sum to `clock_t`
    /// (`logical_clock_ticks`). Only `times(2)` wraps: a task's start time in
    /// its `stat` is unsigned and never wraps ([`Self::stat_ticks`]).
    pub(crate) fn clock_t_ticks(self) -> u64 {
        self.offset_seconds
            .wrapping_mul(CLOCK_TICKS_PER_SECOND)
            .wrapping_add(self.elapsed_ticks)
    }

    /// A task's start time as its `stat` shows it (field 22), for a task that
    /// started at this time: the clock ticks since the virtual boot, the
    /// ticks `/proc/uptime` prints as seconds and two digits
    /// ([`Self::proc_uptime_field`]), as the `unsigned long long` Linux's
    /// `do_task_stat` prints with `%llu` (fs/proc/array.c:586-587 at v6.16),
    /// which does not wrap. `None` where they exceed `u64::MAX`: past an
    /// offset of `u64::MAX / 100` seconds (184,467,440,737,095,516 s), which
    /// no Linux uptime reaches (CLOCK_BOOTTIME counts signed 64-bit
    /// nanoseconds, about 292 years) but `--sysinfo-uptime-offset` accepts.
    /// The caller refuses such a start (`Detcore::stat_start_ticks`) rather
    /// than show a wrapped one.
    pub(crate) fn stat_ticks(self) -> Option<u64> {
        self.offset_seconds
            .checked_mul(CLOCK_TICKS_PER_SECOND)?
            .checked_add(self.elapsed_ticks)
    }

    /// The whole seconds since the virtual boot: `/proc/uptime`'s integer
    /// part, and the uptime `/proc/stat`'s CPU columns count.
    pub(crate) fn whole_seconds(self) -> u64 {
        self.offset_seconds + self.elapsed_ticks / CLOCK_TICKS_PER_SECOND
    }

    /// `/proc/uptime`'s first field as Linux's `uptime_proc_show` prints it
    /// (fs/proc/uptime.c:33-35 at v6.16): the whole seconds, a point, and two
    /// digits of truncated centiseconds (`uptime.tv_nsec / (NSEC_PER_SEC /
    /// 100)`). A clock tick is a centisecond, so the digits are the elapsed
    /// ticks past the last whole second.
    pub(crate) fn proc_uptime_field(self) -> String {
        format!(
            "{}.{:02}",
            self.whole_seconds(),
            self.elapsed_ticks % CLOCK_TICKS_PER_SECOND
        )
    }
}

fn logical_clock_ticks(
    now: crate::types::LogicalTime,
    boot: crate::types::LogicalTime,
    uptime_offset_seconds: u64,
) -> libc::clock_t {
    clock_t_from_ticks(VirtualUptime::at(now, boot, uptime_offset_seconds).clock_t_ticks())
}

/// Project elapsed logical time into Linux's integer `sysinfo(2)` uptime.
///
/// Linux rounds a positive fractional boottime up to the next second. Subtract
/// the exact internal epoch first so its calendar fraction cannot affect the
/// result. This projection does not alter the underlying logical clock.
fn sysinfo_uptime_seconds(
    now: crate::types::LogicalTime,
    epoch: crate::types::LogicalTime,
    uptime_offset_seconds: u64,
) -> Result<u64, Error> {
    let now_ns = now.as_nanos();
    let epoch_ns = epoch.as_nanos();
    let elapsed_ns = now_ns.checked_sub(epoch_ns).ok_or_else(|| {
        Error::Tool(anyhow::anyhow!(
            "sysinfo observed logical time {now_ns} ns before epoch {epoch_ns} ns"
        ))
    })?;
    // Divide before rounding: adding NANOS_PER_SECOND - 1 to elapsed_ns can
    // overflow. The rounded quotient of any u64 nanosecond duration fits u64.
    let seconds =
        elapsed_ns / NANOS_PER_SECOND + u64::from(!elapsed_ns.is_multiple_of(NANOS_PER_SECOND));
    // Config accepts the full u64 offset; preserve its existing release-build
    // wrapping extension, including the subsequent SysInfo -> c_long ABI cast.
    // Ordinary Linux uptime semantics apply within the nonnegative c_long range.
    Ok(uptime_offset_seconds.wrapping_add(seconds))
}

/// Render `/proc/stat`'s `btime` from the logical boot instant.
///
/// Linux's `show_stat` prints the seconds of `getboottime64`, a fixed instant
/// that moves only when the realtime clock or time-namespace offset changes.
/// Derive it from the boot instant itself, never as `floor(now) - uptime`: for
/// a fractional boot those two floors round independently, so ordinary
/// elapsed time would move `btime` back and forth by one second.
///
/// Config accepts every u64 offset, and an offset above `i64::MAX` can still
/// place the boot instant inside time64_t. Subtract in i128, where every such
/// difference is exact, and range-check only the result. `None` means the
/// boot instant itself precedes `i64::MIN` seconds.
fn procfs_boot_time_seconds(
    boot: crate::types::LogicalTime,
    uptime_offset_seconds: u64,
) -> Option<i64> {
    i64::try_from(i128::from(boot.as_secs()) - i128::from(uptime_offset_seconds)).ok()
}

fn prlimit_targets_current_process(
    target_pid: i32,
    deterministic_pid: Option<i32>,
    physical_pid: i32,
) -> bool {
    target_pid == 0 || target_pid == deterministic_pid.unwrap_or(physical_pid)
}

fn validate_resource_limit_mutation(
    resource: u32,
    previous: ResourceLimit,
    requested: ResourceLimit,
) -> Result<(), Errno> {
    if requested.current > requested.maximum {
        return Err(Errno::EINVAL);
    }
    // Linux accepts an exact no-op for every valid resource, including limits
    // that an unprivileged process could not otherwise change. Recognize that
    // case before applying Detcore's narrower virtual-mutation policy.
    if requested == previous {
        return Ok(());
    }
    // CORE is virtual compatibility state too: changing it cannot enable host
    // core dumps, while Linux sanitizers routinely lower its soft limit.
    if resource != reverie::syscalls::linux_abi::RLIMIT_STACK
        && resource != reverie::syscalls::linux_abi::RLIMIT_NOFILE
        && resource != reverie::syscalls::linux_abi::RLIMIT_CORE
    {
        return Err(Errno::EPERM);
    }
    if requested.maximum > previous.maximum {
        return Err(Errno::EPERM);
    }
    Ok(())
}

/// On an in-guest run's default route
/// (`Config::in_guest_refuses_host_timed_producers`), a WARN for a change to
/// `RLIMIT_CPU` refused with `errno` EPERM (as it is on every backend: the
/// limit is virtual, [`validate_resource_limit_mutation`]): a physical CPU-time
/// limit would send SIGXCPU at a moment host CPU time decides, a host-timed
/// producer A5 step 3c refuses there by name. Nothing on any other backend,
/// for another resource, or for another errno (EINVAL, for a soft limit above
/// the hard one, comes first and arms nothing).
fn warn_refused_cpu_limit<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &G,
    call: &str,
    resource: u32,
    errno: Errno,
) {
    if resource == reverie::syscalls::linux_abi::RLIMIT_CPU
        && errno == Errno::EPERM
        && guest.config().in_guest_refuses_host_timed_producers
    {
        tracing::warn!(
            "{}",
            crate::host_timed_producers::rlimit_cpu_refused_warning(
                call,
                guest.thread_state().dettid.as_raw(),
            )
        );
    }
}

/// The record of a resource-limit read that a loader served before post-exec
/// ([`crate::random::EarlyRequest::LimitRead`]), emitted by post-exec. It is
/// the record [`Detcore::handle_prlimit64`] emits for the same read, from the
/// same module; a `getrlimit` read records nothing, as in `handle_getrlimit`.
pub(crate) fn record_early_limit_read(
    call: crate::random::LimitReadCall,
    resource: u32,
    current: u64,
    maximum: u64,
) {
    if let crate::random::LimitReadCall::Prlimit64 { pid } = call {
        crate::detlog!(
            "prlimit64: pid={pid}, resource={resource}, mutation=false, old={current}:{maximum}"
        );
    }
}

impl<T: RunMode> Detcore<T> {
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#663)
    /// Return one deterministic process resource limit through the legacy ABI.
    pub async fn handle_getrlimit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getrlimit,
    ) -> Result<i64, Error> {
        let resource = u32::try_from(call.resource()).map_err(|_| Errno::EINVAL)?;
        let address = call.rlim().ok_or(Errno::EFAULT)?;
        let limit = guest
            .thread_state()
            .resource_limits
            .lock()
            .expect("resource limits mutex poisoned")
            .get(resource)
            .ok_or(Errno::EINVAL)?;
        let result = libc::rlimit {
            rlim_cur: limit.current,
            rlim_max: limit.maximum,
        };
        guest.memory().write_plain(address, &result)?;
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#663)
    /// Update one virtual process resource limit through the legacy ABI.
    pub async fn handle_setrlimit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Setrlimit,
    ) -> Result<i64, Error> {
        let resource = u32::try_from(call.resource()).map_err(|_| Errno::EINVAL)?;
        let address = call.rlim().ok_or(Errno::EFAULT)?;
        let requested: libc::rlimit = guest.memory().read_plain(address)?;
        let requested = ResourceLimit {
            current: requested.rlim_cur,
            maximum: requested.rlim_max,
        };
        let resource_limits = guest.thread_state().resource_limits.clone();
        let previous = {
            let mut limits = resource_limits
                .lock()
                .expect("resource limits mutex poisoned");
            let previous = limits.get(resource).ok_or(Errno::EINVAL)?;
            validate_resource_limit_mutation(resource, previous, requested).inspect_err(
                |errno| warn_refused_cpu_limit(guest, "setrlimit", resource, *errno),
            )?;
            if requested != previous {
                limits.set(resource, requested);
            }
            previous
        };
        self.publish_rss_limit(guest, resource, previous, requested)
            .await;
        Ok(0)
    }

    /// Tell Detcore's process table a process's new soft `RLIMIT_RSS`
    /// (`Scheduler::set_rss_limit`), which a rendered `/proc/<pid>/stat` shows
    /// whoever reads it (field 25): after a `setrlimit` or `prlimit64` of the
    /// caller's own process changed it from `previous` to `requested`.
    // The syscall resource argument is unsigned; libc exposes RLIMIT_RSS as
    // u32 on GNU and i32 on musl, with the same nonnegative Linux value.
    #[allow(clippy::unnecessary_cast)]
    async fn publish_rss_limit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        resource: u32,
        previous: ResourceLimit,
        requested: ResourceLimit,
    ) {
        if resource == libc::RLIMIT_RSS as u32 && requested.current != previous.current {
            let process = self.own_detpid(guest);
            crate::tool_global::set_rss_limit(guest, process, requested.current).await;
        }
    }

    /// Virtualize `prlimit64(2)` for the current guest process.
    ///
    /// Queries return process-local deterministic values. Exact no-op updates
    /// succeed for every valid resource, as on Linux. Changes are kept virtual
    /// and restricted to limits that do not grant access to host resources or
    /// affect host scheduling. Accepted changes update only guest-observable
    /// compatibility state; they are not a sandbox boundary and do not ask the
    /// host kernel to enforce the virtual limit.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#534)
    pub async fn handle_prlimit64<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Prlimit64,
    ) -> Result<i64, Error> {
        let resource = call.resource();
        let resource_limits = guest.thread_state().resource_limits.clone();
        if resource_limits
            .lock()
            .expect("resource limits mutex poisoned")
            .get(resource)
            .is_none()
        {
            return Err(Errno::EINVAL.into());
        }

        let requested = if let Some(address) = call.new_rlim() {
            let limit: libc::rlimit64 = guest.memory().read_plain(address)?;
            Some(ResourceLimit {
                current: limit.rlim_cur,
                maximum: limit.rlim_max,
            })
        } else {
            None
        };

        // A nested caller names its process by its own namespace's pid
        // (https://github.com/rrnewton/hermit/issues/4155); a pid no task of
        // that namespace has is ESRCH, as Linux's `find_task_by_vpid` answers.
        let pid = if call.pid() > 0 && guest.thread_state().nested_pid_namespace {
            match crate::tool_global::guest_pid(guest, call.pid()).await {
                crate::scheduler::pid_namespaces::GuestPidAnswer::Task { task, .. } => {
                    task.as_raw()
                }
                crate::scheduler::pid_namespaces::GuestPidAnswer::NoSuchPid => {
                    return Err(Errno::ESRCH.into());
                }
                crate::scheduler::pid_namespaces::GuestPidAnswer::Untranslatable(reason) => {
                    tracing::error!(
                        "[detcore, dtid {}] prlimit64 from a nested PID namespace is not supported: {} (https://github.com/rrnewton/hermit/issues/4155)",
                        guest.thread_state().dettid,
                        reason,
                    );
                    return self
                        .refuse_unserviceable_operation(guest, Sysno::prlimit64, Errno::ENOSYS)
                        .await;
                }
            }
        } else {
            call.pid()
        };
        let deterministic_pid = guest.thread_state().detpid.map(|detpid| detpid.as_raw());
        if !prlimit_targets_current_process(pid, deterministic_pid, guest.pid().as_raw()) {
            return Err(Errno::EPERM.into());
        }

        let previous = {
            let mut limits = resource_limits
                .lock()
                .expect("resource limits mutex poisoned");
            let previous = limits
                .get(resource)
                .expect("resource validity changed while handling prlimit64");

            if let Some(requested) = requested {
                validate_resource_limit_mutation(resource, previous, requested).inspect_err(
                    |errno| warn_refused_cpu_limit(guest, "prlimit64", resource, *errno),
                )?;
                if requested != previous {
                    limits.set(resource, requested);
                }
            }

            previous
        };

        if let Some(requested) = requested {
            self.publish_rss_limit(guest, resource, previous, requested)
                .await;
        }

        if let Some(address) = call.old_rlim() {
            let previous = libc::rlimit64 {
                rlim_cur: previous.current,
                rlim_max: previous.maximum,
            };
            guest.memory().write_plain(address, &previous)?;
        }

        crate::detlog!(
            "prlimit64: pid={pid}, resource={resource}, mutation={}, old={}:{}",
            requested.is_some(),
            previous.current,
            previous.maximum
        );
        Ok(0)
    }
    /// Return a deterministic resource-usage snapshot.
    ///
    /// `ru_utime`/`ru_stime` come from the SAME logical CPU accounting that backs `times(2)`
    /// (see [`Self::handle_times`]), not from host scheduler counters. Reporting them as zero,
    /// as this did previously, was both a fidelity bug and an internal contradiction: a guest
    /// that called `times(2)` saw advancing CPU time while `getrusage(2)` insisted the same
    /// process had consumed none. Deriving both from `ProcessCpuSnapshot` makes the two
    /// syscalls agree by construction rather than by coincidence.
    ///
    /// The `who` values report different aggregates, matching Linux:
    /// - `RUSAGE_SELF` — this process, summed across its threads.
    /// - `RUSAGE_THREAD` — the calling thread alone. This reads the thread's own logical CPU
    ///   counters rather than the process totals; substituting the process aggregate would
    ///   over-report for every multithreaded guest.
    /// - `RUSAGE_CHILDREN` — reaped children only, which is exactly what the `children_*`
    ///   fields accumulate on `wait`.
    ///
    /// `ru_maxrss` is populated for the process/thread cases with the guest's peak resident set
    /// size so that programs which require a positive maximum RSS (e.g. rr's `rusage` test)
    /// behave like they do on Linux. This remains a best-effort host-procfs observation on
    /// backends where [`Guest::pid`] names a host process; it is separate from the configured
    /// system-wide memory reported by `sysinfo(2)` and virtual `/proc/meminfo`.
    ///
    /// Page-fault and context-switch counts remain zero: Detcore does not model them, and
    /// synthesizing a plausible-looking number would be worse than reporting none.
    pub async fn handle_getrusage<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getrusage,
    ) -> Result<i64, Error> {
        let who = call.who();
        match who {
            libc::RUSAGE_SELF | libc::RUSAGE_CHILDREN | libc::RUSAGE_THREAD => {}
            _ => return Err(Errno::EINVAL.into()),
        }

        let usage_addr = call.usage().ok_or(Errno::EFAULT)?;

        let (user, system) = match who {
            libc::RUSAGE_THREAD => guest.thread_state_mut().thread_cpu_time(),
            libc::RUSAGE_CHILDREN => {
                let cpu = guest.thread_state_mut().process_cpu_time();
                (cpu.children_user, cpu.children_system)
            }
            // RUSAGE_SELF
            _ => {
                let cpu = guest.thread_state_mut().process_cpu_time();
                (cpu.user, cpu.system)
            }
        };
        // RUSAGE_SELF/RUSAGE_THREAD report this process's peak RSS. RUSAGE_CHILDREN aggregates
        // terminated children only; with no such accounting we leave it zero, matching Linux when
        // no child has exited.
        let max_rss_kb = if matches!(who, libc::RUSAGE_SELF | libc::RUSAGE_THREAD) {
            self.guest_peak_rss_kb(guest) as libc::c_long
        } else {
            0
        };
        let usage = ReportedUsage {
            user: timeval_from_logical(user),
            system: timeval_from_logical(system),
            max_rss_kb,
        };
        write_rusage(&mut guest.memory(), usage_addr, &usage)?;
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#797): Review logical elapsed and process CPU accounting semantics.
    /// Return deterministic elapsed ticks and process CPU accounting for `times(2)`.
    ///
    /// Linux's host boot epoch and scheduler CPU counters are nondeterministic. Detcore instead
    /// derives the return value from its global logical clock. Per-process logical CPU accounting
    /// aggregates user instruction and syscall-system time across threads; forked processes start
    /// fresh counters and contribute their totals to the parent's child counters when reaped.
    pub async fn handle_times<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Times,
    ) -> Result<i64, Error> {
        let now = thread_observe_time(guest).await;
        let boot = crate::types::DetTime::new(&self.cfg).as_nanos();
        let ticks = logical_clock_ticks(now, boot, self.cfg.sysinfo_uptime_offset);
        let cpu = guest.thread_state_mut().process_cpu_time();

        if let Some(address) = call.buf() {
            let usage = libc::tms {
                tms_utime: clock_t_from_ticks(clock_ticks(cpu.user)),
                tms_stime: clock_t_from_ticks(clock_ticks(cpu.system)),
                tms_cutime: clock_t_from_ticks(clock_ticks(cpu.children_user)),
                tms_cstime: clock_t_from_ticks(clock_ticks(cpu.children_system)),
            };
            guest.memory().write_plain(address, &usage)?;
        }

        Ok(ticks as i64)
    }

    /// The guest's peak resident set size ("high water mark") in kibibytes, matching the units of
    /// Linux `getrusage`'s `ru_maxrss`. This reads host procfs through [`Guest::pid`], which only
    /// identifies the guest process on backends where it names a host process; always returns a
    /// positive value so guests can rely on a nonzero maximum RSS even if the read fails.
    fn guest_peak_rss_kb<G: Guest<Self>>(&self, guest: &G) -> u64 {
        Process::new(guest.pid().as_raw())
            .and_then(|process| process.status())
            .ok()
            .and_then(|status| status.vmhwm.or(status.vmrss))
            .unwrap_or(0)
            .max(1)
    }

    /// handle sysinfo syscall
    pub async fn handle_sysinfo<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Sysinfo,
    ) -> Result<i64, Error> {
        let info_addr = call.info().ok_or(Errno::EFAULT)?;
        let sys_info = self.collect_sysinfo(guest).await?;
        let mut memory = guest.memory();

        // Typed moves do not guarantee initialized repr(C) padding. Serialize
        // directly into initialized bytes for every target libc.
        let bytes = sys_info.to_kernel_bytes();
        memory.write_exact(info_addr.cast::<u8>(), &bytes)?;
        Ok(0)
    }

    /// The virtual uptime now, as `/proc/uptime` and `/proc/stat` render it
    /// ([`VirtualUptime`]): the global virtual time since the virtual boot,
    /// to the clock tick (centisecond).
    pub(super) async fn calculate_procfs_uptime<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<VirtualUptime, Error> {
        let global_time = thread_observe_time(guest).await;
        Ok(self.virtual_uptime_at(global_time))
    }

    /// The virtual time `time` since the run's virtual boot instant
    /// ([`VirtualUptime`]), from this run's epoch and
    /// `--sysinfo-uptime-offset`.
    pub(crate) fn virtual_uptime_at(&self, time: crate::types::LogicalTime) -> VirtualUptime {
        VirtualUptime::at(
            time,
            crate::types::DetTime::new(&self.cfg).as_nanos(),
            self.cfg.sysinfo_uptime_offset,
        )
    }

    /// A task's start time as its `stat` shows it (field 22): its start
    /// (`procfs::task_stat::TaskStatFacts::start`, the global virtual time of
    /// its registration) in clock ticks since the virtual boot
    /// ([`VirtualUptime::stat_ticks`]), the instant `/proc/uptime` counts
    /// from and `/proc/stat`'s `btime` names; 0 for a task Detcore did not
    /// create (Hermit's own init, started at that instant). A task Detcore
    /// created starts above 0 wherever the offset is above 0; at offset 0, a
    /// task created at the epoch itself starts at 0, as a Linux task started
    /// within the first tick after boot does.
    ///
    /// `EOVERFLOW` where those ticks exceed field 22's unsigned 64-bit range
    /// (an offset above `u64::MAX / 100` seconds), rather than a start
    /// wrapped as `times(2)` wraps. As for `btime`
    /// ([`Self::calculate_procfs_boot_time`]), only a `stat`'s snapshot asks,
    /// so the refusal stays local to the `stat` read.
    pub(crate) fn stat_start_ticks(
        &self,
        start: Option<crate::types::LogicalTime>,
    ) -> Result<u64, Error> {
        match start {
            None => Ok(0),
            Some(start) => self
                .virtual_uptime_at(start)
                .stat_ticks()
                .ok_or_else(|| Errno::EOVERFLOW.into()),
        }
    }

    /// Whole-second `/proc/stat` `btime`, fixed for the life of the run.
    ///
    /// `EOVERFLOW` only when the boot instant precedes `i64::MIN` seconds.
    /// Only snapshots that render `btime` may ask, so that refusal stays
    /// local to `/proc/stat`.
    pub(super) fn calculate_procfs_boot_time(&self) -> Result<i64, Error> {
        procfs_boot_time_seconds(
            crate::types::DetTime::new(&self.cfg).as_nanos(),
            self.cfg.sysinfo_uptime_offset,
        )
        .ok_or_else(|| Errno::EOVERFLOW.into())
    }

    async fn collect_sysinfo<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<syscalls::SysInfo, Error> {
        let memory = configured_memory(crate::machine::MachineDescription::of(&self.cfg).memory);
        let now = thread_observe_time(guest).await;
        let epoch = crate::types::DetTime::new(&self.cfg).as_nanos();
        Ok(syscalls::SysInfo {
            uptime: sysinfo_uptime_seconds(now, epoch, self.cfg.sysinfo_uptime_offset)?,
            loads_1: 1,
            loads_5: 1,
            loads_15: 1,
            total_ram: memory.total_ram,
            free_ram: memory.free_ram,
            buffer_ram: memory.buffer_ram,
            shared_ram: memory.shared_ram,
            total_swap: memory.total_swap,
            free_swap: memory.free_swap,
            procs: 1,
            total_high: memory.total_high,
            free_high: memory.free_high,
            mem_unit: memory.mem_unit,
        })
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-2979): Deterministic free-memory accounting for sysinfo(2).
#[derive(Debug, PartialEq, Eq)]
struct ConfiguredMemory {
    total_ram: u64,
    free_ram: u64,
    buffer_ram: u64,
    shared_ram: u64,
    total_swap: u64,
    free_swap: u64,
    total_high: u64,
    free_high: u64,
    mem_unit: u32,
}

/// Report the configured guest memory consistently with virtual `/proc/meminfo`.
///
/// Linux `sysinfo(2)` describes system-wide memory, not one process's virtual
/// mappings. Detcore does not model allocation pressure within its configured
/// memory limit, so all configured memory remains available and the other
/// modeled memory categories remain empty.
fn configured_memory(memory: u64) -> ConfiguredMemory {
    ConfiguredMemory {
        total_ram: memory,
        free_ram: memory,
        buffer_ram: 0,
        shared_ram: 0,
        total_swap: 0,
        free_swap: 0,
        total_high: 0,
        free_high: 0,
        mem_unit: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LogicalTime;

    /// `/proc/uptime`'s whole seconds at `now` ([`VirtualUptime::whole_seconds`]).
    fn procfs_uptime_seconds(now: LogicalTime, boot: LogicalTime, offset: u64) -> u64 {
        VirtualUptime::at(now, boot, offset).whole_seconds()
    }

    #[test]
    fn logical_clock_ticks_include_boot_offset_and_fractional_seconds() {
        let boot = LogicalTime::from_secs(1_000);
        let now = boot + LogicalTime::from_millis(25);

        assert_eq!(logical_clock_ticks(now, boot, 120), 12_002);
    }

    /// The time since the virtual boot, in ticks and as `/proc/uptime`
    /// prints it: the offset's ticks for the epoch (where the first guest
    /// task starts), plus the elapsed ticks truncated; `/proc/uptime`'s
    /// field is the same ticks as seconds and two digits of centiseconds;
    /// a start time (field 22) and `times(2)` show the same ticks; and every
    /// projection is non-decreasing in the time and advances by every tick
    /// that passes.
    #[test]
    fn virtual_uptime_counts_ticks_from_the_virtual_boot() {
        let boot = LogicalTime::from_nanos(1_767_225_600_000_000_000);
        let at = |nanos: u64| VirtualUptime::at(boot + LogicalTime::from_nanos(nanos), boot, 120);
        for (nanos, ticks, field) in [
            (0, 12_000, "120.00"),
            (9_999_999, 12_000, "120.00"),
            (10_000_000, 12_001, "120.01"),
            (530_000_000, 12_053, "120.53"),
            (999_999_999, 12_099, "120.99"),
            (1_000_000_000, 12_100, "121.00"),
            (1_234_000_000, 12_123, "121.23"),
            (5_070_000_001, 12_507, "125.07"),
        ] {
            assert_eq!(at(nanos).stat_ticks(), Some(ticks), "{nanos} ns");
            assert_eq!(at(nanos).clock_t_ticks(), ticks, "{nanos} ns");
            assert_eq!(at(nanos).proc_uptime_field(), field, "{nanos} ns");
            assert_eq!(at(nanos).whole_seconds(), ticks / 100, "{nanos} ns");
        }
        let start = |uptime: VirtualUptime| {
            uptime
                .stat_ticks()
                .unwrap_or_else(|| panic!("{uptime:?} is within field 22's range"))
        };
        let mut previous = at(0);
        for nanos in (0..3_000_000_000u64).step_by(7_000_003) {
            let uptime = at(nanos);
            assert_eq!(uptime.clock_t_ticks(), start(uptime), "{nanos} ns");
            assert_eq!(
                uptime.clock_t_ticks() as libc::clock_t,
                logical_clock_ticks(boot + LogicalTime::from_nanos(nanos), boot, 120)
            );
            assert_eq!(start(uptime), 12_000 + nanos / 10_000_000);
            assert!(start(uptime) >= start(previous), "{nanos} ns");
            // The printed field is the ticks, so a start never exceeds an
            // uptime read at or after it.
            let (seconds, centiseconds) = uptime.proc_uptime_field().split_once('.').map_or_else(
                || panic!("{uptime:?}"),
                |(seconds, centiseconds)| {
                    (
                        seconds.parse::<u64>().unwrap(),
                        centiseconds.parse::<u64>().unwrap(),
                    )
                },
            );
            assert_eq!(seconds * 100 + centiseconds, start(uptime), "{nanos} ns");
            previous = uptime;
        }
        // A fractional epoch: the elapsed time is truncated, not the
        // absolute times.
        let fractional = LogicalTime::from_nanos(1_000_999_999_999);
        assert_eq!(
            VirtualUptime::at(fractional + LogicalTime::from_nanos(1), fractional, 120)
                .proc_uptime_field(),
            "120.00"
        );
        assert_eq!(
            VirtualUptime::at(fractional + LogicalTime::from_millis(10), fractional, 120)
                .proc_uptime_field(),
            "120.01"
        );
        // An offset above the ticks' range keeps its whole seconds.
        assert_eq!(
            VirtualUptime::at(boot + LogicalTime::from_millis(70), boot, 1 << 63)
                .proc_uptime_field(),
            "9223372036854775808.07"
        );
    }

    /// A start time (field 22) is the ticks since the virtual boot wherever
    /// they fit field 22's `unsigned long long`, up to `u64::MAX` itself, and
    /// none past that, which `Detcore::stat_start_ticks` refuses with
    /// `EOVERFLOW`; it never wraps, where `times(2)` keeps `clock_t`'s
    /// wrapping. At the large offset of the uptime test above, `1 << 63`
    /// seconds, `/proc/uptime` keeps its whole seconds while the start, which
    /// wrapped to the elapsed ticks alone (7) before field 22 had a range of
    /// its own, is refused.
    #[test]
    fn a_start_time_shows_every_tick_field_22_holds_and_never_wraps() {
        let boot = LogicalTime::from_nanos(1_767_225_600_000_000_000);
        let at = |offset: u64, ticks: u64| {
            VirtualUptime::at(boot + LogicalTime::from_millis(ticks * 10), boot, offset)
        };
        // The largest offset whose epoch field 22 holds:
        // 184_467_440_737_095_516 * 100 = 18_446_744_073_709_551_600, which
        // is u64::MAX - 15.
        const LAST: u64 = u64::MAX / 100;
        assert_eq!(LAST * 100, u64::MAX - 15);
        // At offset 0, a task created at the epoch itself starts at 0.
        assert_eq!(at(0, 0).stat_ticks(), Some(0));
        assert_eq!(at(0, 1).stat_ticks(), Some(1));
        assert_eq!(at(120, 0).stat_ticks(), Some(12_000));
        // The boundary: u64::MAX is shown, the tick after it is refused.
        assert_eq!(at(LAST, 15).stat_ticks(), Some(u64::MAX));
        assert_eq!(at(LAST, 16).stat_ticks(), None);
        assert_eq!(at(LAST + 1, 0).stat_ticks(), None);
        assert_eq!(at(u64::MAX, 0).stat_ticks(), None);
        // The uptime test's offset.
        assert_eq!(at(1 << 63, 7).proc_uptime_field(), "9223372036854775808.07");
        assert_eq!(at(1 << 63, 0).stat_ticks(), None);
        assert_eq!(at(1 << 63, 7).stat_ticks(), None);
        // times(2) wraps there, as clock_t arithmetic does: (1 << 63) * 100
        // is 0 modulo 2^64.
        assert_eq!(at(1 << 63, 7).clock_t_ticks(), 7);
        assert_eq!(at(LAST, 16).clock_t_ticks(), 0);
    }

    #[test]
    fn sysinfo_uptime_rounds_positive_elapsed_up() {
        let epoch = LogicalTime::from_nanos(1_000_000_000_000);
        for (elapsed_ns, expected_zero, expected_offset) in [
            (0, 0, 120),
            (1, 1, 121),
            (999_999_999, 1, 121),
            (1_000_000_000, 1, 121),
            (1_000_000_001, 2, 122),
            (1_200_000_000, 2, 122),
        ] {
            let now = epoch + LogicalTime::from_nanos(elapsed_ns);
            assert_eq!(
                sysinfo_uptime_seconds(now, epoch, 0).unwrap(),
                expected_zero,
                "elapsed {elapsed_ns} ns without boot offset"
            );
            assert_eq!(
                sysinfo_uptime_seconds(now, epoch, 120).unwrap(),
                expected_offset,
                "elapsed {elapsed_ns} ns with boot offset"
            );
        }
    }

    #[test]
    fn sysinfo_uptime_ignores_epoch_fraction() {
        for fraction_ns in [0, 1, 1_000, 999_999_000, 999_999_999] {
            let epoch = LogicalTime::from_nanos(1_000_000_000_000 + fraction_ns);
            for (elapsed_ns, expected) in [
                (0, 120),
                (1, 121),
                (999_999_999, 121),
                (1_000_000_000, 121),
                (1_000_000_001, 122),
                (1_200_000_000, 122),
            ] {
                let now = epoch + LogicalTime::from_nanos(elapsed_ns);
                assert_eq!(
                    sysinfo_uptime_seconds(now, epoch, 120).unwrap(),
                    expected,
                    "epoch fraction {fraction_ns} ns, elapsed {elapsed_ns} ns"
                );
            }
        }
    }

    #[test]
    fn sysinfo_uptime_rounds_maximum_duration_without_overflow() {
        let epoch = LogicalTime::from_nanos(0);
        assert_eq!(
            sysinfo_uptime_seconds(LogicalTime::MAX, epoch, 0).unwrap(),
            18_446_744_074
        );
        assert_eq!(
            sysinfo_uptime_seconds(
                LogicalTime::from_nanos(18_446_744_073_000_000_000),
                epoch,
                120,
            )
            .unwrap(),
            18_446_744_193
        );
        // An absolute timestamp at the representation limit need not have a
        // large elapsed duration; subtraction must precede the projection.
        assert_eq!(
            sysinfo_uptime_seconds(LogicalTime::MAX, LogicalTime::from_nanos(u64::MAX - 1), 120,)
                .unwrap(),
            121
        );
    }

    #[test]
    fn sysinfo_uptime_preserves_wrapping_offset_extension() {
        let epoch = LogicalTime::from_nanos(0);
        for (elapsed_ns, offset, expected) in [
            (0, u64::MAX, u64::MAX),
            (1, u64::MAX, 0),
            (1_000_000_000, u64::MAX, 0),
            (1_000_000_001, u64::MAX, 1),
            (1, u64::MAX - 1, u64::MAX),
            (1_000_000_001, u64::MAX - 1, 0),
        ] {
            assert_eq!(
                sysinfo_uptime_seconds(LogicalTime::from_nanos(elapsed_ns), epoch, offset).unwrap(),
                expected,
                "elapsed {elapsed_ns} ns, offset {offset}"
            );
        }
    }

    #[test]
    fn sysinfo_uptime_preserves_signed_abi_conversion() {
        let epoch = LogicalTime::from_nanos(0);
        for (elapsed_ns, offset, expected) in [
            (0, i64::MAX as u64, i64::MAX),
            (1, i64::MAX as u64, i64::MIN),
            (0, u64::MAX, -1),
            (1, u64::MAX, 0),
        ] {
            let uptime =
                sysinfo_uptime_seconds(LogicalTime::from_nanos(elapsed_ns), epoch, offset).unwrap();
            let info: reverie::syscalls::linux_abi::Sysinfo = syscalls::SysInfo {
                uptime,
                loads_1: 0,
                loads_5: 0,
                loads_15: 0,
                total_ram: 0,
                free_ram: 0,
                shared_ram: 0,
                buffer_ram: 0,
                total_swap: 0,
                free_swap: 0,
                procs: 0,
                total_high: 0,
                free_high: 0,
                mem_unit: 1,
            }
            .into();
            assert_eq!(info.uptime, expected);
        }
    }

    #[test]
    fn sysinfo_uptime_rejects_time_before_epoch() {
        let error = sysinfo_uptime_seconds(
            LogicalTime::from_nanos(999),
            LogicalTime::from_nanos(1_000),
            120,
        )
        .unwrap_err();
        let Error::Tool(error) = error else {
            panic!("an impossible clock must be a tool failure, got {error:?}");
        };
        assert_eq!(
            error.to_string(),
            "sysinfo observed logical time 999 ns before epoch 1000 ns"
        );
    }

    #[test]
    fn procfs_uptime_subtracts_fractional_boot_before_truncating() {
        let boot = LogicalTime::from_nanos(1_000_999_999_999);

        assert_eq!(
            procfs_uptime_seconds(boot + LogicalTime::from_nanos(1), boot, 120),
            120
        );
        assert_eq!(
            procfs_uptime_seconds(boot + LogicalTime::from_secs(1), boot, 120),
            121
        );
    }

    #[test]
    fn procfs_boot_time_is_the_boot_instant_not_now_minus_uptime() {
        // The reviewed reproducer: boot 1000.75s, offset 120s. Linux reports
        // the seconds of the fixed boot instant, 880, for every sample.
        let boot = LogicalTime::from_nanos(1_000_750_000_000);
        assert_eq!(procfs_boot_time_seconds(boot, 120), Some(880));

        // `floor(now) - uptime` is what the fix replaced: at these samples it
        // yields 880, 881, 880. Pin that the old derivation really did move,
        // so this test keeps meaning something if the helpers change.
        let old_btime =
            |now: LogicalTime| now.as_secs() as i64 - procfs_uptime_seconds(now, boot, 120) as i64;
        let samples = [100, 400, 1_100].map(|millis| boot + LogicalTime::from_millis(millis));
        assert_eq!(samples.map(old_btime), [880, 881, 880]);

        // For an integral boot the two derivations agree, so whole-second
        // epochs render exactly what they rendered before.
        let integral_boot = LogicalTime::from_secs(1_000);
        let integral_now = integral_boot + LogicalTime::from_millis(1_400);
        assert_eq!(
            procfs_boot_time_seconds(integral_boot, 120),
            Some(
                integral_now.as_secs() as i64
                    - procfs_uptime_seconds(integral_now, integral_boot, 120) as i64
            )
        );

        assert_eq!(procfs_boot_time_seconds(boot, u64::MAX), None);
    }

    #[test]
    fn procfs_boot_time_is_exact_for_every_offset_whose_result_fits() {
        // Config accepts every u64 offset. 2026-01-01T00:00:00Z minus 2^63 s
        // is -9223372035087550208, which time64_t represents even though the
        // offset alone exceeds i64::MAX.
        let boot = LogicalTime::from_secs(1_767_225_600);
        assert_eq!(procfs_boot_time_seconds(boot, 0), Some(1_767_225_600));
        assert_eq!(
            procfs_boot_time_seconds(boot, 1 << 63),
            Some(-9_223_372_035_087_550_208)
        );
        // The result, not the offset, bounds the domain: exactly i64::MIN is
        // representable and one second earlier is not.
        assert_eq!(
            procfs_boot_time_seconds(boot, 1_767_225_600 + (1 << 63)),
            Some(i64::MIN)
        );
        assert_eq!(
            procfs_boot_time_seconds(boot, 1_767_225_600 + (1 << 63) + 1),
            None
        );
        assert_eq!(procfs_boot_time_seconds(boot, u64::MAX), None);
    }

    #[test]
    fn sysinfo_uptime_rounds_fractional_elapsed_up_like_linux() {
        // A boot instant with a fractional absolute second: rounding must see
        // only the elapsed time, never the absolute boundary crossing.
        let boot = LogicalTime::from_nanos(1_000_999_999_999);

        assert_eq!(sysinfo_uptime_seconds(boot, boot, 120).unwrap(), 120);
        assert_eq!(
            sysinfo_uptime_seconds(boot + LogicalTime::from_nanos(1), boot, 120).unwrap(),
            121
        );
        assert_eq!(
            sysinfo_uptime_seconds(boot + LogicalTime::from_millis(999), boot, 120).unwrap(),
            121
        );
        assert_eq!(
            sysinfo_uptime_seconds(boot + LogicalTime::from_secs(1), boot, 120).unwrap(),
            121
        );
        assert_eq!(
            sysinfo_uptime_seconds(
                boot + LogicalTime::from_secs(1) + LogicalTime::from_nanos(1),
                boot,
                120
            )
            .unwrap(),
            122
        );
        // The floor-based procfs value differs exactly on fractional elapsed.
        let fractional = boot + LogicalTime::from_millis(1_500);
        assert_eq!(procfs_uptime_seconds(fractional, boot, 120), 121);
        assert_eq!(sysinfo_uptime_seconds(fractional, boot, 120).unwrap(), 122);
    }

    #[test]
    fn sysinfo_memory_matches_configured_memory() {
        assert_eq!(
            configured_memory(1_000_000_000),
            ConfiguredMemory {
                total_ram: 1_000_000_000,
                free_ram: 1_000_000_000,
                buffer_ram: 0,
                shared_ram: 0,
                total_swap: 0,
                free_swap: 0,
                total_high: 0,
                free_high: 0,
                mem_unit: 1,
            },
        );
    }

    #[test]
    fn prlimit_self_target_prefers_deterministic_process_identity() {
        assert!(prlimit_targets_current_process(3, Some(3), 10_003));
        assert!(prlimit_targets_current_process(0, Some(3), 10_003));
        assert!(!prlimit_targets_current_process(10_003, Some(3), 10_003));
        assert!(!prlimit_targets_current_process(4, Some(3), 10_003));
    }

    #[test]
    fn prlimit_self_target_falls_back_to_physical_identity_before_init() {
        assert!(prlimit_targets_current_process(10_003, None, 10_003));
        assert!(!prlimit_targets_current_process(3, None, 10_003));
    }

    #[test]
    fn prlimit_accepts_exact_noop_for_restricted_resource() {
        let limit = ResourceLimit {
            current: 0,
            maximum: 0,
        };
        assert_eq!(
            validate_resource_limit_mutation(
                reverie::syscalls::linux_abi::RLIMIT_CPU,
                limit,
                limit
            ),
            Ok(())
        );
    }

    #[test]
    fn prlimit_accepts_core_soft_limit_change() {
        let previous = ResourceLimit {
            current: 1,
            maximum: 1,
        };
        let requested = ResourceLimit {
            current: 0,
            maximum: 1,
        };
        assert_eq!(
            validate_resource_limit_mutation(
                reverie::syscalls::linux_abi::RLIMIT_CORE,
                previous,
                requested
            ),
            Ok(())
        );
    }

    #[test]
    fn prlimit_rejects_actual_change_to_restricted_resource() {
        let previous = ResourceLimit {
            current: 1,
            maximum: 1,
        };
        let requested = ResourceLimit {
            current: 0,
            maximum: 1,
        };
        assert_eq!(
            validate_resource_limit_mutation(
                reverie::syscalls::linux_abi::RLIMIT_CPU,
                previous,
                requested
            ),
            Err(Errno::EPERM)
        );
    }

    #[test]
    fn prlimit_rejects_invalid_soft_limit_before_noop_policy() {
        let previous = ResourceLimit {
            current: 1,
            maximum: 1,
        };
        let requested = ResourceLimit {
            current: 2,
            maximum: 1,
        };
        assert_eq!(
            validate_resource_limit_mutation(
                reverie::syscalls::linux_abi::RLIMIT_CORE,
                previous,
                requested
            ),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn prlimit_rejects_core_hard_limit_raise() {
        let previous = ResourceLimit {
            current: 1,
            maximum: 1,
        };
        let requested = ResourceLimit {
            current: 1,
            maximum: 2,
        };
        assert_eq!(
            validate_resource_limit_mutation(
                reverie::syscalls::linux_abi::RLIMIT_CORE,
                previous,
                requested
            ),
            Err(Errno::EPERM)
        );
    }

    #[test]
    fn logical_cpu_ticks_exclude_boot_epoch() {
        assert_eq!(clock_ticks(LogicalTime::from_millis(25)), 2);
    }

    #[test]
    fn rusage_timeval_splits_seconds_and_microseconds() {
        let tv = timeval_from_logical(LogicalTime::from_millis(2_500));
        assert_eq!(tv.tv_sec, 2);
        assert_eq!(tv.tv_usec, 500_000);
    }

    #[test]
    fn rusage_timeval_truncates_sub_microsecond_rather_than_rounding() {
        // 1_999 ns is a hair under 2us. Truncating yields 1us; rounding to nearest would
        // yield 2us and could make a later, larger duration report a SMALLER value once its
        // remainder shrank -- i.e. CPU time going backwards. Pin truncation explicitly.
        let tv = timeval_from_logical(LogicalTime::from_nanos(1_999));
        assert_eq!(tv.tv_sec, 0);
        assert_eq!(tv.tv_usec, 1);
    }

    #[test]
    fn rusage_timeval_is_monotonic_in_the_logical_duration() {
        // The property that matters to a guest: CPU time never goes backwards. Walk a range
        // of nanosecond durations across microsecond and second boundaries and assert the
        // rendered timeval is non-decreasing at every step.
        let mut previous = (0_i64, 0_i64);
        for nanos in (0..3_000_000u64).step_by(997) {
            let tv = timeval_from_logical(LogicalTime::from_nanos(nanos));
            let current = (tv.tv_sec, tv.tv_usec);
            assert!(
                current >= previous,
                "rusage timeval went backwards at {nanos}ns: {previous:?} -> {current:?}"
            );
            previous = current;
        }
    }

    #[test]
    fn rusage_zero_cpu_time_renders_as_zero() {
        let tv = timeval_from_logical(LogicalTime::ZERO);
        assert_eq!(tv.tv_sec, 0);
        assert_eq!(tv.tv_usec, 0);
    }

    #[test]
    fn rusage_and_times_agree_within_one_clock_tick() {
        // Both syscalls project the same logical duration, but times(2) is
        // quantized to USER_HZ while getrusage(2) retains microseconds.
        for nanos in [0u64, 1_000_000, 300_484_000, 7_000_000_000, 12_345_678_901] {
            let duration = LogicalTime::from_nanos(nanos);
            let tv = timeval_from_logical(duration);
            let rusage_micros = tv.tv_sec as u64 * 1_000_000 + tv.tv_usec as u64;
            let times_micros = clock_ticks(duration) * (NANOS_PER_CLOCK_TICK / 1_000);

            assert!(rusage_micros >= times_micros);
            assert!(rusage_micros - times_micros < NANOS_PER_CLOCK_TICK / 1_000);

            // A tick-ALIGNED duration must agree EXACTLY, not merely to within
            // one tick. The bounds above are satisfied at every sample by an
            // implementation carrying a constant sub-tick offset, so without
            // this the suite cannot distinguish that from a correct one.
            if nanos % NANOS_PER_CLOCK_TICK == 0 {
                assert_eq!(rusage_micros, times_micros);
            }
        }
    }

    #[test]
    fn logical_clock_ticks_wrap_configured_offset_like_linux_clock_t() {
        let boot = LogicalTime::from_secs(1_000);
        let before = logical_clock_ticks(boot, boot, u64::MAX);
        let after = logical_clock_ticks(boot + LogicalTime::from_millis(10), boot, u64::MAX);

        assert_eq!(before, -100);
        assert_eq!(after, -99);
    }
}
