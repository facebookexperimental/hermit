/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A per-thread count of the interrupts the probe thread takes, from the core
//! PMU (<https://github.com/rrnewton/hermit/issues/4243>), condition C11).
//!
//! The XINUSE probe's reference trial is valid only if nothing saved and
//! reloaded the thread's FPU state inside it. Without a context switch, Linux
//! does that only through `kernel_fpu_begin` in interrupt or softirq context, or
//! in the task's own syscall, so a trial that took no interrupt, no context
//! switch and no syscall cannot contain a reload. This counter supplies the
//! interrupt half of that certificate, and every property it rests on is
//! checked rather than assumed:
//!
//! - the raw event is used only on CPU models whose perf tables document it;
//! - it is opened pinned, so it is never time-shared, and every read checks
//!   that its time enabled equals its time running (both are cumulative, so
//!   equality at a read proves it counted for its whole enabled history);
//! - a failed read is an error, never a value that could compare equal;
//! - at startup its count over accounted windows must bind to the kernel's
//!   own counts in `/proc/interrupts` ([`calibration_verdict`]).

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;

/// The CPU's vendor and display family/model, from CPUID leaves 0 and 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuModel {
    /// CPUID leaf 0 EBX: `Auth` (AMD) or `Genu` (Intel).
    pub vendor_ebx: u32,
    pub family: u32,
    pub model: u32,
}

const AUTHENTIC_AMD_EBX: u32 = 0x6874_7541;
const GENUINE_INTEL_EBX: u32 = 0x756e_6547;

impl CpuModel {
    /// The display family and model from leaf 1 EAX, as the SDM and the AMD APM
    /// define them: the extended family is added only for family 0xF, and the
    /// extended model is used only for families 0x6 and 0xF and above.
    pub fn from_leaves(vendor_ebx: u32, leaf1_eax: u32) -> Self {
        let mut family = (leaf1_eax >> 8) & 0xf;
        let mut model = (leaf1_eax >> 4) & 0xf;
        if family == 0xf {
            family += (leaf1_eax >> 20) & 0xff;
        }
        if family == 0x6 || family >= 0xf {
            model |= ((leaf1_eax >> 16) & 0xf) << 4;
        }
        CpuModel {
            vendor_ebx,
            family,
            model,
        }
    }

    /// The host's model, read with the CPUID instruction.
    pub fn host() -> Self {
        let leaf0 = std::arch::x86_64::__cpuid(0);
        let leaf1 = std::arch::x86_64::__cpuid(1);
        Self::from_leaves(leaf0.ebx, leaf1.eax)
    }
}

/// The raw PMU configuration of the interrupts-taken event on `cpu`, or `None`
/// where perf's event tables do not document one.
///
/// - AMD `LsIntTaken` (event 0x2C): Zen 2 and later, that is family 17h from
///   model 0x30, and families 19h and 1Ah. Zen 1 does not list it.
/// - Intel `HW_INTERRUPTS.RECEIVED` (event 0xCB, umask 0x01): Skylake client
///   and the client parts on the same core (Kaby, Coffee and Comet Lake),
///   Skylake-X, Cascade and Cooper Lake, Sapphire, Emerald and Granite Rapids,
///   Goldmont, Goldmont Plus, Tremont (Elkhart and Jasper Lake) and Snow Ridge.
///   Haswell, Broadwell, Ice Lake (including Ice Lake-X), Tiger, Alder, Raptor,
///   Meteor, Lunar and Arrow Lake and Sierra Forest do not list it, so they are
///   refused rather than given an event that might count something else.
pub fn interrupts_taken_event(cpu: CpuModel) -> Option<u64> {
    const INTEL_MODELS: &[u32] = &[
        0x4e, 0x5e, 0x8e, 0x9e, 0xa5, 0xa6, // Skylake client and same-core successors
        0x55, // Skylake-X, Cascade Lake, Cooper Lake
        0x8f, // Sapphire Rapids
        0xcf, // Emerald Rapids
        0xad, 0xae, // Granite Rapids
        0x5c, 0x5f, // Goldmont
        0x7a, // Goldmont Plus
        0x96, 0x9c, // Tremont: Elkhart Lake, Jasper Lake
        0x86, // Snow Ridge
    ];
    match cpu.vendor_ebx {
        AUTHENTIC_AMD_EBX
            if (cpu.family == 0x17 && cpu.model >= 0x30)
                || cpu.family == 0x19
                || cpu.family == 0x1a =>
        {
            Some(0x2c)
        }
        GENUINE_INTEL_EBX if cpu.family == 6 && INTEL_MODELS.contains(&cpu.model) => Some(0x01cb),
        _ => None,
    }
}

/// Whether calibration must keep the whole core busy for this CPU's
/// event. Intel's event counts interrupts *received*, and on model
/// 0x55 it reads above the interrupts the CPU took whenever the
/// sibling hyperthread isn't kept busy — by CI-sized amounts under
/// cross-CPU interrupt storms, and never at all in 68 of 68 measured
/// phases with the sibling spinning. AMD's event counts interrupts
/// *taken* and showed no such effect, so AMD gets no spinner;
/// the shared parser fix still applies there.
pub fn needs_busy_core(cpu: CpuModel) -> bool {
    cpu.vendor_ebx == GENUINE_INTEL_EBX && interrupts_taken_event(cpu).is_some()
}

/// Why the counter cannot certify trials on this host.
#[derive(Debug, PartialEq, Eq)]
pub enum CounterRefusal {
    /// No documented interrupts-taken event for this CPU model.
    UndocumentedModel(CpuModel),
    /// `perf_event_open` failed; carries the error and `perf_event_paranoid`.
    Open { error: String, paranoid: String },
    /// A read returned fewer bytes than its three values: the pinned event
    /// could not be scheduled and is in the error state, or the descriptor is
    /// gone.
    Read,
    /// The event was not on the PMU for part of its enabled time.
    Multiplexed { enabled: u64, running: u64 },
    /// The startup spin did not bind the counter to the kernel's count.
    Calibration(String),
}

impl std::fmt::Display for CounterRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CounterRefusal::UndocumentedModel(cpu) => write!(
                f,
                "no documented interrupts-taken PMU event for CPU family {:#x} model {:#x}",
                cpu.family, cpu.model
            ),
            CounterRefusal::Open { error, paranoid } => write!(
                f,
                "perf_event_open of the interrupts-taken event failed: {error} \
                 (perf_event_paranoid is {paranoid}; counting kernel-mode interrupts \
                 needs 1 or less, or CAP_PERFMON)"
            ),
            CounterRefusal::Read => {
                write!(f, "reading the interrupts-taken counter failed")
            }
            CounterRefusal::Multiplexed { enabled, running } => write!(
                f,
                "the interrupts-taken counter was not on the PMU for its whole \
                 enabled time (enabled {enabled} ns, running {running} ns)"
            ),
            CounterRefusal::Calibration(why) => {
                write!(f, "the interrupts-taken counter failed calibration: {why}")
            }
        }
    }
}

/// An open, pinned interrupts-taken counter for the calling thread.
pub struct IrqCounter {
    fd: OwnedFd,
}

// `perf_event_attr` field offsets used below (include/uapi/linux/perf_event.h).
const PERF_TYPE_RAW: u32 = 4;
const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
/// The flag word's bitfields in `perf_event_attr` order: `disabled` (bit 0),
/// `inherit` (bit 1), `pinned` (bit 2, "must always be on PMU").
const ATTR_FLAG_DISABLED: u64 = 1 << 0;
const ATTR_FLAG_INHERIT: u64 = 1 << 1;
const ATTR_FLAG_PINNED: u64 = 1 << 2;
/// The counter's flag word: enabled, not inherited by threads this thread
/// starts (the peer), pinned, and with no mode excluded.
const COUNTER_FLAGS: u64 = ATTR_FLAG_PINNED & !(ATTR_FLAG_DISABLED | ATTR_FLAG_INHERIT);
const PERF_ATTR_SIZE_VER0: u32 = 64;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

#[repr(C)]
#[derive(Default)]
struct PerfEventAttrVer0 {
    type_: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

impl IrqCounter {
    /// Opens the counter for the calling thread, counting user and kernel mode,
    /// pinned, with both times in each read.
    pub fn open(cpu: CpuModel) -> Result<Self, CounterRefusal> {
        let config = interrupts_taken_event(cpu).ok_or(CounterRefusal::UndocumentedModel(cpu))?;
        let attr = PerfEventAttrVer0 {
            type_: PERF_TYPE_RAW,
            size: PERF_ATTR_SIZE_VER0,
            config,
            read_format: PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING,
            flags: COUNTER_FLAGS,
            ..Default::default()
        };
        // SAFETY: `attr` is a valid PERF_ATTR_SIZE_VER0 structure that outlives
        // the call; pid 0 and cpu -1 select the calling thread on any CPU.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &attr as *const PerfEventAttrVer0,
                0,
                -1,
                -1,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error().to_string();
            let paranoid = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|e| format!("unreadable ({e})"));
            return Err(CounterRefusal::Open { error, paranoid });
        }
        // SAFETY: the kernel just returned this descriptor and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        Ok(IrqCounter { fd })
    }

    /// The interrupts taken so far and the event's enabled time in
    /// nanoseconds (the probe thread's runtime the calibration
    /// accounting scales by), after checking that the read returned
    /// all three values and that the event was on the PMU for all of
    /// its enabled time.
    pub fn read_with_enabled(&self) -> Result<(u64, u64), CounterRefusal> {
        let mut values = [0u64; 3];
        // SAFETY: `values` is 24 writable bytes that outlive the call.
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                values.as_mut_ptr().cast(),
                std::mem::size_of_val(&values),
            )
        };
        Ok((check_read(n, values)?, values[1]))
    }

    /// The interrupts taken so far, after checking that the read returned all
    /// three values and that the event was on the PMU for all of its enabled
    /// time.
    pub fn read(&self) -> Result<u64, CounterRefusal> {
        let mut values = [0u64; 3];
        // SAFETY: `values` is 24 writable bytes that outlive the call.
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                values.as_mut_ptr().cast(),
                std::mem::size_of_val(&values),
            )
        };
        check_read(n, values)
    }
}

/// The checks behind [`IrqCounter::read`], separated so tests can drive them.
fn check_read(n: isize, [value, enabled, running]: [u64; 3]) -> Result<u64, CounterRefusal> {
    if n != 24 {
        return Err(CounterRefusal::Read);
    }
    if enabled != running {
        return Err(CounterRefusal::Multiplexed { enabled, running });
    }
    Ok(value)
}

/// One CPU's local-timer count and its column total in `/proc/interrupts`,
/// plus every numeric row's own count. The per-row map exists so a
/// window delta can check monotonicity row by row: the AGGREGATE total
/// can hide a decreasing row behind another row's growth, which then
/// understates the whole-CPU total an exact counter is judged against.
/// Linux per-IRQ counts
/// are unsigned int and can also disappear with their device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuInterrupts {
    pub local_timer: u64,
    pub total: u64,
    pub rows: std::collections::BTreeMap<String, u64>,
}

/// Parses `/proc/interrupts` text for `cpu`'s column. Rows whose entry in that
/// column is not a number (the trailing descriptions of `ERR` and `MIS`) are
/// skipped; the `LOC` row must be present.
///
/// The total drops the `TLB` and `PMI` rows, because the kernel already
/// counts both somewhere else. A TLB-flush interrupt is a call interrupt, so
/// it's in `CAL`, and the `TLB` row can even run larger than `CAL` because
/// one call interrupt drains a whole queue of flush requests. Kernels
/// since 2016 print `CAL`
/// raw rather than subtracting it. A performance-monitoring interrupt is an
/// NMI, so it's in `NMI` too. Summing every row, as this used to, made the
/// upper bound accept a counter that overcounted by as much as the whole TLB
/// row. Both rows stay in the per-row map, so row comparability still sees
/// them. The total still isn't exactly the interrupts taken — `MCP:`
/// counts machine-check polls, at roughly 0.1 a second a CPU — but that
/// residual sits far inside the slack.
pub fn parse_proc_interrupts(text: &str, cpu: usize) -> Option<CpuInterrupts> {
    let mut lines = text.lines();
    let want = format!("CPU{cpu}");
    let column = lines.next()?.split_whitespace().position(|t| t == want)?;
    let mut local_timer = None;
    let mut total = 0u64;
    let mut rows = std::collections::BTreeMap::new();
    for line in lines {
        let mut fields = line.split_whitespace();
        let Some(label) = fields.next() else { continue };
        if let Some(Ok(count)) = fields.nth(column).map(str::parse::<u64>) {
            if !matches!(label, "TLB:" | "PMI:") {
                total = total.checked_add(count)?;
            }
            rows.insert(label.to_string(), count);
            if label == "LOC:" {
                local_timer = Some(count);
            }
        }
    }
    Some(CpuInterrupts {
        local_timer: local_timer?,
        total,
        rows,
    })
}

/// Whether two snapshots of one CPU are row-comparable: the same
/// numeric rows on both sides and every row non-decreasing. A row
/// that decreased, appeared, or disappeared makes the aggregate
/// delta unprovable as the whole-CPU total, however the sum moves;
/// the caller treats such a window as discarded (wrapped), never
/// as evidence for a decided verdict.
pub fn rows_monotonic(before: &CpuInterrupts, after: &CpuInterrupts) -> bool {
    before.rows.len() == after.rows.len()
        && before
            .rows
            .iter()
            .all(|(label, count)| after.rows.get(label).is_some_and(|next| next >= count))
}

/// Reads `/proc/interrupts` whole. It is about 1.4 MB on a 316-CPU machine;
/// the caller parses it after taking its other samples, so parsing time does
/// not widen the interval the counter must cover.
pub fn snapshot_proc_interrupts() -> Result<String, CounterRefusal> {
    let mut text = String::with_capacity(4 << 20);
    File::open("/proc/interrupts")
        .and_then(|mut f| f.read_to_string(&mut text))
        .map_err(|e| CounterRefusal::Calibration(format!("cannot read /proc/interrupts: {e}")))?;
    Ok(text)
}

/// `cpu`'s interrupt counts from a [`snapshot_proc_interrupts`] text.
pub fn interrupts_of(text: &str, cpu: usize) -> Result<CpuInterrupts, CounterRefusal> {
    parse_proc_interrupts(text, cpu).ok_or_else(|| {
        CounterRefusal::Calibration(format!("/proc/interrupts has no LOC count for CPU{cpu}"))
    })
}

/// The fewest local-timer interrupts a calibration must account for,
/// summed over its used windows as the count expected while the probe
/// thread ran ([`expected_timer`]). The allowance is capped
/// ([`calibration_allowance`]), so this floor keeps the lower binding
/// tight at every load: at 190 expected interrupts the counter must
/// see at least 7/8 of them, and about 95% when the reads around the
/// windows take no time. A tickless (`nohz_full`) CPU sees almost
/// none, and there the binding says nothing.
pub const MIN_CALIBRATION_TICKS: u64 = 190;
/// A fixed allowance on top of the accounted ones in
/// [`calibration_allowance`].
pub const CALIBRATION_SLACK: u64 = 10;
/// The allowance never exceeds the expected count divided by this:
/// the lower bound's tightness is stated once here and cannot grow
/// with load, window count, or interrupt traffic - the counter must
/// have seen at least 7/8 of the expected timer interrupts, at
/// every load. The divisor is derived, not tuned: a used window's
/// read share is at most 1/16 by discard (READ_SHARE_DISCARD_DIVISOR),
/// and the cap - which bounds the whole allowance, boundaries and
/// slack included - is twice that fraction.
pub const ALLOWANCE_CAP_DIVISOR: u64 = 8;

/// A window whose outside (read) share exceeds 1/this is discarded
/// instead of accounted: its reads took too much of its interval to
/// bind. Decoupled from the allowance cap so slow reads alone
/// cannot consume the whole allowance: at runtime share 1 at most
/// half of it (1/16 of the timer count against the cap's 1/8) can
/// come from read share. Longer windows dilute fixed read costs
/// below this line, which is why collection lengthens them when it
/// discards for it.
pub const READ_SHARE_DISCARD_DIVISOR: u64 = 16;

/// Windows below this runtime share never decide the timer-only
/// lower bound: they are discarded under that name, and if none
/// above it decide, calibration ends in its named "did not finish"
/// refusal. This is the earlier gate's 0.50 fallback floor (main
/// has no runtime-share floor of its own): it sits on the
/// commonest contended share - one competitor measures mean
/// 0.4968, a knife edge a small systematic shortfall flips to
/// did-not-finish - and a looser floor was considered and
/// reverted for want of a v8-model measured basis
/// (the replay on record models the earlier scaled-bound design,
/// not the near-exclusive one). The UPPER bound is not judged
/// here at all: it is decided only on near-exclusive windows
/// ([`NEAR_EXCLUSIVE_SHARE`]) against the CPU's whole interrupt
/// total, where no arrival assumption is needed and an exact
/// counter can never be refused. Residuals, named: two or more
/// CPU-bound competitors on every allowed CPU (share near 1/3)
/// never decide; a CPU-quota-throttled process can be discarded
/// window after window and never decide, and on Intel the sibling
/// spinner shares that quota through pauses and reads as well as
/// windows, so a quota near one CPU may leave no near-exclusive
/// window at all; and a host that never
/// offers a near-exclusive window gets the named no-verdict,
/// never a decided refusal. The floor is never lowered without
/// measured share data under this model.
pub const MIN_RUNTIME_SHARE: f64 = 0.50;

/// The share at or above which a window also decides the UPPER
/// bound: the probe ran for essentially the whole window, so the
/// CPU's whole interrupt total over it - every row but TLB and PMI, unscaled and
/// uncapped - is what the counter could have counted, with no
/// arrival assumption for any row class. The two sides cover
/// different intervals by construction: the share is the
/// counter's enabled-time delta divided by the measured wall
/// time between the Instant just before the first counter read
/// and the read after the last switch sample, while the IRQ
/// totals are read over the wider bracket that includes the
/// `/proc` reads themselves - wider on the kernel side by at
/// most the discarded read share (the separate TSC-based
/// outside share), which can only widen the total, never
/// narrow it. An exact counter can
/// never be refused there. The widening against an overcounting
/// one stays under about 1/(1 - 0.02 - read share) for even and
/// probe-correlated arrivals; interrupts landing only in the
/// at-most-2% slice the probe is off-CPU widen it further - the
/// 1.316x class is admitted there once those reach about 0.169
/// of the timer rate (about 8,400 per second of competitor
/// runtime). That residual admission stays until a measured trace
/// closes it. Only an upper-bound failure on
/// these windows is a decided disagreement
/// ([`CALIBRATION_DECIDED`]).
pub const NEAR_EXCLUSIVE_SHARE: f64 = 0.98;

/// How a decided calibration disagreement is named inside the
/// refusal reason [`calibration_verdict`]'s near-exclusive upper
/// bound produces: the counter and the kernel's counts DISAGREE,
/// which is a fact of the CPU, kernel and probe code on this host,
/// not of load or timing. The probe writes this constant verbatim,
/// and every classifier of calibration refusals matches it, so a
/// decided refusal is a named failure on every host: it is
/// never a host-fact skip. It may be cached per boot as a
/// decided verdict and replayed, marked decided-cached, as
/// the same named failure. A calibration that merely did not
/// finish never carries it and is never cached.
pub const CALIBRATION_DECIDED: &str = "counter disagreement: ";

/// One calibration window's expected local-timer interrupts while the
/// probe thread ran: the window's local-timer count scaled by the
/// thread's share of the window on-CPU (`runtime_us` over `wall_us`,
/// clamped to 1), where the runtime is the counter's own enabled
/// time. The local timer is periodic on a CPU that stayed busy, so
/// the share of its interrupts that fell while the thread ran is the
/// share of the window it ran for, up to one tick at each window
/// boundary (that boundary is the per-window term of
/// [`calibration_allowance`]). Scaling is applied only to windows
/// whose CPU was busy throughout ([`CalibrationWindow::cpu_busy`]):
/// on a CPU that went idle the tick is not periodic, and such a
/// window is discarded, never scaled.
pub fn expected_timer(local_timer: u64, runtime_us: u64, wall_us: u64) -> f64 {
    if wall_us == 0 {
        return 0.0;
    }
    local_timer as f64 * (runtime_us.min(wall_us) as f64 / wall_us as f64)
}

/// The lower bound's allowance: the share of the pinned CPU's own
/// timer interrupts that fell outside the counter's reads (`outside`,
/// from the TSC: the `/proc` reads around a window lie outside the
/// counter's interval and take milliseconds on a large machine),
/// plus [`CALIBRATION_SLACK`] - all capped at the expected count
/// divided by [`ALLOWANCE_CAP_DIVISOR`], so the bound cannot loosen
/// as load, window count, or interrupt traffic grow. At zero outside
/// time the allowance is exactly the slack main had (190 expected,
/// 180 passes, 179 refuses); window boundary ticks are inside it.
pub fn calibration_allowance(timer_total: u64, outside: f64, timer_expected: u64) -> u64 {
    let raw = (timer_total as f64 * outside.clamp(0.0, 1.0)).ceil() as u64 + CALIBRATION_SLACK;
    raw.min(timer_expected / ALLOWANCE_CAP_DIVISOR)
}

/// One recorded calibration window: everything the accounting needs,
/// measured around one spin on the pinned CPU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationWindow {
    /// Interrupts the counter counted inside the window.
    pub counter: u64,
    /// The pinned CPU's local-timer interrupts over the window.
    pub local_timer: u64,
    /// All interrupts the pinned CPU took over the window.
    pub cpu_total: u64,
    /// The probe thread's runtime in the window (the counter's own
    /// enabled time), microseconds.
    pub runtime_us: u64,
    /// The window's wall duration, microseconds.
    pub wall_us: u64,
    /// The share of the measured interval outside the counter's
    /// reads (from the TSC).
    pub outside: f64,
    /// The pinned CPU never went idle in the window (its idle plus
    /// iowait USER_HZ ticks did not advance), so its timer was
    /// periodic and runtime-share scaling is sound for it.
    pub cpu_busy: bool,
    /// The probe thread left its pinned CPU in the window.
    pub migrated: bool,
    /// The rest of the core stayed busy through the window, where the
    /// event needs that ([`needs_busy_core`]). True when it doesn't and when the core has no sibling. When a needed
    /// sibling couldn't be kept busy the condition is unestablished, and
    /// the loop won't let such a calibration decide the boot.
    pub core_busy: bool,
}

/// The accounted windows summed: what [`calibration_verdict`] judges.
#[derive(Clone, Copy, Debug, Default)]
pub struct CalibrationSums {
    pub counter: u64,
    /// Expected timer interrupts while running, before flooring.
    pub timer_expected: f64,
    /// The pinned CPU's own local-timer interrupts.
    pub timer_total: u64,
    /// The near-exclusive windows' counter sum: the upper bound's
    /// counter side.
    pub counter_near: u64,
    /// The near-exclusive windows' whole CPU interrupt totals,
    /// unscaled: the upper bound's population.
    pub total_near: u64,
    /// Expected timer interrupts while running over the
    /// near-exclusive windows, before flooring: enough of them
    /// must accrue before the upper bound can bind.
    pub timer_near_expected: f64,
    /// Near-exclusive windows summed into the upper bound.
    pub used_near: u64,
    /// Windows summed.
    pub used: u64,
    /// Windows discarded, by reason.
    pub discarded: u64,
    pub discarded_migrated: u64,
    pub discarded_idle: u64,
    pub discarded_outside: u64,
    pub discarded_share: u64,
    pub discarded_sibling: u64,
    outside_interrupts: f64,
}

impl CalibrationSums {
    /// The summed expected timer interrupts, rounded down: the
    /// verdict's floor and lower bound are stated in whole ticks
    /// the counter must have seen.
    pub fn timer_expected(&self) -> u64 {
        self.timer_expected.floor() as u64
    }

    /// The share of the summed interval outside the counter's
    /// reads, weighted by each used window's own timer interrupts.
    pub fn outside(&self) -> f64 {
        if self.timer_total == 0 {
            0.0
        } else {
            self.outside_interrupts / self.timer_total as f64
        }
    }

    /// The near-exclusive windows' expected timer interrupts,
    /// rounded down, in whole ticks.
    pub fn timer_near_expected(&self) -> u64 {
        self.timer_near_expected.floor() as u64
    }

    /// The one verdict entry point collection and tests share.
    pub fn verdict(&self) -> Result<(), String> {
        calibration_verdict(
            self.counter,
            self.timer_expected(),
            self.allowance(),
            self.counter_near,
            self.total_near,
            self.timer_near_expected(),
        )
    }

    /// This sum's allowance, by [`calibration_allowance`].
    pub fn allowance(&self) -> u64 {
        calibration_allowance(self.timer_total, self.outside(), self.timer_expected())
    }
}

/// Why one recorded window does not decide, or `None` where it is
/// summed: the one decision [`sum_windows`] sums by and the
/// collector's per-window debug line reports, stated once.
pub fn window_discard_reason(window: &CalibrationWindow) -> Option<&'static str> {
    if window.migrated {
        return Some("migrated");
    }
    if !window.cpu_busy {
        return Some("idle");
    }
    if !window.core_busy {
        return Some("sibling idle");
    }
    if window.outside > 1.0 / READ_SHARE_DISCARD_DIVISOR as f64 {
        return Some("read share");
    }
    if window_share(window) < MIN_RUNTIME_SHARE {
        return Some("below share floor");
    }
    None
}

/// A window's runtime share: the probe thread's runtime over its
/// wall duration, clamped by construction in [`expected_timer`]'s
/// terms (a runtime above the wall reads as the whole window).
pub fn window_share(window: &CalibrationWindow) -> f64 {
    if window.wall_us == 0 {
        0.0
    } else {
        window.runtime_us.min(window.wall_us) as f64 / window.wall_us as f64
    }
}

/// The accounting over recorded windows: deciding windows summed
/// for both bounds, discards counted by reason.
/// Sum recorded windows under the accounting rules - pure, so
/// planted traces test it without a host. A window is used only
/// where the thread stayed on its pinned CPU, that CPU was busy
/// throughout (its timer was periodic, so scaling by runtime share
/// is sound), and its read share is at most the discard bound
/// (1/16) and its runtime share at least the share floor; every other window is discarded and counted. Host load
/// therefore changes how many windows a calibration needs, never
/// what the sums decide.
pub fn sum_windows(windows: &[CalibrationWindow]) -> CalibrationSums {
    let mut sum = CalibrationSums::default();
    for window in windows {
        match window_discard_reason(window) {
            Some("migrated") => sum.discarded_migrated += 1,
            Some("idle") => sum.discarded_idle += 1,
            Some("read share") => sum.discarded_outside += 1,
            Some("below share floor") => sum.discarded_share += 1,
            Some("sibling idle") => sum.discarded_sibling += 1,
            Some(_) => unreachable!(),
            None => {
                let share = window_share(window);
                sum.used += 1;
                sum.counter += window.counter;
                sum.timer_expected +=
                    expected_timer(window.local_timer, window.runtime_us, window.wall_us);
                sum.timer_total += window.local_timer;
                if share >= NEAR_EXCLUSIVE_SHARE {
                    sum.used_near += 1;
                    sum.counter_near += window.counter;
                    sum.total_near += window.cpu_total;
                    sum.timer_near_expected +=
                        expected_timer(window.local_timer, window.runtime_us, window.wall_us);
                }
                sum.outside_interrupts += window.local_timer as f64 * window.outside;
                continue;
            }
        }
        sum.discarded += 1;
    }
    sum
}

/// A later count minus an earlier one, or None where the count went
/// backwards (a wrapped 32-bit `/proc/interrupts` row): the caller
/// refuses by name instead of summing a wrapped delta into a bound
/// that would pass anything.
pub fn count_delta(after: u64, before: u64) -> Option<u64> {
    after.checked_sub(before)
}

/// One window from raw before/after samples - pure, so collection
/// wiring is tested without a host. `counter`, `enabled_ns`,
/// `local_timer` and `cpu_total` are (before, after) pairs. Ok(None)
/// where a `/proc` count went backwards (a wrapped 32-bit row): the
/// window is discarded instead of summed into a vacuous bound. Err
/// where the counter's own value or enabled time went backwards:
/// that is a broken counter, refused by name, never a wrap to
/// discard around. `cpu_busy` and `migrated` are the collector's
/// own observations.
#[allow(clippy::too_many_arguments)]
pub fn window_from_samples(
    counter: (u64, u64),
    enabled_ns: (u64, u64),
    before: &CpuInterrupts,
    after: &CpuInterrupts,
    wall_us: u64,
    outside: f64,
    cpu_busy: bool,
    migrated: bool,
    core_busy: bool,
) -> Result<Option<CalibrationWindow>, String> {
    // The counter itself first: a backwards counter is a broken
    // counter on any window, named even when the IRQ snapshots are
    // also incomparable (seat F9) - never masked as a mere discard.
    let counter =
        count_delta(counter.1, counter.0).ok_or("the counter went backwards during calibration")?;
    let enabled = count_delta(enabled_ns.1, enabled_ns.0)
        .ok_or("the counter's enabled time went backwards during calibration")?;
    // Row identity and per-row monotonicity are decided HERE, from
    // the two snapshots themselves: an incomparable pair (a row
    // decreased, appeared, or disappeared) is an undecided window
    // exactly like a visible wrap - discarded, never summed into a
    // bound and never evidence for a decided verdict. Passing this
    // in as a caller-computed bool would let a flipped argument at
    // the call site silently resurrect the masked decrease.
    if !rows_monotonic(before, after) {
        return Ok(None);
    }
    let (local_timer, cpu_total) = (
        (before.local_timer, after.local_timer),
        (before.total, after.total),
    );
    let (Some(local_timer), Some(cpu_total)) = (
        count_delta(local_timer.1, local_timer.0),
        count_delta(cpu_total.1, cpu_total.0),
    ) else {
        return Ok(None);
    };
    Ok(Some(CalibrationWindow {
        counter,
        local_timer,
        cpu_total,
        runtime_us: enabled / 1000,
        wall_us,
        outside,
        cpu_busy,
        migrated,
        core_busy,
    }))
}

/// Whether a calibration binds the counter to the kernel's counts.
/// The acceptance rule, stated once:
///
/// - the used windows must account for at least
///   [`MIN_CALIBRATION_TICKS`] expected local-timer interrupts
///   (and the near-exclusive ones as many again), or the binding
///   says nothing - a tickless CPU, or a host that never offered a
///   near-exclusive window;
/// - lower bound (the safety direction), timer-only over every
///   deciding window: the counter must have seen those timer
///   interrupts, less `allowance` - a counter that misses
///   interrupts the thread took could certify a trial clean when
///   an interrupt landed inside it;
/// - upper bound, on near-exclusive windows only
///   ([`NEAR_EXCLUSIVE_SHARE`]): the counter there must not exceed
///   the whole interrupts the pinned CPU itself took in those
///   windows - every row but TLB and PMI, unscaled and uncapped - plus
///   [`CALIBRATION_SLACK`]. No arrival assumption for any row class
///   is needed there, so an exact counter can never be refused by
///   it, and an overcounting one refuses whatever its mix. The
///   bound stays per-CPU until a measured trace
///   establishes the event's scope on the host classes where the
///   counter reads above the per-CPU total; widening it on that
///   hypothesis alone would accept exactly the load-correlated
///   overcount it exists to refuse.
///
/// Only the near-exclusive upper-bound failure is a decided
/// disagreement: it alone carries [`CALIBRATION_DECIDED`] verbatim
/// as its lead, the one calibration outcome that is decided:
/// classifiers name it a decided disagreement, never a host
/// fact and never a skip. The too-few-ticks refusals and the lower-bound
/// failure carry no such name: they say the calibration could not
/// bind (or the counter undercounts in a way load could still
/// explain), never a decided fact about the counter.
pub fn calibration_verdict(
    counter: u64,
    timer_expected: u64,
    allowance: u64,
    counter_near: u64,
    total_near: u64,
    timer_near_expected: u64,
) -> Result<(), String> {
    if timer_expected < MIN_CALIBRATION_TICKS {
        return Err(format!(
            "only {timer_expected} local-timer interrupts expected while the probe \
             thread ran during the calibration (need {MIN_CALIBRATION_TICKS}); a \
             tickless CPU cannot bind the counter"
        ));
    }
    if timer_near_expected < MIN_CALIBRATION_TICKS {
        return Err(format!(
            "only {timer_near_expected} local-timer interrupts expected on \
             near-exclusive windows during the calibration (need \
             {MIN_CALIBRATION_TICKS}); the upper bound is undecided"
        ));
    }
    if counter + allowance < timer_expected {
        return Err(format!(
            "the counter saw {counter} interrupts but the CPU took {timer_expected} \
             local-timer interrupts while the probe thread ran (allowing \
             {allowance} for window boundaries and the reads around the windows)"
        ));
    }
    if counter_near > total_near + CALIBRATION_SLACK {
        return Err(format!(
            "{CALIBRATION_DECIDED}the counter saw {counter_near} interrupts on \
             near-exclusive windows but the CPU took only {total_near} in all"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amd(family: u32, model: u32) -> CpuModel {
        CpuModel {
            vendor_ebx: AUTHENTIC_AMD_EBX,
            family,
            model,
        }
    }

    fn intel(model: u32) -> CpuModel {
        CpuModel {
            vendor_ebx: GENUINE_INTEL_EBX,
            family: 6,
            model,
        }
    }

    #[test]
    fn display_family_and_model_follow_the_extended_fields() {
        // EPYC 9D85 (Zen 5): family 0xF + 0x0B = 0x1A, model 0x11.
        assert_eq!(
            CpuModel::from_leaves(AUTHENTIC_AMD_EBX, 0x00b1_0f11),
            amd(0x1a, 0x11)
        );
        // Sapphire Rapids: family 6, extended model 8, model 0xF.
        assert_eq!(
            CpuModel::from_leaves(GENUINE_INTEL_EBX, 0x0008_06f8),
            intel(0x8f)
        );
    }

    #[test]
    fn the_event_is_chosen_only_where_perf_documents_it() {
        assert_eq!(interrupts_taken_event(amd(0x1a, 0x11)), Some(0x2c));
        assert_eq!(interrupts_taken_event(amd(0x19, 0x01)), Some(0x2c));
        assert_eq!(interrupts_taken_event(amd(0x17, 0x31)), Some(0x2c));
        // Zen 1 does not list LsIntTaken.
        assert_eq!(interrupts_taken_event(amd(0x17, 0x01)), None);
        assert_eq!(interrupts_taken_event(intel(0x55)), Some(0x01cb));
        assert_eq!(interrupts_taken_event(intel(0x8f)), Some(0x01cb));
        // Ice Lake-X has XCR0 0x2e7 but no documented event 0xCB.
        assert_eq!(interrupts_taken_event(intel(0x6a)), None);
        // Haswell and Alder Lake do not list it either.
        assert_eq!(interrupts_taken_event(intel(0x3f)), None);
        assert_eq!(interrupts_taken_event(intel(0x97)), None);
        assert_eq!(
            interrupts_taken_event(CpuModel {
                vendor_ebx: 0,
                family: 6,
                model: 0x55
            }),
            None
        );
    }

    #[test]
    fn a_read_must_return_all_three_values_with_equal_times() {
        assert_eq!(check_read(24, [7, 100, 100]), Ok(7));
        // A failed read returns no value that could compare equal to another.
        assert_eq!(check_read(-1, [0, 0, 0]), Err(CounterRefusal::Read));
        assert_eq!(check_read(0, [0, 0, 0]), Err(CounterRefusal::Read));
        assert_eq!(
            check_read(24, [7, 100, 90]),
            Err(CounterRefusal::Multiplexed {
                enabled: 100,
                running: 90
            })
        );
    }

    const INTERRUPTS: &str = "            CPU0       CPU1       CPU2\n\
           0:         44          0          0  IR-IO-APIC    2-edge      timer\n\
          24:        100        200        300  IR-PCI-MSI 524288-edge      nvme0q0\n\
         LOC:  982944332  217340956  303290468   Local timer interrupts\n\
         RES:         10         20         30   Rescheduling interrupts\n\
         CAL:          1          2          3   Function call interrupts\n\
         TLB:        400        500        600   TLB shootdowns\n\
         ERR:          0\n\
         MIS:          0\n";

    #[test]
    fn proc_interrupts_is_read_by_the_cpus_column() {
        assert_eq!(
            parse_proc_interrupts(INTERRUPTS, 1),
            Some(CpuInterrupts {
                local_timer: 217_340_956,
                total: 217_341_178, // every row but TLB, which CAL already counts
                rows: [
                    ("0:".to_string(), 0),
                    ("24:".to_string(), 200),
                    ("LOC:".to_string(), 217_340_956),
                    ("RES:".to_string(), 20),
                    ("CAL:".to_string(), 2),
                    ("TLB:".to_string(), 500),
                ]
                .into_iter()
                .collect()
            })
        );
        assert_eq!(parse_proc_interrupts(INTERRUPTS, 3), None);
        assert_eq!(
            parse_proc_interrupts("            CPU0\n  0:  1  timer\n", 0),
            None,
            "no LOC row"
        );
    }

    /// A TLB-flush storm as measured on Cooper Lake: the TLB row
    /// runs larger than CAL and a PMI sits inside NMI, so summing
    /// every row would hand the upper bound thousands of interrupts
    /// the CPU never took and accept a counter that's wrong high.
    #[test]
    fn the_total_drops_rows_the_kernel_already_counts() {
        let parsed = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1000   Local timer interrupts\n\
             NMI:  40   Non-maskable interrupts\n\
             PMI:  40   Performance monitoring interrupts\n\
             CAL:  4123   Function call interrupts\n\
             TLB:  4485   TLB shootdowns\n\
             RES:  7   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        assert_eq!(parsed.total, 1000 + 40 + 4123 + 7);
        // Both rows stay visible to row comparability.
        assert_eq!(parsed.rows["TLB:"], 4485);
        assert_eq!(parsed.rows["PMI:"], 40);
        // A counter that's wrong high by the TLB row is refused
        // against the corrected total, and one that's wrong low
        // still fails the lower bound. The slack hasn't moved.
        assert!(calibration_verdict(400, 196, 13, parsed.total + 4485, parsed.total, 196).is_err());
        assert!(calibration_verdict(100, 196, 13, 100, parsed.total, 196).is_err());
    }

    #[test]
    fn only_the_received_event_needs_a_busy_core() {
        assert!(needs_busy_core(intel(0x55)));
        assert!(needs_busy_core(intel(0x8f)));
        assert!(!needs_busy_core(amd(0x1a, 0x11)), "AMD counts taken");
        assert!(!needs_busy_core(intel(0x6a)), "no documented event");
    }

    /// A sibling that got descheduled can't decide a window, however
    /// clean the rest of it looks. Planted at full share with an exact
    /// counter, so nothing but the sibling can discard it.
    #[test]
    fn a_descheduled_sibling_is_noticed_and_the_window_discarded() {
        let good = window(70, 70, 70_000, 70_000, 0.02);
        let descheduled = CalibrationWindow {
            core_busy: false,
            ..good
        };
        assert_eq!(window_discard_reason(&descheduled), Some("sibling idle"));
        let sum = sum_windows(&[good, descheduled, descheduled]);
        assert_eq!(sum.used, 1);
        assert_eq!(sum.discarded_sibling, 2);
        assert_eq!(sum_windows(&[descheduled; 3]).used, 0);
    }

    /// The masked decrease: a non-LOC row drops 100
    /// while another grows 200, so the aggregate total still rises -
    /// the pre-fix subtraction shrank the apparent whole-CPU total
    /// and could turn an exact count into a decided disagreement.
    /// Row-comparability must refuse the pair outright.
    #[test]
    fn a_masked_row_decrease_is_not_monotonic() {
        let before = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1000   Local timer interrupts\n\
            24:   500   PCI-MSI-edge      nvme0q0\n\
            RES:   10   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        let dropped = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1100   Local timer interrupts\n\
            24:   400   PCI-MSI-edge      nvme0q0\n\
            RES:   210   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        assert!(
            dropped.total > before.total,
            "the aggregate masks the drop in this fixture"
        );
        assert!(!rows_monotonic(&before, &dropped));
        // Every row non-decreasing is comparable.
        let grown = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1100   Local timer interrupts\n\
            24:   600   PCI-MSI-edge      nvme0q0\n\
            RES:   210   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        assert!(rows_monotonic(&before, &grown));
        // A row that appears or disappears is incomparable too.
        let vanished = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1100   Local timer interrupts\n\
            RES:   210   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        assert!(!rows_monotonic(&before, &vanished));
    }

    /// (counter, timer interrupts expected while running, the CPU's
    /// whole total on near-exclusive windows, outside share,
    /// windows) through the shared verdict entry point: the same
    /// counter and ticks stand for both populations. The
    /// allowance's timer total is the CPU's own.
    fn verdict(counter: u64, expected: u64, cpu_total: u64, outside: f64, windows: u64) -> bool {
        let sum = CalibrationSums {
            counter,
            timer_expected: expected as f64,
            timer_total: expected,
            counter_near: counter,
            total_near: cpu_total,
            timer_near_expected: expected as f64,
            used: windows,
            used_near: windows,
            outside_interrupts: expected as f64 * outside,
            ..Default::default()
        };
        sum.verdict().is_ok()
    }

    #[test]
    fn calibration_binds_the_counter_to_the_kernels_count() {
        // Measured on CPU 3 of an EPYC 9D85: counter 194, LOC 196, total 197.
        assert!(verdict(194, 196, 197, 0.0, 3));
        assert!(!verdict(100, 196, 197, 0.0, 3), "misses ticks");
        assert!(!verdict(400, 196, 197, 0.0, 3), "counts something else");
        // Measured: counter 198, LOC 224, with the reads outside the counter's
        // interval taking a tenth of the measured time. At that share the
        // window is right at the cap, so its allowance is the cap itself.
        assert!(verdict(198, 224, 230, 0.1, 3));
        assert!(!verdict(198, 224, 230, 0.0, 3));
        assert!(!verdict(150, 224, 230, 0.1, 3), "still misses ticks");
        assert!(!verdict(3, 3, 3, 0.0, 1), "tickless CPU");
    }

    #[test]
    fn only_near_exclusive_upper_failures_are_decided() {
        // The near-exclusive upper-bound failure carries the
        // decided name verbatim. The lower-bound failure, too few
        // ticks overall, and too few near-exclusive ticks (upper
        // bound undecided) never do.
        let upper = calibration_verdict(400, 196, 13, 400, 197, 196).unwrap_err();
        assert!(upper.starts_with(CALIBRATION_DECIDED), "{upper}");
        let lower = calibration_verdict(100, 196, 13, 100, 197, 196).unwrap_err();
        assert!(!lower.contains(CALIBRATION_DECIDED), "{lower}");
        let unbound = calibration_verdict(3, 3, 0, 3, 3, 3).unwrap_err();
        assert!(!unbound.contains(CALIBRATION_DECIDED), "{unbound}");
        let undecided = calibration_verdict(400, 196, 13, 400, 197, 3).unwrap_err();
        assert!(!undecided.contains(CALIBRATION_DECIDED), "{undecided}");
        assert!(
            undecided.contains("upper bound is undecided"),
            "{undecided}"
        );
    }

    #[test]
    fn the_upper_bound_stays_per_cpu_until_scope_is_measured() {
        // The Xeon Gold 6138 reading: counter 312 against the pinned
        // CPU's own total of 237. Unmeasured core scope does not
        // widen the bound: it refuses here, on this host class,
        // until a measured trace establishes the event's scope.
        assert!(!verdict(312, 224, 237, 0.05, 3), "per-CPU bound");
        assert!(
            !verdict(100_000, 224, 460, 0.05, 3),
            "counts something else"
        );
    }

    #[test]
    fn expected_timer_scales_by_the_runtime_share() {
        assert_eq!(expected_timer(70, 70_000, 70_000), 70.0);
        assert_eq!(expected_timer(70, 35_000, 70_000), 35.0);
        // A runtime reading above the wall (rounding) clamps, never exceeds.
        assert_eq!(expected_timer(70, 71_000, 70_000), 70.0);
        assert_eq!(expected_timer(70, 0, 0), 0.0);
        assert_eq!(expected_timer(0, 70_000, 70_000), 0.0);
    }

    fn window(
        counter: u64,
        local_timer: u64,
        runtime_us: u64,
        wall_us: u64,
        outside: f64,
    ) -> CalibrationWindow {
        CalibrationWindow {
            counter,
            local_timer,
            // A fixed non-timer count, never proportional to the
            // timer count.
            cpu_total: local_timer + 37,
            runtime_us,
            wall_us,
            outside,
            cpu_busy: true,
            migrated: false,
            core_busy: true,
        }
    }

    /// Three near-exclusive windows (share 1) whose counter counts
    /// exactly the whole CPU total of each: the upper bound's
    /// population every trace below is judged with.
    fn near_windows() -> Vec<CalibrationWindow> {
        (0..3)
            .map(|_| {
                let w = window(0, 70, 70_000, 70_000, 0.02);
                CalibrationWindow {
                    counter: w.cpu_total,
                    ..w
                }
            })
            .collect()
    }

    /// The floor's boundary, pinned exactly: an exact counter's
    /// window at share 0.50 is eligible, at 0.4999 it is
    /// discarded, and a 0.8x undercounting counter at exactly the
    /// floor still refuses on the lower bound. Moving the floor
    /// in either direction turns this test red.
    #[test]
    fn the_share_floor_boundary_decides_above_and_discards_below() {
        let decides = window(70, 70, 35_000, 70_000, 0.0);
        assert_eq!(window_discard_reason(&decides), None);
        let below = window(70, 70, 34_993, 70_000, 0.0);
        assert_eq!(window_discard_reason(&below), Some("below share floor"));
        // 0.8x at share 0.50, built like planted_traces: the
        // counter counts 0.8 of the timer interrupts the thread
        // really took (140 ticks at share 0.50 = 70 per window).
        let contended = (70.0f64 * 8.0 * 0.8).round() as u64;
        let mut windows: Vec<CalibrationWindow> = (0..8)
            .map(|i| {
                let mut w = window(0, 140, 70_000, 140_000, 0.05);
                w.counter = contended / 8 + u64::from((i as u64) < contended % 8);
                w
            })
            .collect();
        let near = (70.0f64 * 3.0 * 0.8).round() as u64;
        for (i, w) in near_windows().into_iter().enumerate() {
            windows.push(CalibrationWindow {
                counter: near / 3 + u64::from((i as u64) < near % 3),
                ..w
            });
        }
        assert!(
            sum_windows(&windows).verdict().is_err(),
            "0.8x at the floor must refuse"
        );
    }

    #[test]
    fn planted_traces_bind_at_every_load() {
        // Contended windows at share 0.5 plus near-exclusive ones:
        // a counter counting a fraction k of the timer interrupts
        // the thread really took. The timer-only lower bound
        // refuses 0x, 0.5x and 0.8x (below 7/8 by construction);
        // 1.0x binds.
        let trace = |k: f64| {
            let contended = (70.0 * 8.0 * k).round() as u64;
            let mut windows: Vec<CalibrationWindow> = (0..8)
                .map(|i| {
                    let mut w = window(0, 140, 70_000, 140_000, 0.05);
                    w.counter = contended / 8 + u64::from((i as u64) < contended % 8);
                    w
                })
                .collect();
            let near = (70.0 * 3.0 * k).round() as u64;
            for (i, w) in near_windows().into_iter().enumerate() {
                // Timer-only true hits on the near windows too, as
                // in the contended set: k of their 70 ticks each.
                let w = CalibrationWindow {
                    counter: near / 3 + u64::from((i as u64) < near % 3),
                    ..w
                };
                windows.push(w);
            }
            sum_windows(&windows).verdict()
        };
        assert!(trace(1.0).is_ok(), "exact counter binds");
        assert!(trace(0.0).is_err(), "zero counter refuses under load");
        assert!(trace(0.5).is_err(), "half counter refuses");
        assert!(trace(0.8).is_err(), "0.8x counter refuses");
        // An overcount is decided only where it can be judged:
        // on near-exclusive windows a 1.3x counter refuses, with
        // the decided name; on contended windows alone the upper
        // bound stays undecided and nothing is decided.
        let over_near: Vec<CalibrationWindow> = near_windows()
            .into_iter()
            .map(|w| CalibrationWindow {
                counter: (w.cpu_total as f64 * 1.3) as u64,
                ..w
            })
            .collect();
        let err = sum_windows(&over_near).verdict().unwrap_err();
        assert!(err.starts_with(CALIBRATION_DECIDED), "{err}");
        let contended_only: Vec<CalibrationWindow> = (0..8)
            .map(|_| window(503, 140, 70_000, 140_000, 0.05))
            .collect();
        let err = sum_windows(&contended_only).verdict().unwrap_err();
        assert!(!err.contains(CALIBRATION_DECIDED), "{err}");
        assert!(err.contains("upper bound is undecided"), "{err}");
        // The Gold 6138 reading on near-exclusive windows refuses
        // decided, whatever its interrupt mix: counter 312 against
        // a whole total of 237 in one window's proportions.
        let gold: Vec<CalibrationWindow> = (0..3)
            .map(|_| CalibrationWindow {
                counter: 104,
                local_timer: 75,
                cpu_total: 79,
                runtime_us: 70_000,
                wall_us: 70_000,
                outside: 0.02,
                cpu_busy: true,
                migrated: false,
                core_busy: true,
            })
            .collect();
        let err = sum_windows(&gold).verdict().unwrap_err();
        assert!(err.starts_with(CALIBRATION_DECIDED), "{err}");
        // An exact counter under interrupt load concentrated in
        // its runtime is never refused: near windows count the
        // whole total unscaled, arrival regardless.
        let loaded_near: Vec<CalibrationWindow> = (0..3)
            .map(|_| CalibrationWindow {
                counter: 700,
                local_timer: 70,
                cpu_total: 700,
                runtime_us: 70_000,
                wall_us: 70_000,
                outside: 0.02,
                cpu_busy: true,
                migrated: false,
                core_busy: true,
            })
            .collect();
        let sum = sum_windows(&loaded_near);
        assert!(
            sum.verdict().is_ok(),
            "exact under load binds: {:?}",
            sum.verdict()
        );
        // Below the runtime-share floor no window decides.
        let below: Vec<CalibrationWindow> = (0..8)
            .map(|_| window(28, 140, 21_000, 140_000, 0.05))
            .collect();
        let sum = sum_windows(&below);
        assert_eq!(sum.used, 0);
        assert_eq!(sum.discarded_share, 8);
        assert!(sum.verdict().is_err(), "below-floor windows never qualify");
    }

    fn interrupts(local_timer: u64, total: u64) -> CpuInterrupts {
        CpuInterrupts {
            local_timer,
            total,
            rows: [
                ("LOC:".to_string(), local_timer),
                ("RES:".to_string(), total - local_timer),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn window_from_samples_maps_pairs_and_splits_wrap_from_broken() {
        let window = window_from_samples(
            (10, 80),
            (1_000_000, 71_000_000),
            &interrupts(1000, 2000),
            &interrupts(1140, 2154),
            140_000,
            0.05,
            true,
            false,
            true,
        );
        assert_eq!(
            window,
            Ok(Some(CalibrationWindow {
                counter: 70,
                local_timer: 140,
                cpu_total: 154,
                runtime_us: 70_000,
                wall_us: 140_000,
                outside: 0.05,
                cpu_busy: true,
                migrated: false,
                core_busy: true,
            }))
        );
        // A wrapped /proc count discards the window.
        assert_eq!(
            window_from_samples(
                (10, 80),
                (1_000_000, 71_000_000),
                &interrupts(4_294_967_290, 4_294_969_290),
                &interrupts(3, 2003),
                140_000,
                0.05,
                true,
                false,
                true,
            ),
            Ok(None)
        );
        // A masked per-row decrease discards it the same way,
        // however the aggregate totals move: the snapshots are
        // decided inside, so mutating the caller to claim
        // comparability (the old bool argument) cannot revive it.
        let before = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1000   Local timer interrupts\n\
            24:   500   PCI-MSI-edge      nvme0q0\n\
            RES:   500   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        let after = parse_proc_interrupts(
            "            CPU0\n\
             LOC:  1140   Local timer interrupts\n\
            24:   400   PCI-MSI-edge      nvme0q0\n\
            RES:   614   Rescheduling interrupts\n",
            0,
        )
        .unwrap();
        assert_eq!(
            window_from_samples(
                (10, 80),
                (1_000_000, 71_000_000),
                &before,
                &after,
                140_000,
                0.05,
                true,
                false,
                true,
            ),
            Ok(None)
        );
        // A backwards enabled time is likewise named on an
        // incomparable pair, never masked by the discard (F10).
        assert!(
            window_from_samples(
                (10, 80),
                (71_000_000, 1_000_000),
                &before,
                &after,
                140_000,
                0.05,
                true,
                false,
                true,
            )
            .is_err()
        );
        // A backwards counter is named even on an incomparable
        // pair (the counter check comes first, seat F9).
        assert!(
            window_from_samples(
                (80, 10),
                (1_000_000, 71_000_000),
                &before,
                &after,
                140_000,
                0.05,
                true,
                false,
                true,
            )
            .is_err()
        );
        // The counter's own counts going backwards refuse by name,
        // and are not decided disagreements.
        for (counter, enabled) in [
            ((80, 10), (1_000_000, 71_000_000)),
            ((10, 80), (71_000_000, 1_000_000)),
        ] {
            let err = window_from_samples(
                counter,
                enabled,
                &interrupts(1000, 2000),
                &interrupts(1140, 2154),
                140_000,
                0.05,
                true,
                false,
                true,
            )
            .expect_err("a backwards counter refuses");
            assert!(!err.contains(CALIBRATION_DECIDED), "{err}");
        }
    }

    #[test]
    fn only_busy_unmigrated_windows_within_the_cap_are_summed() {
        let good = window(70, 70, 70_000, 70_000, 0.02);
        let idle = CalibrationWindow {
            cpu_busy: false,
            ..good
        };
        let migrated = CalibrationWindow {
            migrated: true,
            ..good
        };
        let slow_reads = CalibrationWindow {
            outside: 0.5,
            ..good
        };
        let sum = sum_windows(&[good, idle, migrated, slow_reads]);
        assert_eq!(sum.used, 1);
        assert_eq!(sum.discarded, 3);
        assert_eq!(sum.counter, 70);
        assert_eq!(sum.timer_expected(), 70);
        // The outside share is weighted by each window's own timer
        // interrupts, not averaged per window.
        let a = window(70, 70, 70_000, 70_000, 0.05);
        let sum = sum_windows(&[a, window(140, 140, 70_000, 70_000, 0.0)]);
        assert!(
            (sum.outside() - 3.5 / 210.0).abs() < 1e-12,
            "{}",
            sum.outside()
        );
        // The read-share discard threshold, pinned: at the fraction
        // a window is used, just above it discarded.
        let at_cap = window(
            70,
            70,
            70_000,
            70_000,
            1.0 / READ_SHARE_DISCARD_DIVISOR as f64,
        );
        assert_eq!(sum_windows(&[at_cap]).used, 1, "at the cap fraction");
        let over_cap = window(70, 70, 70_000, 70_000, 0.07);
        assert_eq!(sum_windows(&[over_cap]).discarded_outside, 1, "past it");
        // An exact timer-only counter whose reads cost 12% of a
        // short window: collection lengthens the window until the
        // same fixed read cost is a small share, and there the exact
        // counter (missing only the timer interrupts during its
        // reads) binds.
        let mut exact = window(552, 560, 560_000, 560_000, 0.015);
        exact.cpu_total = 560; // timer only
        let sum = sum_windows(&[exact]);
        assert_eq!(sum.used, 1);
        assert!(
            sum.verdict().is_ok(),
            "exact timer-only counter at diluted read share: {:?}",
            sum.verdict()
        );
    }

    /// The surviving halves of main's deleted spin-sum test,
    /// restored with main's own distinct numbers so every field
    /// is pinned separately: an empty (or discarded-only) sum has
    /// no outside share, and the two-window sum is exact in every
    /// field the verdict reads. Derived from sum_windows: used
    /// windows add counter, scaled expected timer and raw timer;
    /// near-exclusive ones additionally add counter_near,
    /// total_near and timer_near_expected; outside() weights by
    /// local-timer interrupts. Swapping counter and timer feeds
    /// (either direction) breaks at least one equality here.
    #[test]
    fn sums_are_exact_across_windows_and_empty_outside_is_zero() {
        assert_eq!(sum_windows(&[]).outside(), 0.0);
        let discarded_only = sum_windows(&[window(70, 70, 28_000, 70_000, 0.05)]);
        assert_eq!(discarded_only.used, 0);
        assert_eq!(discarded_only.outside(), 0.0);
        let spin =
            |counter: u64, local_timer: u64, cpu_total: u64, outside: f64| CalibrationWindow {
                counter,
                local_timer,
                cpu_total,
                runtime_us: 70_000,
                wall_us: 70_000,
                outside,
                cpu_busy: true,
                migrated: false,
                core_busy: true,
            };
        let sum = sum_windows(&[spin(60, 64, 70, 0.05), spin(130, 132, 140, 0.0)]);
        assert_eq!(sum.counter, 190);
        assert_eq!(sum.timer_total, 196);
        assert_eq!(sum.timer_expected(), 196);
        assert_eq!(sum.used, 2);
        assert_eq!(sum.used_near, 2);
        assert_eq!(sum.counter_near, 190);
        assert_eq!(sum.total_near, 210);
        assert_eq!(sum.timer_near_expected(), 196);
        assert!(
            (sum.outside() - 3.2 / 196.0).abs() < 1e-12,
            "{}",
            sum.outside()
        );
    }

    #[test]
    fn count_delta_refuses_a_wrap() {
        assert_eq!(count_delta(10, 4), Some(6));
        assert_eq!(count_delta(4, 4), Some(0));
        assert_eq!(count_delta(3, 4_294_967_290), None, "32-bit row wrapped");
    }

    /// The counter is pinned and counts only the calling thread: bit 2 of the
    /// flag word is `pinned` and bit 1 is `inherit` in `perf_event_attr`'s
    /// bitfield order (`disabled`, `inherit`, `pinned`, `exclusive`, ...).
    #[test]
    fn the_counter_is_pinned_enabled_and_not_inherited() {
        assert_eq!(
            (ATTR_FLAG_DISABLED, ATTR_FLAG_INHERIT, ATTR_FLAG_PINNED),
            (1, 2, 4)
        );
        assert_eq!(COUNTER_FLAGS & ATTR_FLAG_PINNED, ATTR_FLAG_PINNED);
        assert_eq!(COUNTER_FLAGS & (ATTR_FLAG_INHERIT | ATTR_FLAG_DISABLED), 0);
        // Bits 4-9 clear: no exclude_* bit (4-7), so user, kernel, hypervisor
        // and idle all count, and no mmap or comm records (8-9).
        assert_eq!(COUNTER_FLAGS & (0x3f << 4), 0);
    }

    /// The tightest the lower binding is, pinned at main's bound: at
    /// the 190-interrupt floor over a realistic 3 windows with no
    /// time outside the counter, the allowance is the slack (10), so
    /// 180 passes and 179 does not; the cap's worst case is 7/8
    /// (167). And one short window cannot pass on its own, however
    /// its counts line up: a 70 ms window measured counter 72,
    /// expected 73, core total 74 with 4.7% outside, where the slack
    /// alone would admit a counter of 59 (81%).
    #[test]
    fn calibration_needs_about_95_percent_of_the_timer_interrupts() {
        let floor = MIN_CALIBRATION_TICKS;
        assert!(verdict(180, floor, floor, 0.0, 3));
        assert!(!verdict(179, floor, floor, 0.0, 3));
        assert_eq!(calibration_allowance(floor, 0.0, floor), CALIBRATION_SLACK);
        assert_eq!(
            calibration_allowance(floor, 0.0, floor),
            CALIBRATION_SLACK,
            "one tick per window boundary"
        );
        // However large the outside share and window count grow, the
        // allowance never exceeds the stated fraction of expected.
        assert_eq!(
            calibration_allowance(1_000_000, 1.0, floor),
            floor / ALLOWANCE_CAP_DIVISOR
        );
        assert!(!verdict(72, 73, 74, 0.047, 1));
        assert!(!verdict(59, 73, 74, 0.047, 1));
    }
}
