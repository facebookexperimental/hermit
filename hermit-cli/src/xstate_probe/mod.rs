/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The startup qualification of `--cpu-profile x86-64-v3`
//! (<https://github.com/rrnewton/hermit/issues/4243>).
//!
//! Under v3 a guest may execute XSAVE. The XSTATE_BV bits a plain XSAVE writes
//! come from the processor's in-use tracking (XINUSE), which Hermit cannot trap
//! on the ptrace backend. The host kernel saves and restores a task's registers
//! at moments Hermit does not control. If such a save and restore changed a bit
//! the guest can read, a guest's output would depend on host timing.
//!
//! This probe checks, for a fixed set of cases, that it does not. Each case
//! dirties every register of every enabled component, brings some components to
//! their initial state by one path, and then runs plain XSAVE three ways:
//!
//! - **reference:** directly, with a certificate that nothing reloaded the
//!   registers in between (no context switch or fault, by `getrusage`; no
//!   interrupt, by the per-thread PMU counter in [`irq_counter`]);
//! - **reload:** after a handoff to a peer thread on the same CPU, so the kernel
//!   saves this thread's state, runs the peer's, and restores ours, with exactly
//!   two new timeslices on the CPU (the peer's, then ours);
//! - **forced exit** (under a hypervisor): after CPUID, which exits to it.
//!
//! The arms must write identical save images (all of it, not only the header)
//! and the same PKRU, and every repetition must agree. Anything inconclusive
//! refuses. The probe samples a fixed set of paths; it cannot exclude a CPU or
//! hypervisor that behaves differently only on others, and that limit is stated
//! wherever v3 is offered. MPX state is covered only with bounds checks
//! disabled (BNDCFGU.EN clear in every dirty image): a guest that enables
//! MPX itself takes paths the probe does not sample.

pub mod asm;
pub mod calibration_digest;
pub mod irq_counter;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use asm::ArmCtx;
use asm::ArmStatus;
use asm::Kind;
use asm::Mode;
use asm::PeerCtx;
use asm::PeerState;
use irq_counter::CpuModel;
use irq_counter::IrqCounter;

/// The fewest repetitions per cell (the design's retained minimum).
pub const MIN_REPETITIONS: u32 = 32;
/// The most repetitions accepted, checked before any narrowing.
pub const MAX_REPETITIONS: u32 = 4096;
/// Attempts per trial before its cell is inconclusive. A reload trial is
/// retried whenever another task ran on the CPU between the peer and the probe,
/// which on a busy machine (load 80 on 316 CPUs) happens often enough that 20
/// attempts left a cell inconclusive in one of six runs.
const MAX_ATTEMPTS: u32 = 200;
/// The XCR0 components the probe covers: x87, SSE, AVX, MPX BNDREGS, MPX
/// BNDCSR, opmask, ZMM_Hi256, Hi16_ZMM and PKRU.
pub const COVERED_XCR0: u64 = 0b10_1111_1111;
const AVX512_COMPONENTS: u64 = 0b1110_0000;
/// The MPX components (BNDREGS and BNDCSR), admitted together or not at all.
const MPX_COMPONENTS: u64 = 0b1_1000;
const BNDREGS_COMPONENT: u32 = 3;
const BNDCSR_COMPONENT: u32 = 4;
const PKRU_COMPONENT: u32 = 9;
const SIGUSR1: i32 = 10;
/// The MXCSR values each case runs under: the default, and a legal
/// non-default value (the SSE header bit is forced by the kernel's XSAVES when
/// MXCSR is not the default).
pub const MXCSR_VALUES: [u32; 2] = [0x1f80, 0x3f80];

/// One probe case: its initializing step, the components it brings to their
/// initial state, and the components it leaves live (both as XCR0 bit masks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    pub kind: Kind,
    pub component: u32,
    pub targets: u64,
    pub live: u64,
}

impl Case {
    pub fn name(&self) -> String {
        match self.kind {
            Kind::XrstorInit | Kind::XrstorHeaderSet | Kind::CompactedXrstorInit => {
                format!("{:?} of component {}", self.kind, self.component)
            }
            kind => format!("{kind:?}"),
        }
    }
}

/// Why the host cannot use the v3 profile: one sentence for the
/// refusal, and whether the probe reached no verdict at all. The
/// producer sets `undecided`, because only it knows whether a
/// calibration ran out of windows or a counter disagreed; admission
/// reads the field to decide its one retry, so rewording a message
/// cannot quietly turn an undecided outcome into a decided refusal
/// (or the reverse).
///
/// The field is the auto retry class, and nothing wider. A refusal
/// that isn't undecided still needn't be a decided fact about the
/// host: the calibration lower-bound and too-few-ticks refusals say
/// the calibration couldn't bind, they don't retry, and they don't
/// cache either. Cacheability is a separate, narrower question,
/// which admission answers with the producer-owned leads below
/// ([`is_decided_calibration_refusal`] and [`FPU_RELOAD_INSTABILITY`],
/// matched at the lead of live and loaded refusals alike). Only
/// [`is_did_not_finish_refusal`] is disk-only, because the stored
/// form this binary writes is text-only by design and the xinuse-v4
/// key depends on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeRefusal {
    why: String,
    undecided: bool,
}

impl ProbeRefusal {
    /// A refusal outside the auto retry class. Some of these decide
    /// a fact about the counter and some only say this run couldn't
    /// bind it, so this isn't a claim that a caller may cache it.
    pub fn refused(why: impl Into<String>) -> Self {
        ProbeRefusal {
            why: why.into(),
            undecided: false,
        }
    }

    /// An outcome that reached no verdict: attempts, budget or
    /// decidable windows ran out, which load alone can cause.
    pub fn did_not_finish(why: impl Into<String>) -> Self {
        ProbeRefusal {
            why: why.into(),
            undecided: true,
        }
    }

    pub fn why(&self) -> &str {
        &self.why
    }

    pub fn is_undecided(&self) -> bool {
        self.undecided
    }

    pub fn into_why(self) -> String {
        self.why
    }

    /// This refusal with its sentence rewritten, keeping what the
    /// producer decided about it: context added on the way up must
    /// not lose the undecided flag, which is exactly how a text-only
    /// refusal lost it.
    pub fn map_why(self, rewrite: impl FnOnce(String) -> String) -> Self {
        ProbeRefusal {
            why: rewrite(self.why),
            undecided: self.undecided,
        }
    }
}

impl std::fmt::Display for ProbeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// How the FPU-reload instability refusal begins. `Probe::compare` writes
/// this constant verbatim as that refusal's lead, so admission, which
/// recognizes that deterministic refusal by it (to name the host on it),
/// matches the producer's own bytes by construction.
pub const FPU_RELOAD_INSTABILITY: &str = "XINUSE is not stable across a host FPU reload:";

/// How a decided calibration disagreement is named, re-exported
/// from its producer ([`irq_counter::CALIBRATION_DECIDED`]) so
/// admission matches the probe's own constant from one place.
pub const CALIBRATION_DECIDED: &str = irq_counter::CALIBRATION_DECIDED;

/// Whether a probe refusal reason is a decided calibration
/// disagreement: it carries [`CALIBRATION_DECIDED`] verbatim, the
/// name only [`irq_counter::calibration_verdict`]'s near-exclusive
/// upper-bound failure writes and no other refusal does. The one
/// classification admission and the decided cache read, so they
/// can never disagree about what is decided. It is never a host
/// fact in the harness: a decided disagreement stays a named
/// failure on every host.
pub fn is_decided_calibration_refusal(reason: &str) -> bool {
    // One marker rule: the decided name must LEAD
    // the calibration sentence, never merely appear in the reason.
    // The full refusal lead ("the interrupts-taken counter failed
    // calibration: ") is stripped when present, so the bare verdict
    // text and the wrapped refusal classify the same; a reason that
    // only mentions the marker later (a wrapper, an older Hermit, a
    // different refusal quoting it) is not decided.
    let reason = reason
        .strip_prefix("the interrupts-taken counter failed calibration: ")
        .unwrap_or(reason);
    reason.starts_with(CALIBRATION_DECIDED)
}

/// The shared phrase every did-not-finish producer writes: the
/// calibration builder ("did not finish in {n} windows"), the
/// calibration budget ("did not finish within 30 seconds") and
/// the probe deadline ("did not finish within {} seconds"). One
/// constant so producer and classifier cannot drift.
pub const DID_NOT_FINISH_MARKER: &str = "did not finish";

/// Whether stored refusal text names an undecided outcome. A live
/// refusal carries that as [`ProbeRefusal::is_undecided`], set by
/// its producer; this classifier is only for a verdict loaded from
/// the decided cache, where the text is all the stored form carries
/// and validate_decided_hit must refuse to reuse an undecided one.
/// The stored form is text-only by design in this binary too, not
/// merely a legacy of older ones, since the xinuse-v4 key binds it.
pub fn is_did_not_finish_refusal(reason: &str) -> bool {
    reason.contains(DID_NOT_FINISH_MARKER)
}

/// The inconclusive-trials refusal text, built in one place so
/// producer and classifier test share the exact bytes.
pub(crate) fn inconclusive_refusal(mode: Mode, attempts: u32) -> ProbeRefusal {
    ProbeRefusal::did_not_finish(format!(
        "no {mode:?} trial was certified in {attempts} attempts, so the \
         probe {DID_NOT_FINISH_MARKER}: the result is inconclusive"
    ))
}

/// The counter-reopenings-exhausted refusal text, likewise.
pub(crate) fn unreliable_refusal(why: &str, reopens: u32) -> ProbeRefusal {
    ProbeRefusal::did_not_finish(format!(
        "{why}, and it stayed unreliable after {reopens} \
         reopenings, so the qualification {DID_NOT_FINISH_MARKER}"
    ))
}

/// The probe lock-wait refusal text, built in ONE place so the
/// production producer and its end-to-end test share the exact
/// bytes: a queueing timeout is a did-not-finish by construction.
pub(crate) fn lock_wait_refusal(path: &std::path::Path, wait: std::time::Duration) -> ProbeRefusal {
    ProbeRefusal::did_not_finish(format!(
        "the probe lock {} was still held after {}ms, so the \
         qualification {DID_NOT_FINISH_MARKER}: another Hermit \
         probe is measuring or stuck",
        path.display(),
        wait.as_millis()
    ))
}

/// How the hypervisor-exit instability refusal begins, written verbatim by
/// [`Probe::compare`] like [`FPU_RELOAD_INSTABILITY`]. Admission does not
/// name it.
const HYPERVISOR_EXIT_INSTABILITY: &str = "XINUSE is not stable across a hypervisor exit:";

/// How the changed-reference refusal begins, written verbatim by
/// `Probe::cell` like the two comparison leads above.
const REPETITIONS_INSTABILITY: &str = "XINUSE is not stable across repetitions:";

/// Whether a probe refusal is one of the three measured XINUSE
/// instabilities: a host FPU reload, a hypervisor exit, or the
/// reference image changing across repetitions. The leads live
/// here with their producers, so a caller offering a remedy for
/// unstable XINUSE can't grow its own list of prose and miss one.
/// This says nothing about host facts: only the FPU-reload form
/// is one, which the harness classifier decides for itself.
pub fn is_xinuse_instability(reason: &str) -> bool {
    [
        FPU_RELOAD_INSTABILITY,
        HYPERVISOR_EXIT_INSTABILITY,
        REPETITIONS_INSTABILITY,
    ]
    .iter()
    .any(|lead| reason.starts_with(lead))
}

/// The admitted component sets: x87, SSE and AVX are required by v3; the two
/// MPX components and the three AVX-512 components each come together or not
/// at all; PKRU is optional. Any other bit refuses, over all 64 bits.
pub fn check_xcr0(xcr0: u64) -> Result<(), ProbeRefusal> {
    if xcr0 & !COVERED_XCR0 != 0 {
        return Err(ProbeRefusal::refused(format!(
            "XCR0 {xcr0:#x} enables components the XINUSE probe does not cover \
             (it covers {COVERED_XCR0:#x})"
        )));
    }
    if xcr0 & 0b111 != 0b111 {
        return Err(ProbeRefusal::refused(format!(
            "XCR0 {xcr0:#x} does not enable x87, SSE and AVX, which x86-64-v3 needs"
        )));
    }
    let avx512 = xcr0 & AVX512_COMPONENTS;
    if avx512 != 0 && avx512 != AVX512_COMPONENTS {
        return Err(ProbeRefusal::refused(format!(
            "XCR0 {xcr0:#x} enables only some of the AVX-512 components"
        )));
    }
    let mpx = xcr0 & MPX_COMPONENTS;
    if mpx != 0 && mpx != MPX_COMPONENTS {
        return Err(ProbeRefusal::refused(format!(
            "XCR0 {xcr0:#x} enables only some of the MPX components"
        )));
    }
    Ok(())
}

/// A test-only variable that adds bits to the XCR0 the coverage check sees,
/// so the still-uncovered refusal (exit 122) runs on every host. The probe
/// always measures the host's real XCR0; extra bits feed only
/// [`check_xcr0`], so the seam can only refuse. Unset in every real run.
pub const XCR0_EXTRA_TEST_ENV: &str = "HERMIT_TEST_CPU_PROFILE_XCR0_EXTRA_BITS";

/// What a value of [`XCR0_EXTRA_TEST_ENV`] adds: a bit mask in decimal, or
/// in hexadecimal with a `0x` prefix. Unset adds nothing.
fn extra_bits_from(value: Option<&std::ffi::OsStr>) -> Result<u64, ProbeRefusal> {
    let Some(value) = value else {
        return Ok(0);
    };
    let malformed = || {
        ProbeRefusal::refused(format!(
            "{XCR0_EXTRA_TEST_ENV}={value:?} is not a bit mask (decimal, or 0x-prefixed hex)"
        ))
    };
    let text = value.to_str().ok_or_else(malformed)?;
    let (digits, radix) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None => (text, 10),
    };
    if digits.is_empty() {
        return Err(malformed());
    }
    u64::from_str_radix(digits, radix).map_err(|_| malformed())
}

/// The test seam's refusal for `xcr0`, if the seam is set: `xcr0` with the
/// seam's extra bits must pass [`check_xcr0`]. With the seam unset this is
/// no check at all, so no qualification path changes.
pub fn check_forced_extra_bits(xcr0: u64) -> Result<(), ProbeRefusal> {
    let extra = extra_bits_from(std::env::var_os(XCR0_EXTRA_TEST_ENV).as_deref())?;
    if extra != 0 {
        check_xcr0(xcr0 | extra)?;
    }
    Ok(())
}

/// A test-only variable that forces the probe's refusal outcome, so a
/// hermetic test can run the refusal accounting above the probe
/// (admission, naming, the exit-122 policy refusal) on any host.
/// Refuse-only, like [`XCR0_EXTRA_TEST_ENV`]: every value, malformed
/// included, refuses — there is no value that admits, passes or
/// measures — so it cannot outlive the process that set it. Unset
/// in every real run; no node, DAG or .bzl sets it.
pub const PROBE_REFUSAL_TEST_ENV: &str = "HERMIT_TEST_XSTATE_PROBE_REFUSAL";

/// The forced refusal for a value of [`PROBE_REFUSAL_TEST_ENV`]:
/// hand copies of the producers' texts. `fpu-reload` is
/// [`Probe::compare`]'s reload form (its lead constant verbatim),
/// and `calibration` copies the interrupts-taken calibration
/// sentence. An unrecognized value refuses too, naming the seam.
fn forced_refusal_from(value: Option<&std::ffi::OsStr>) -> Option<ProbeRefusal> {
    let value = value?;
    let fresh = || {
        format!(
            "{FPU_RELOAD_INSTABILITY} XSTATE_BV 0x2fd against 0x2ff, \
             first difference at save-area byte 512 \
             (forced by {PROBE_REFUSAL_TEST_ENV} for tests)"
        )
    };
    Some(ProbeRefusal::refused(match value.to_str() {
        Some("fpu-reload") => fresh(),
        Some("calibration") => format!(
            "the interrupts-taken counter failed calibration: \
             the counter saw 232 interrupts but the CPU took only 220 in all \
             (forced by {PROBE_REFUSAL_TEST_ENV} for tests)"
        ),
        _ => format!(
            "{PROBE_REFUSAL_TEST_ENV}={value:?} is not fpu-reload \
             or calibration"
        ),
    }))
}

/// The forced refusal when [`PROBE_REFUSAL_TEST_ENV`] is set, else
/// `None`. Callers return it before measuring, so the seam is
/// confined to the process that set it.
pub fn forced_probe_refusal() -> Option<ProbeRefusal> {
    forced_refusal_from(std::env::var_os(PROBE_REFUSAL_TEST_ENV).as_deref())
}

/// Whether the probe may run RDPKRU and WRPKRU: exactly when XCR0 enables the
/// PKRU component and the kernel enables protection keys (CPUID.7.0:ECX.OSPKE,
/// from CR4.PKE); either instruction raises #UD without the latter. A host
/// whose XCR0 has PKRU but whose kernel does not enable it is refused, since
/// the PKRU cases could not run there.
pub fn pkru_usable(xcr0: u64, ospke: bool) -> Result<bool, ProbeRefusal> {
    let component = xcr0 & (1 << PKRU_COMPONENT) != 0;
    if component && !ospke {
        return Err(ProbeRefusal::refused(format!(
            "XCR0 {xcr0:#x} enables PKRU but the kernel has not enabled protection keys \
             (OSPKE is clear)"
        )));
    }
    Ok(component)
}

/// The cheap CPUID facts a decided-verdict cache key binds, as
/// this CPU reads them at `xcr0`: leaf 0xD subleaf 0's EBX (the
/// save-area size Layout reads) and, for each enabled component
/// i >= 2, subleaf i's (EAX, EBX) - exactly the reads Layout
/// makes - plus OSPKE and the hypervisor bit.
pub(crate) fn cache_key_cpuid_facts(xcr0: u64) -> String {
    let d0 = std::arch::x86_64::__cpuid_count(0xD, 0);
    let mut components = String::new();
    for component in 2..64u32 {
        if xcr0 & (1u64 << component) != 0 {
            let leaf = std::arch::x86_64::__cpuid_count(0xD, component);
            components.push_str(&format!(" {component}:{:#x},{:#x}", leaf.eax, leaf.ebx));
        }
    }
    let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
    format!(
        "leaf0d0_ebx={:#x} leaf0d=[{components}] ospke={} hypervisor={}",
        d0.ebx,
        native_ospke(),
        hypervisor
    )
}

/// Whether `cpu` could be measured by a probe in this process
/// now: allowed and not tickless. Load-free (affinity and the
/// nohz_full sysfs list, no idle sampling).
pub(crate) fn cpu_usable(cpu: usize) -> bool {
    allowed_cpus().is_ok_and(|allowed| allowed.contains(&cpu)) && !nohz_full_cpus().contains(&cpu)
}

/// The CPU a probe would measure first, without pinning: the
/// same allowed-set and idle choice Probe::run makes. Costs the
/// 100 ms idle sample [`probe_cpu_excluding`] takes.
#[cfg(test)]
pub(crate) fn candidate_cpu() -> Option<usize> {
    probe_cpu_excluding(&allowed_cpus().ok()?, &[]).ok()
}

/// Whether the calibration counter opens AND reads completely
/// on this host, recomputed cheaply for a cache lookup: one
/// open, one complete 24-byte read with equal enabled and
/// running times (exactly what calibration requires of every
/// read), and close. No windows measured.
pub(crate) fn perf_counter_opens() -> bool {
    irq_counter::IrqCounter::open(irq_counter::CpuModel::host())
        .and_then(|counter| counter.read_with_enabled())
        .is_ok()
}

/// The equivalence key for one measured CPU: its actual CPU
/// signature and microcode. The CPU number and core id only
/// enumerate candidates; they are deliberately not identity.
pub(crate) fn cpu_identity_from(signature: &str, microcode: &str) -> String {
    format!("sig={signature} microcode={microcode}")
}

/// Every processor's actual signature from `/proc/cpuinfo`, in
/// the same spelling `crate::host_qualification::cpu_signature`
/// produces from CPUID. Any missing or malformed required field
/// makes the whole map unknown.
pub(crate) fn cpu_signatures_from_cpuinfo(
    text: &str,
) -> Option<std::collections::BTreeMap<usize, String>> {
    let mut signatures = std::collections::BTreeMap::new();
    for block in text.split("\n\n") {
        let mut processor = None;
        let mut vendor = None;
        let mut family = None;
        let mut model = None;
        let mut stepping = None;
        for line in block.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim() {
                "processor" => processor = Some(value.parse().ok()?),
                "vendor_id" => vendor = Some(value),
                "cpu family" => family = value.parse::<u32>().ok(),
                "model" => model = value.parse::<u32>().ok(),
                "stepping" => stepping = value.parse::<u32>().ok(),
                _ => {}
            }
        }
        if let Some(cpu) = processor {
            signatures.insert(
                cpu,
                format!(
                    "{} family {:#x} model {:#x} stepping {:#x}",
                    vendor?, family?, model?, stepping?
                ),
            );
        }
    }
    (!signatures.is_empty()).then_some(signatures)
}

fn cpu_signatures() -> Option<std::collections::BTreeMap<usize, String>> {
    cpu_signatures_from_cpuinfo(&std::fs::read_to_string("/proc/cpuinfo").ok()?)
}

fn cpu_identities() -> Option<std::collections::BTreeMap<usize, String>> {
    cpu_signatures()?
        .into_iter()
        .map(|(cpu, signature)| {
            let microcode = std::fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{cpu}/microcode/version"
            ))
            .ok()?;
            let microcode = microcode.trim();
            (!microcode.is_empty()).then(|| (cpu, cpu_identity_from(&signature, microcode)))
        })
        .collect()
}

/// One CPU's identity, read for that CPU. Any unreadable input
/// is unknown (`None`), never a matching identity string.
pub(crate) fn cpu_identity(cpu: usize) -> Option<String> {
    cpu_identities()?.remove(&cpu)
}

/// The identities of every CPU this thread may run on, so a
/// stored refusal (whose text names no CPU) is stored only
/// where every candidate shares one identity. Any unreadable
/// candidate makes the whole set unknown.
pub(crate) fn allowed_cpu_identities() -> Option<Vec<String>> {
    let identities = cpu_identities()?;
    allowed_cpus()
        .ok()?
        .iter()
        .map(|cpu| identities.get(cpu).cloned())
        .collect()
}

/// `f_type` of a mounted sysfs (include/uapi/linux/magic.h).
const SYSFS_MAGIC: i64 = 0x6265_6572;

/// Whether an ENOENT under a parent with this statfs magic is
/// a KNOWN absence: only a parent on a mounted sysfs counts.
/// A missing or masked /sys proves nothing.
fn interface_known_absent(parent_magic: Option<i64>) -> bool {
    parent_magic == Some(SYSFS_MAGIC)
}

/// Whether an absent livepatch directory is known: known-absent
/// only on a mounted sysfs AND with TAINT_LIVEPATCH clear (a
/// set taint with no directory is contradictory, hence unknown).
fn livepatch_absent_known(taint_set: bool, parent_magic: Option<i64>) -> bool {
    !taint_set && interface_known_absent(parent_magic)
}

fn parent_statfs_magic(path: &std::path::Path) -> Option<i64> {
    use std::os::fd::AsRawFd as _;
    let parent = std::fs::File::open(path.parent()?).ok()?;
    // SAFETY: an all-zero `statfs` is a valid value, and
    // `fstatfs` writes only through the pointer.
    let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(parent.as_raw_fd(), &mut filesystem) } != 0 {
        return None;
    }
    Some(filesystem.f_type as i64)
}

/// The effective init_pkru, observed without privilege: a
/// freshly spawned thread that has never run WRPKRU reads the
/// value the kernel seeded it with via RDPKRU
/// (pkru_write_default writes pkru_get_init_value(),
/// arch/x86/include/asm/pkru.h in the kernel tree). Without
/// OSPKE there is no PKRU to observe. A spawn or join failure
/// is unknown, never a reusable value.
pub(crate) fn init_pkru_observed() -> Option<String> {
    init_pkru_observed_with(native_ospke(), &fresh_thread_pkru)
}

/// [`init_pkru_observed`] with OSPKE and the fresh-thread read
/// as parameters, so a test plants a spawn failure: unknown is
/// `None`, never a constant.
fn init_pkru_observed_with(ospke: bool, spawn: &dyn Fn() -> Option<u32>) -> Option<String> {
    if !ospke {
        return Some("pkru:n/a (no OSPKE)".to_owned());
    }
    spawn().map(|value| format!("pkru:{value:#x}"))
}

fn fresh_thread_pkru() -> Option<u32> {
    std::thread::Builder::new()
        .spawn(|| {
            let pkru: u32;
            // SAFETY: RDPKRU with ECX 0 reads this thread's PKRU;
            // OSPKE was just checked, and the fresh thread has run
            // no WRPKRU of its own.
            unsafe {
                std::arch::asm!(
                    "rdpkru",
                    in("ecx") 0u32,
                    lateout("eax") pkru,
                    out("edx") _,
                );
            }
            pkru
        })
        .ok()?
        .join()
        .ok()
}

/// The kernel live-patch state a verdict was measured under:
/// a live patch replaces kernel functions, FPU code included,
/// inside one boot without changing the release or boot id, so
/// the cache key binds it - TAINT_LIVEPATCH (bit 15 of
/// /proc/sys/kernel/tainted) plus each loaded patch's enabled
/// and transition state. Any unavailable required read makes
/// the whole state unknown. A missing livepatch directory is
/// its own observed state (`patches=absent`), never an empty
/// patch list.
pub(crate) fn livepatch_state() -> Option<String> {
    let tainted: u64 = std::fs::read_to_string("/proc/sys/kernel/tainted")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let init_pkru = init_pkru_observed()?;
    let taint = tainted & (1 << 15) != 0;
    let entries = match std::fs::read_dir("/sys/kernel/livepatch") {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Known absent only on a mounted sysfs with the
            // taint clear; a masked /sys (or a set taint with no
            // directory) is unknown, never a matching fact.
            if !livepatch_absent_known(
                taint,
                parent_statfs_magic(std::path::Path::new("/sys/kernel/livepatch")),
            ) {
                return None;
            }
            return Some(format!(
                "livepatch_taint={taint} patches=absent init_pkru={init_pkru}"
            ));
        }
        Err(_) => return None,
    };
    let mut names: Vec<_> = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .ok()?;
    names.sort();
    let mut patches = String::new();
    for path in names {
        let read = |name: &str| {
            std::fs::read_to_string(path.join(name))
                .map(|text| text.trim().to_owned())
                .ok()
                .filter(|text| !text.is_empty())
        };
        patches.push_str(&format!(
            " {}:enabled={} transition={}",
            path.file_name()?.to_string_lossy(),
            read("enabled")?,
            read("transition")?
        ));
    }
    Some(format!(
        "livepatch_taint={taint} patches=[{patches}] init_pkru={init_pkru}"
    ))
}

/// The kernel's nohz_full state as a cache-key fact. A missing
/// sysfs file is its own observed state (`absent`), distinct
/// from a present empty list; every other read or parse failure
/// is unknown.
pub(crate) fn nohz_full_state() -> Option<String> {
    match std::fs::read_to_string("/sys/devices/system/cpu/nohz_full") {
        Ok(text) => parse_cpu_list_checked(text.trim()).map(|cpus| format!("nohz={cpus:?}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => interface_known_absent(
            parent_statfs_magic(std::path::Path::new("/sys/devices/system/cpu/nohz_full")),
        )
        .then(|| "nohz=absent".to_owned()),
        Err(_) => None,
    }
}

fn parse_cpu_list_checked(text: &str) -> Option<Vec<usize>> {
    if text.is_empty() {
        return Some(Vec::new());
    }
    let mut cpus = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        match part.split_once('-') {
            Some((lo, hi)) => {
                let lo: usize = lo.parse().ok()?;
                let hi: usize = hi.parse().ok()?;
                if lo > hi {
                    return None;
                }
                cpus.extend(lo..=hi);
            }
            None => cpus.push(part.parse().ok()?),
        }
    }
    Some(cpus)
}

/// The probe algorithm version in every decided-cache key:
/// bump it when calibration semantics change.
pub(crate) const DECIDED_CACHE_ALGORITHM_VERSION: &str = "xinuse-v4";

/// Every live fact a decided-verdict cache key binds besides
/// the HostKey and the measured CPU (which travels inside the
/// stored verdict and is validated after load: it is only
/// known after measuring). One struct, destructured
/// exhaustively by [`decided_cache_inputs_from`], so a new
/// verdict input cannot bypass the key without a compile
/// error here.
#[derive(Clone)]
pub(crate) struct DecidedKeyFacts {
    pub(crate) xcr0: u64,
    pub(crate) repetitions: u32,
    pub(crate) forced_exit: Option<bool>,
    pub(crate) cpuid_facts: String,
    pub(crate) livepatch: Option<String>,
    pub(crate) nohz_full: Option<String>,
    pub(crate) perf_opens: bool,
}

impl DecidedKeyFacts {
    /// Whether every required live input was actually observed.
    /// Unknown state can be serialized for diagnosis, but it
    /// must never satisfy a cache lookup or publication.
    pub(crate) fn usable(&self) -> bool {
        self.livepatch.is_some() && self.nohz_full.is_some() && self.perf_opens
    }
}

/// The live key facts read on `cpu`, for validating or storing
/// a verdict measured there: XCR0 is read live with XGETBV on
/// that pinned CPU, so a moved XCR0 compares unequal at the
/// caller. A spawn, pin or join failure is unknown state,
/// never facts from another CPU.
pub(crate) fn decided_key_facts_on(cpu: usize, options: &ProbeOptions) -> DecidedKeyFacts {
    let options = *options;
    std::thread::Builder::new()
        .spawn(move || {
            pin_to(cpu).ok()?;
            if current_cpu().ok()? != cpu {
                return None;
            }
            // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
            let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
            Some(decided_key_facts(xcr0, &options))
        })
        .ok()
        .and_then(|handle| handle.join().ok())
        .flatten()
        .unwrap_or(DecidedKeyFacts {
            xcr0: 0,
            repetitions: options.repetitions,
            forced_exit: options.forced_exit,
            cpuid_facts: String::new(),
            livepatch: None,
            nohz_full: None,
            perf_opens: false,
        })
}

/// The live key facts on this host, as the probe read them.
pub(crate) fn decided_key_facts(xcr0: u64, options: &ProbeOptions) -> DecidedKeyFacts {
    DecidedKeyFacts {
        xcr0,
        repetitions: options.repetitions,
        forced_exit: options.forced_exit,
        cpuid_facts: cache_key_cpuid_facts(xcr0),
        livepatch: livepatch_state(),
        nohz_full: nohz_full_state(),
        perf_opens: perf_counter_opens(),
    }
}

/// The cache inputs string for planted `facts`: pure, so a
/// test can mutate each field and watch the key change. Every
/// measurement constant the verdict reads is named beside the
/// facts, so a params change misses even where the binary
/// identity would not change.
pub(crate) fn decided_cache_inputs_from(facts: &DecidedKeyFacts) -> String {
    let DecidedKeyFacts {
        xcr0,
        repetitions,
        forced_exit,
        cpuid_facts,
        livepatch,
        nohz_full,
        perf_opens,
    } = facts;
    let livepatch = livepatch.as_deref().unwrap_or("livepatch=unreadable");
    let nohz_full = nohz_full.as_deref().unwrap_or("nohz=unreadable");
    format!(
        "{DECIDED_CACHE_ALGORITHM_VERSION} profile=x86-64-v3 reps={repetitions} \
         forced_exit={forced_exit:?} xcr0={xcr0:#x} {cpuid_facts} \
         {livepatch} {nohz_full} perf_opens={perf_opens} params=share:{} near:{} ticks:{} slack:{} capdiv:{} \
         readdiv:{} budget_s:{} attempts:{} reopens:{} spin_ms:{} \
         spinmax_ms:{} short_ticks:{} calib_attempts:{} abandon:{} pause_ms:{} \
         jiffy_min_ms:{} idle_enough:{} covered_xcr0:{:#x} mxcsr:{:?} \
         reps_range:{}..={}",
        irq_counter::MIN_RUNTIME_SHARE,
        irq_counter::NEAR_EXCLUSIVE_SHARE,
        irq_counter::MIN_CALIBRATION_TICKS,
        irq_counter::CALIBRATION_SLACK,
        irq_counter::ALLOWANCE_CAP_DIVISOR,
        irq_counter::READ_SHARE_DISCARD_DIVISOR,
        CALIBRATION_BUDGET.as_secs(),
        MAX_ATTEMPTS,
        MAX_COUNTER_REOPENS,
        CALIBRATION_SPIN.as_millis(),
        CALIBRATION_SPIN_MAX.as_millis(),
        SHORT_SPIN_TICKS,
        CALIBRATION_ATTEMPTS,
        CALIBRATION_ABANDON_WINDOWS,
        CALIBRATION_PAUSE.as_millis(),
        JIFFY_IDLE_MIN_WINDOW.as_millis(),
        IDLE_ENOUGH,
        COVERED_XCR0,
        MXCSR_VALUES,
        MIN_REPETITIONS,
        MAX_REPETITIONS
    )
}

/// CPUID.7.0:ECX.OSPKE on this CPU.
fn native_ospke() -> bool {
    std::arch::x86_64::__cpuid_count(7, 0).ecx & (1 << 4) != 0
}

/// The closed case list for an admitted XCR0 (condition C6): every case whose
/// instructions and components exist on it.
pub fn case_list(xcr0: u64) -> Result<Vec<Case>, ProbeRefusal> {
    check_xcr0(xcr0)?;
    let avx512 = xcr0 & AVX512_COMPONENTS != 0;
    let pkru = xcr0 & (1 << PKRU_COMPONENT) != 0;
    let others = |targets: u64| xcr0 & !targets;
    let mut cases = Vec::new();
    for component in 0..64 {
        if xcr0 & (1 << component) == 0 {
            continue;
        }
        let targets = 1u64 << component;
        for kind in [
            Kind::XrstorInit,
            Kind::XrstorHeaderSet,
            Kind::CompactedXrstorInit,
        ] {
            cases.push(Case {
                kind,
                component,
                targets,
                live: others(targets),
            });
        }
    }
    let mut push = |kind: Kind, targets: u64| {
        let targets = targets & xcr0;
        cases.push(Case {
            kind,
            component: 0,
            targets,
            live: others(targets),
        })
    };
    if pkru {
        push(Kind::WrpkruZero, 1 << PKRU_COMPONENT);
        push(Kind::Sigreturn, 1 << PKRU_COMPONENT);
    }
    // VZEROUPPER zeroes bits 128 and up of registers 0-15: AVX and ZMM_Hi256.
    push(Kind::Vzeroupper, 0b100_0100);
    // A legacy PXOR leaves the upper halves alone.
    push(Kind::LegacyPxor, 0b10);
    // A VEX-128 write zeroes everything above bit 127 of registers 0-15.
    push(Kind::Vex128Zero, 0b100_0110);
    if avx512 {
        push(Kind::Hi16Zero, 0b1000_0000);
        push(Kind::PxorVzeroupperHi16, 0b1100_0110);
        push(Kind::OpmaskZero, 0b10_0000);
    }
    push(Kind::X87FullInit, 0b1);
    push(Kind::X87DirtyFullInit, 0b1);
    // FXRSTOR loads x87 and XMM0-15, leaving the YMM upper halves alone.
    push(Kind::FxrstorInit, 0b11);
    push(Kind::VzeroallAll, 0b1100_0110);
    Ok(cases)
}

/// Cells a complete matrix at `xcr0` with `cases` cases
/// certifies: every case under every peer state the XCR0
/// admits (three without PKRU, six with) and every MXCSR value.
pub(crate) fn expected_cell_count(xcr0: u64, cases: usize) -> usize {
    let states = if xcr0 & (1 << PKRU_COMPONENT) != 0 {
        6
    } else {
        3
    };
    cases
        .saturating_mul(states)
        .saturating_mul(MXCSR_VALUES.len())
}

/// The number of cases [`case_list`] must produce for `xcr0`, derived
/// independently of it (gate 5).
pub fn expected_case_count(xcr0: u64) -> usize {
    let avx512 = xcr0 & AVX512_COMPONENTS != 0;
    let pkru = xcr0 & (1 << PKRU_COMPONENT) != 0;
    3 * xcr0.count_ones() as usize + 2 * pkru as usize + 3 + 3 * avx512 as usize + 4
}

/// Where each component lives in a standard-format save area (CPUID 0xD).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub xcr0: u64,
    /// The save-area size for the enabled components (0xD.0 EBX).
    pub size: usize,
    /// (offset, size) of each component from 2 up, by component number.
    pub components: Vec<(u32, usize, usize)>,
}

impl Layout {
    pub fn host() -> Result<Self, ProbeRefusal> {
        // SAFETY: XGETBV with ECX 0 is available whenever OSXSAVE is set, which
        // `check_host_xsave` establishes before the probe runs.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        let d0 = std::arch::x86_64::__cpuid_count(0xd, 0);
        let mut components = Vec::new();
        for i in 2..64u32 {
            if xcr0 & (1 << i) != 0 {
                let d = std::arch::x86_64::__cpuid_count(0xd, i);
                components.push((i, d.ebx as usize, d.eax as usize));
            }
        }
        let layout = Layout {
            xcr0,
            size: d0.ebx as usize,
            components,
        };
        if layout.size == 0 || layout.size + 64 > USED_BYTES {
            return Err(ProbeRefusal::refused(format!(
                "the XSAVE area for XCR0 {xcr0:#x} is {} bytes, outside what the probe holds",
                layout.size
            )));
        }
        Ok(layout)
    }

    /// Whether `component` is in its initial configuration in `image`: its
    /// header bit is clear, or its saved values are the initial ones.
    pub fn is_initial(&self, image: &[u8], pkru: u32, component: u32) -> bool {
        let header = u64::from_le_bytes(image[512..520].try_into().unwrap());
        if header & (1 << component) == 0 {
            return true;
        }
        match component {
            0 => {
                let fcw = u16::from_le_bytes([image[0], image[1]]);
                fcw == 0x37f && image[2..24].iter().all(|b| *b == 0) && all_zero(&image[32..160])
            }
            1 => all_zero(&image[160..416]),
            PKRU_COMPONENT => pkru == 0,
            _ => self
                .components
                .iter()
                .find(|(i, _, _)| *i == component)
                .is_some_and(|(_, offset, size)| all_zero(&image[*offset..*offset + *size])),
        }
    }
}

fn all_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b == 0)
}

const AREA_BYTES: usize = 16384;

#[repr(C, align(64))]
struct Area([u8; AREA_BYTES]);

impl Area {
    fn boxed() -> Box<Area> {
        Box::new(Area([0; AREA_BYTES]))
    }
}

/// Zeroes the part of an area any enabled-component image can use: the host's
/// XSAVE size (at most [`USED_BYTES`]) plus RDPKRU's slot.
fn clear(area: &mut Area) {
    area.0[..USED_BYTES].fill(0);
}

/// The bytes of an area the probe uses; [`Layout::host`] refuses a save area
/// that does not fit.
const USED_BYTES: usize = 8192;

/// A standard-format image of initial values with `header` as XSTATE_BV.
fn fill_standard_image(area: &mut Area, mxcsr: u32, header: u64) {
    clear(area);
    area.0[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
    area.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    area.0[28..32].copy_from_slice(&0xffffu32.to_le_bytes()); // MXCSR_MASK
    area.0[512..520].copy_from_slice(&header.to_le_bytes());
}

/// A compacted-format image whose header clears every XSTATE_BV bit.
fn fill_compacted_image(area: &mut Area, mxcsr: u32, xcr0: u64) {
    clear(area);
    area.0[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
    area.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    area.0[520..528].copy_from_slice(&((1u64 << 63) | xcr0).to_le_bytes());
}

/// The arm's dirty MPX values (BND0-3 lower bounds and ones'-complement
/// uppers), as a hardware measurement on a Xeon Gold 6138 (XCR0 0x2ff,
/// Linux 7.1.3) found them stable across reloads and signals
/// (<https://github.com/facebookexperimental/hermit/issues/282>). BNDCFGU
/// keeps EN and BNDPRESERVE clear and the reserved bits 11:2 zero, so
/// loading it enables no bound checks.
const ARM_BND: [u64; 8] = [
    0x0000_1000_0000_1000,
    !0x0000_1000_0000_2000,
    0x0000_1000_0000_3000,
    !0x0000_1000_0000_4000,
    0x0000_1000_0000_5000,
    !0x0000_1000_0000_6000,
    0x0000_1000_0000_7000,
    !0x0000_1000_0000_8000,
];
const ARM_BNDCFGU: u64 = 0x0000_1234_5678_9000;
const ARM_BNDSTATUS: u64 = 0x1001;
/// The peer's dirty MPX values: different from the arm's in every word, so a
/// reload that kept the peer's state cannot compare equal by accident.
const PEER_BND: [u64; 8] = [
    0x0000_2000_0000_1000,
    !0x0000_2000_0000_2000,
    0x0000_2000_0000_3000,
    !0x0000_2000_0000_4000,
    0x0000_2000_0000_5000,
    !0x0000_2000_0000_6000,
    0x0000_2000_0000_7000,
    !0x0000_2000_0000_8000,
];
const PEER_BNDCFGU: u64 = 0x0000_6543_2100_0000;
const PEER_BNDSTATUS: u64 = 0x2002;

/// The standard-format (offset) of each MPX component in `layout`, when both
/// are present with room for BND0-3 (64 bytes) and BNDCSR (16 bytes used)
/// inside the save area the probe compares (`layout.size` bytes).
fn mpx_offsets(layout: &Layout) -> Option<(usize, usize)> {
    let find = |component: u32, need: usize| {
        layout
            .components
            .iter()
            .find(|(i, _, size)| *i == component && *size >= need)
            .map(|(_, offset, _)| *offset)
            .filter(|offset| offset + need <= layout.size)
    };
    Some((find(BNDREGS_COMPONENT, 64)?, find(BNDCSR_COMPONENT, 16)?))
}

/// Fills `area` as an XRSTOR image (RFBM is the caller's MPX mask) holding
/// the arm's or the peer's dirty MPX values at `layout`'s offsets. BND
/// instructions are NOPs while BNDCFGU.EN is clear, so
/// XRSTOR is the only way to dirty these components. Callers hold
/// `mpx_offsets(layout).is_some()`.
fn fill_mpx_dirty_image(area: &mut Area, layout: &Layout, peer: bool) {
    let (regs, csr) = mpx_offsets(layout).expect("MPX offsets checked by caller");
    fill_standard_image(area, 0x1f80, MPX_COMPONENTS);
    let (bnd, cfgu, status) = if peer {
        (PEER_BND, PEER_BNDCFGU, PEER_BNDSTATUS)
    } else {
        (ARM_BND, ARM_BNDCFGU, ARM_BNDSTATUS)
    };
    for (i, word) in bnd.iter().enumerate() {
        area.0[regs + 8 * i..regs + 8 * i + 8].copy_from_slice(&word.to_le_bytes());
    }
    area.0[csr..csr + 8].copy_from_slice(&cfgu.to_le_bytes());
    area.0[csr + 8..csr + 16].copy_from_slice(&status.to_le_bytes());
}

/// An FXSAVE image of initial x87 and SSE values.
fn fill_fx_image(area: &mut Area, mxcsr: u32) {
    clear(area);
    area.0[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
    area.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
}

static PROBE_TID: AtomicU64 = AtomicU64::new(0);
static PROBE_SIGNALS: AtomicU64 = AtomicU64::new(0);
static PEER_SIGNALS: AtomicU64 = AtomicU64::new(0);

extern "C" fn count_signal(_signal: libc::c_int) {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() } as u64;
    if tid == PROBE_TID.load(Ordering::SeqCst) {
        PROBE_SIGNALS.fetch_add(1, Ordering::SeqCst);
    } else {
        PEER_SIGNALS.fetch_add(1, Ordering::SeqCst);
    }
}

/// Context switches plus page faults of the calling thread.
fn switches_and_faults() -> Result<i64, ProbeRefusal> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is writable and RUSAGE_THREAD names the calling thread.
    if unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) } != 0 {
        return Err(ProbeRefusal::refused(format!(
            "getrusage failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: getrusage succeeded and initialized it.
    let u = unsafe { usage.assume_init() };
    Ok(u.ru_nvcsw + u.ru_nivcsw + u.ru_minflt + u.ru_majflt)
}

/// The timeslices that have started on `cpu`, from `/proc/schedstat`.
///
/// The file is about 200 KB on a 316-CPU machine and costs a millisecond to
/// generate whole; reading stops at `cpu`'s line, so for the low-numbered CPU
/// the probe pins itself to, the kernel generates only the first few lines.
fn cpu_timeslices(cpu: usize) -> Result<u64, ProbeRefusal> {
    use std::io::BufRead;
    let file = std::fs::File::open("/proc/schedstat")
        .map_err(|e| ProbeRefusal::refused(format!("cannot read /proc/schedstat: {e}")))?;
    let want = format!("cpu{cpu} ");
    let mut text = String::new();
    for line in std::io::BufReader::with_capacity(4096, file).lines() {
        let line =
            line.map_err(|e| ProbeRefusal::refused(format!("cannot read /proc/schedstat: {e}")))?;
        let done = line.starts_with(&want);
        text.push_str(&line);
        text.push('\n');
        if done {
            break;
        }
    }
    parse_schedstat_timeslices(&text, cpu)
}

/// Parses a `/proc/schedstat` version 15-17 text for `cpu`'s timeslice count:
/// the ninth field of its `cpuN` line, which `sched_info_switch` advances for
/// each task that starts running there (the idle task excluded).
pub fn parse_schedstat_timeslices(text: &str, cpu: usize) -> Result<u64, ProbeRefusal> {
    let mut lines = text.lines();
    let version = lines
        .next()
        .and_then(|l| l.strip_prefix("version "))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .ok_or_else(|| ProbeRefusal::refused("/proc/schedstat has no version line"))?;
    if !(15..=17).contains(&version) {
        return Err(ProbeRefusal::refused(format!(
            "/proc/schedstat version {version} is not one whose cpu line the probe reads (15-17)"
        )));
    }
    let want = format!("cpu{cpu}");
    for line in lines {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(want.as_str()) {
            return fields
                .nth(8)
                .and_then(|f| f.parse::<u64>().ok())
                .ok_or_else(|| {
                    ProbeRefusal::refused(format!(
                        "/proc/schedstat line for {want} has no timeslice count"
                    ))
                });
        }
    }
    Err(ProbeRefusal::refused(format!(
        "/proc/schedstat has no line for {want}"
    )))
}

/// What the probe found, bound into a run's manifest and printed on request.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProbeReport {
    pub cpu: usize,
    pub xcr0: u64,
    pub cases: usize,
    pub cells: usize,
    pub repetitions: u32,
    pub certified_pairs: u64,
    pub forced_exit: bool,
    pub reload_bound: u64,
    pub cpuid_min_cycles: u64,
    pub calibration: String,
    /// Trials repeated because a certificate failed.
    pub retried_references: u64,
    pub retried_reloads: u64,
    pub retried_exits: u64,
    /// Times the counter was reopened and recalibrated after another PMU user
    /// kept it off the PMU.
    pub counter_reopens: u32,
}

/// How the probe is run.
#[derive(Clone, Copy, Debug)]
pub struct ProbeOptions {
    pub repetitions: u32,
    /// `None`: on exactly when CPUID.1:ECX bit 31 (hypervisor) is set.
    pub forced_exit: Option<bool>,
    /// When the caller's total budget clock started, so a lock
    /// wait and a retry share ONE clock with this probe's own
    /// calibration budget. `None`: the probe starts its own clock.
    pub started: Option<std::time::Instant>,
    /// The whole probe's wall bound from `started`, calibration
    /// and matrix together. `None`: the `PROBE_WALL_DEADLINE` const.
    pub deadline: Option<std::time::Duration>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        ProbeOptions {
            repetitions: MIN_REPETITIONS,
            forced_exit: None,
            started: None,
            deadline: None,
        }
    }
}

/// The longest one probe may run, wall clock, before it refuses itself.
/// The holder of the per-user probe lock is a process other qualifications
/// wait behind, so a holder wedged by host load must not hold them up
/// without bound: [`Probe::matrix`], its trials and calibration check this
/// between cells, trials and spins and refuse past it. It is an order of
/// magnitude past the slowest passing probe measured under donor load
/// (about 12 s), so a healthy probe never reaches it, and it leaves the
/// per-trial attempt and counter-reopen bounds to judge progress within it.
const PROBE_WALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a qualification waits for the probe lock before
/// refusing by name: one holder's whole deadline plus half again.
/// A deep queue of healthy holders can also pass it; either way
/// the timeout is a load-dependent did-not-finish, never a
/// decided refusal.
#[cfg(test)]
const PROBE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

/// The one deadline-refusal text every budget check returns.
fn deadline_refusal(bound: std::time::Duration) -> ProbeRefusal {
    ProbeRefusal::did_not_finish(format!(
        "the XINUSE probe {DID_NOT_FINISH_MARKER} within {} seconds, so its result \
         would be inconclusive",
        bound.as_secs()
    ))
}

/// Refuses once `started` is more than `bound` ago.
fn check_probe_deadline(
    started: std::time::Instant,
    bound: std::time::Duration,
) -> Result<(), ProbeRefusal> {
    if started.elapsed() > bound {
        return Err(deadline_refusal(bound));
    }
    Ok(())
}

/// The CPU and key facts captured coherently on the CPU that
/// actually measured a probe outcome.
#[derive(Clone)]
pub(crate) struct MeasuredFacts {
    pub(crate) cpu: usize,
    pub(crate) identity: Option<String>,
    pub(crate) facts: DecidedKeyFacts,
}

/// One probe outcome with the measurement facts bound to it.
pub(crate) struct ProbeOutcome {
    pub(crate) measured: Option<MeasuredFacts>,
    pub(crate) result: Result<ProbeReport, ProbeRefusal>,
}

/// A bounded qualification's verdict and where it came from.
/// `cached` is set only where the under-lock recheck supplied the
/// verdict, because this layer is the one place that knows: a
/// deadline refusal after a hit is not a cached verdict, and a
/// measured report whose calibration text happens to end with any
/// particular words is not one either. Admission used to infer this
/// from a "(decided-cached)" suffix on the calibration sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedProbe {
    pub(crate) result: Result<ProbeReport, ProbeRefusal>,
    pub(crate) cached: bool,
}

impl CachedProbe {
    pub(crate) fn measured(result: Result<ProbeReport, ProbeRefusal>) -> Self {
        CachedProbe {
            result,
            cached: false,
        }
    }
}

/// A decided-cache recheck taken under the probe lock.
pub(crate) type DecidedRecheck<'a> = &'a dyn Fn() -> Option<Result<ProbeReport, ProbeRefusal>>;

/// Publication of a decided verdict, called under the probe lock.
pub(crate) type DecidedStore<'a> =
    &'a dyn Fn(Option<&MeasuredFacts>, &Result<ProbeReport, ProbeRefusal>);

/// The decided-cache hooks one bounded qualification carries:
/// the under-lock recheck, publication under the lock, and the
/// announce called only when it will really measure.
pub(crate) struct DecidedHooks<'a> {
    pub(crate) recheck: DecidedRecheck<'a>,
    pub(crate) store: DecidedStore<'a>,
    pub(crate) announce: &'a dyn Fn(),
}

/// Whether a qualification may take its calibration from the per-host
/// calibration cache (admission) or must measure it (host-capabilities).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationSource {
    Cached,
    Fresh,
}

/// [`qualify`] with a total budget for the lock wait plus
/// calibration, and a decided-cache recheck taken right after
/// the lock is acquired: a queue collapses as soon as the first
/// holder stores a decided verdict. `recheck` returns that
/// verdict, or `None` to measure.
pub(crate) fn qualify_cached(
    options: ProbeOptions,
    budget: std::time::Duration,
    hooks: &DecidedHooks<'_>,
) -> CachedProbe {
    qualify_bounded(options, budget, Some(hooks), CalibrationSource::Cached)
}

fn qualify_bounded(
    options: ProbeOptions,
    budget: std::time::Duration,
    hooks: Option<&DecidedHooks<'_>>,
    source: CalibrationSource,
) -> CachedProbe {
    if let Some(forced) = forced_probe_refusal() {
        return CachedProbe::measured(Err(forced));
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let dir = crate::host_qualification::coordination_dir();
    let lock_path = dir.join(format!("hermit-xinuse-probe-{uid}.lock"));
    let started = options.started.unwrap_or_else(std::time::Instant::now);
    qualify_serialized_within(options, &lock_path, started, budget, hooks, |options| {
        match std::thread::Builder::new()
            .name("xinuse-probe".into())
            .spawn(move || Probe::run_with_measured_facts(options, source))
        {
            Ok(handle) => handle.join().unwrap_or_else(|_| ProbeOutcome {
                measured: None,
                result: Err(ProbeRefusal::refused("the probe thread panicked")),
            }),
            Err(error) => ProbeOutcome {
                measured: None,
                result: Err(ProbeRefusal::refused(format!(
                    "cannot start the probe thread: {error}"
                ))),
            },
        }
    })
}

/// Runs the qualification on a new thread pinned to an idle, low-numbered CPU.
/// Returns the report, or the reason v3 cannot be offered on this host.
pub fn qualify(options: ProbeOptions) -> Result<ProbeReport, ProbeRefusal> {
    // The lock serializes probes of every Hermit build of this user
    // (they contend for the same pinned CPU), so its name is per user
    // only. It lives in the coordination directory, which per-test
    // TMPDIR isolation cannot split
    // ([`crate::host_qualification::coordination_dir`]).
    qualify_bounded(options, CALIBRATION_BUDGET, None, CalibrationSource::Cached).result
}

/// [`qualify`] measuring its calibration fresh: no calibration-cache load
/// or store, and no decided cache either.
pub fn qualify_fresh(options: ProbeOptions) -> Result<ProbeReport, ProbeRefusal> {
    qualify_bounded(options, CALIBRATION_BUDGET, None, CalibrationSource::Fresh).result
}

/// [`qualify`] with its lock path and probe runner named, for tests.
/// Probes pin themselves to the same CPU, so two at once would switch
/// each other out until both refused; they serialize per user on
/// `lock_path`. This layer always measures when called; the
/// decided-only cache in admission decides whether to call it,
/// rechecks under this lock, and publishes a decided verdict
/// before the lock drops. Only decided verdicts are shared,
/// under a key binding every verdict input (the CPU actually
/// measured, XCR0 and leaf 0xD/OSPKE, perf availability, the
/// measurement parameters); an undecided outcome is never shared.
#[cfg(test)]
fn qualify_serialized(
    options: ProbeOptions,
    lock_path: &std::path::Path,
    run: impl FnOnce(ProbeOptions) -> Result<ProbeReport, ProbeRefusal>,
) -> Result<ProbeReport, ProbeRefusal> {
    let started = options.started.unwrap_or_else(std::time::Instant::now);
    qualify_serialized_within(
        options,
        lock_path,
        started,
        CALIBRATION_BUDGET,
        None,
        |options| ProbeOutcome {
            // No hooks run on this test-only path, so no
            // measured facts are captured for a store that
            // cannot happen.
            measured: None,
            result: run(options),
        },
    )
    .result
}

/// `qualify_serialized` within one total clock: the lock wait
/// gets only what remains of `budget` from `started`, the probe
/// thread's own budget clock is backdated so its calibration
/// checks expire at the same instant, and a decided verdict
/// stored by the holder we waited behind is rechecked before
/// any measuring.
fn qualify_serialized_within(
    mut options: ProbeOptions,
    lock_path: &std::path::Path,
    started: std::time::Instant,
    budget: std::time::Duration,
    hooks: Option<&DecidedHooks<'_>>,
    run: impl FnOnce(ProbeOptions) -> ProbeOutcome,
) -> CachedProbe {
    let mut cached = false;
    let result = (|| {
        if !(MIN_REPETITIONS..=MAX_REPETITIONS).contains(&options.repetitions) {
            return Err(ProbeRefusal::refused(format!(
                "the probe needs {MIN_REPETITIONS} to {MAX_REPETITIONS} repetitions, not {}",
                options.repetitions
            )));
        }
        // The refuse-only test seam, before measuring: with it unset
        // nothing here runs.
        if std::env::var_os(XCR0_EXTRA_TEST_ENV).is_some() {
            // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
            let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
            check_forced_extra_bits(xcr0)?;
        }
        let remaining = budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(deadline_refusal(budget));
        }
        let _serialized = ProbeLock::acquire_within(lock_path, remaining)?;
        check_probe_deadline(started, budget)?;
        if let Some(hit) = hooks.and_then(|hooks| (hooks.recheck)()) {
            // The deadline check comes first: past it this call returns
            // its own undecided refusal, not the cached verdict.
            check_probe_deadline(started, budget)?;
            cached = true;
            return hit;
        }
        check_probe_deadline(started, budget)?;
        let remaining = budget.saturating_sub(started.elapsed());
        let backdated = std::time::Instant::now()
            .checked_sub(CALIBRATION_BUDGET.saturating_sub(remaining))
            .unwrap_or_else(std::time::Instant::now);
        check_probe_deadline(backdated, CALIBRATION_BUDGET)?;
        // Measuring for real, after the final miss: only now does
        // the caller announce that qualification takes seconds.
        if let Some(hooks) = hooks {
            (hooks.announce)();
        }
        options.started = Some(backdated);
        // One clock for the whole call: the matrix shares the same
        // budget instant the calibration checks expire at.
        options.deadline = Some(CALIBRATION_BUDGET);
        let outcome = run(options);
        // Publish BEFORE the lock drops, so the next waiter's
        // under-lock recheck already sees this verdict. The store
        // hook refuses to START a publication after the deadline;
        // a store already in flight may still complete past it,
        // and this call then returns the deadline refusal below
        // while later runs may reuse that stored verdict.
        if let Some(hooks) = hooks {
            (hooks.store)(outcome.measured.as_ref(), &outcome.result);
        }
        check_probe_deadline(started, budget)?;
        outcome.result
    })();
    CachedProbe { result, cached }
}

/// An exclusive `flock` on a per-user file in the coordination
/// directory ([`crate::host_qualification::coordination_dir`]),
/// held for one probe.
struct ProbeLock {
    _file: std::fs::File,
}

impl ProbeLock {
    fn open(path: &std::path::Path) -> Result<std::fs::File, ProbeRefusal> {
        use std::os::unix::fs::OpenOptionsExt;
        // The path is predictable and in a shared temporary directory, as
        // for `host_qualification::locked`: neither follow a link planted
        // there nor block opening a FIFO planted there, and lock only a
        // regular file. The file is never unlinked, so every process
        // locks the same inode.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| {
                ProbeRefusal::refused(format!(
                    "cannot open the probe lock {}: {e}",
                    path.display()
                ))
            })?;
        let is_file = file
            .metadata()
            .map_err(|e| {
                ProbeRefusal::refused(format!(
                    "cannot stat the probe lock {}: {e}",
                    path.display()
                ))
            })?
            .is_file();
        if !is_file {
            return Err(ProbeRefusal::refused(format!(
                "the probe lock {} is not a regular file",
                path.display()
            )));
        }
        Ok(file)
    }

    #[cfg(test)]
    fn acquire(path: &std::path::Path) -> Result<Self, ProbeRefusal> {
        Self::acquire_within(path, PROBE_LOCK_WAIT)
    }

    /// The lock, waiting at most `wait` for a holder to finish: an
    /// unbounded queue behind a stuck or merely slow probe would
    /// hang every later qualification with it (dh-jqhfx), so past
    /// the bound the wait refuses by name instead.
    fn acquire_within(
        path: &std::path::Path,
        wait: std::time::Duration,
    ) -> Result<Self, ProbeRefusal> {
        use std::os::fd::AsRawFd;
        let file = Self::open(path)?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            // SAFETY: the descriptor is open for the duration of the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(ProbeLock { _file: file });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(ProbeRefusal::refused(format!(
                    "cannot lock {}: {error}",
                    path.display()
                )));
            }
            if std::time::Instant::now() >= deadline {
                return Err(lock_wait_refusal(path, wait));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The lock if no probe holds it, `None` if one does. An open or lock
    /// failure other than contention is the refusal
    /// `ProbeLock::acquire` reports. Test-only: production
    /// queues on the lock within its budget and rechecks the
    /// decided cache under it, instead of polling the lock.
    #[cfg(test)]
    fn try_acquire(path: &std::path::Path) -> Result<Option<Self>, ProbeRefusal> {
        use std::os::fd::AsRawFd;
        let file = Self::open(path)?;
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(ProbeLock { _file: file }));
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        Err(ProbeRefusal::refused(format!(
            "cannot lock {}: {error}",
            path.display()
        )))
    }
}

fn pin_to(cpu: usize) -> Result<(), ProbeRefusal> {
    // SAFETY: cpu_set_t is plain data; CPU_SET writes within it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) != 0 {
            return Err(ProbeRefusal::refused(format!(
                "cannot pin the probe to CPU {cpu}: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

/// The CPU the probe pins itself to: over 100 ms of /proc/stat, the
/// lowest-numbered allowed CPU that was idle for at least [`IDLE_ENOUGH`] of the
/// interval, or, when none was, the idlest allowed CPU. Idle, so that the
/// calibration spins and the trials are not switched out by other work: with
/// all of a loaded machine's low-numbered CPUs busy, every spin failed.
/// Low-numbered among those, because each reload trial reads /proc/schedstat
/// up to the chosen CPU's line, which costs about 80 us at CPU 15 and 1.3 ms at
/// CPU 300.
/// The CPUs rotation may still try: the allowed set read ONCE,
/// before any pin, minus the CPUs already tried. Pure, so the
/// rotation-sees-other-CPUs property is unit-tested: reading
/// affinity after pinning to the first CPU would see only it.
fn rotation_candidates(allowed: &[usize], excluded: &[usize]) -> Vec<usize> {
    allowed
        .iter()
        .copied()
        .filter(|cpu| !excluded.contains(cpu))
        .collect()
}

fn probe_cpu_excluding(allowed: &[usize], excluded: &[usize]) -> Result<usize, ProbeRefusal> {
    let allowed = rotation_candidates(allowed, excluded);
    let read = || {
        std::fs::read_to_string("/proc/stat")
            .map_err(|e| ProbeRefusal::refused(format!("cannot read /proc/stat: {e}")))
    };
    let before = read()?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    let after = read()?;
    let nohz = nohz_full_cpus();
    choose_probe_cpu(&allowed, &before, &after, &nohz).ok_or_else(|| {
        ProbeRefusal::refused(
            if !allowed.is_empty() && allowed.iter().all(|cpu| nohz.contains(cpu)) {
                "every CPU the probe may run on is tickless (nohz_full): its local \
                 timer is not periodic, so the counter cannot bind"
            } else {
                "the probe may run on no CPU"
            },
        )
    })
}

/// The fraction of the sampled interval a CPU must have been idle for
/// [`probe_cpu_excluding`] to prefer it by number rather than by idleness.
const IDLE_ENOUGH: f64 = 0.95;

/// [`probe_cpu_excluding`]'s choice among `allowed`, from two /proc/stat texts.
fn choose_probe_cpu(
    allowed: &[usize],
    before: &str,
    after: &str,
    nohz_full: &[usize],
) -> Option<usize> {
    // A tickless CPU cannot bind the counter; never choose one.
    let allowed: Vec<usize> = allowed
        .iter()
        .copied()
        .filter(|cpu| !nohz_full.contains(cpu))
        .collect();
    // (idle and iowait, all fields) jiffies of one CPU line.
    let times = |text: &str, cpu: usize| -> Option<(u64, u64)> {
        let want = format!("cpu{cpu} ");
        let line = text.lines().find(|line| line.starts_with(&want))?;
        let fields: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|field| field.parse().ok())
            .collect();
        Some((fields.get(3)? + fields.get(4)?, fields.iter().sum()))
    };
    let idle = |cpu: usize| -> (u64, u64) {
        match (times(after, cpu), times(before, cpu)) {
            (Some((idle_a, all_a)), Some((idle_b, all_b))) => {
                (idle_a.saturating_sub(idle_b), all_a.saturating_sub(all_b))
            }
            _ => (0, 0),
        }
    };
    allowed
        .iter()
        .copied()
        .find(|cpu| {
            let (idle, all) = idle(*cpu);
            all > 0 && idle as f64 >= IDLE_ENOUGH * all as f64
        })
        .or_else(|| {
            allowed
                .iter()
                .copied()
                .max_by_key(|cpu| (idle(*cpu).0, std::cmp::Reverse(*cpu)))
        })
}

/// The CPUs this thread may run on, in order.
fn allowed_cpus() -> Result<Vec<usize>, ProbeRefusal> {
    // SAFETY: cpu_set_t is plain data that sched_getaffinity fills.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) != 0 {
            return Err(ProbeRefusal::refused(format!(
                "cannot read the probe's CPU affinity: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok((0..libc::CPU_SETSIZE as usize)
            .filter(|cpu| libc::CPU_ISSET(*cpu, &set))
            .collect())
    }
}

fn current_cpu() -> Result<usize, ProbeRefusal> {
    // SAFETY: sched_getcpu has no preconditions.
    let cpu = unsafe { libc::sched_getcpu() };
    usize::try_from(cpu).map_err(|_| ProbeRefusal::refused("sched_getcpu failed"))
}

/// Waits until the peer thread has published its tid. A peer that ended
/// before that (it could not pin itself, say) is joined and refused, so that
/// the probe never waits for replies from a thread that is gone.
fn await_peer_start(
    tid: &AtomicU64,
    handle: std::thread::JoinHandle<Result<u32, ProbeRefusal>>,
) -> Result<std::thread::JoinHandle<Result<u32, ProbeRefusal>>, ProbeRefusal> {
    while tid.load(Ordering::SeqCst) == 0 && !handle.is_finished() {
        std::thread::yield_now();
    }
    if tid.load(Ordering::SeqCst) != 0 {
        return Ok(handle);
    }
    let ended = handle
        .join()
        .map_err(|_| ProbeRefusal::refused("the peer thread panicked"))?;
    Err(match ended {
        Err(why) => why.map_why(|why| format!("the peer thread did not start: {why}")),
        Ok(status) => ProbeRefusal::refused(format!("the peer thread ended at once: {status}")),
    })
}

/// Closes the peer's reply descriptor, at most once.
fn close_peer_reply(fd: &AtomicI32) {
    let fd = fd.swap(-1, Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: the swap hands the descriptor to exactly one closer.
        unsafe { libc::close(fd) };
    }
}

fn minimum(samples: usize, f: impl Fn() -> u64) -> u64 {
    (0..samples).map(|_| f()).min().unwrap_or(u64::MAX)
}

struct Probe {
    cpu: usize,
    layout: Layout,
    counter: IrqCounter,
    save: [Box<Area>; 3],
    first: Box<Area>,
    image: Box<Area>,
    peer_image: Box<Area>,
    /// XRSTOR images holding the arm's and the peer's dirty MPX values;
    /// filled (and used) only when `mpx` holds. The peer's image is read
    /// only through the raw pointer in its `PeerCtx`; this box keeps it
    /// alive for the peer thread's lifetime.
    arm_mpx: Box<Area>,
    _peer_mpx: Box<Area>,
    mpx: bool,
    ones: Box<Area>,
    to_peer: [i32; 2],
    from_peer: [i32; 2],
    /// The write end of `from_peer`, which the peer closes when its loop fails,
    /// so that a probe arm waiting for a reply reads end-of-file instead of
    /// blocking; -1 once closed.
    peer_reply_fd: Arc<AtomicI32>,
    /// Whether RDPKRU and WRPKRU may run (see [`pkru_usable`]).
    pkru: bool,
    peer: Box<PeerCtx>,
    tgid: i32,
    tid: i32,
    seq: u8,
    forced_exit: bool,
    reload_bound: u64,
    report: ProbeReport,
    /// When this probe started, for [`PROBE_WALL_DEADLINE`].
    started: std::time::Instant,
    deadline: std::time::Duration,
    /// Where this run's calibration may come from ([`CalibrationSource`]).
    source: CalibrationSource,
    /// Whether this host presents as running under a hypervisor.
    hypervisor: bool,
    /// The CPUs this process may run on, read before the first pin.
    allowed: Vec<usize>,
}

impl Probe {
    fn run_with_measured_facts(options: ProbeOptions, source: CalibrationSource) -> ProbeOutcome {
        let mut measured = None;
        let result = Self::run_inner(options, &mut measured, source);
        ProbeOutcome { measured, result }
    }

    fn run_inner(
        options: ProbeOptions,
        measured: &mut Option<MeasuredFacts>,
        source: CalibrationSource,
    ) -> Result<ProbeReport, ProbeRefusal> {
        let probe_started = options.started.unwrap_or_else(std::time::Instant::now);
        let layout = Layout::host()?;
        check_forced_extra_bits(layout.xcr0)?;
        let mpx = layout.xcr0 & MPX_COMPONENTS == MPX_COMPONENTS;
        if mpx && mpx_offsets(&layout).is_none() {
            return Err(ProbeRefusal::refused(format!(
                "XCR0 {:#x} enables MPX but CPUID leaf 0xD leaves no room for \
                 BNDREGS and BNDCSR in the probe's save area",
                layout.xcr0
            )));
        }
        let pkru = pkru_usable(layout.xcr0, native_ospke())?;
        let cases = case_list(layout.xcr0)?;
        if cases.len() != expected_case_count(layout.xcr0) {
            return Err(ProbeRefusal::refused(format!(
                "the probe built {} cases for XCR0 {:#x}, expected {}",
                cases.len(),
                layout.xcr0,
                expected_case_count(layout.xcr0)
            )));
        }
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        // Calibration chooses the probe's CPU: a CPU that has not
        // begun deciding (few used windows, or none of them
        // near-exclusive) is abandoned early and the next candidate -
        // re-sampled, excluding every CPU already tried - is
        // calibrated instead. The CPU that calibrates is the CPU
        // the whole probe then runs on: pin, peer and the reload
        // certificate's schedstat line all follow it. A decided
        // refusal on any CPU ends the probe at once; only
        // did-not-finish rotates.
        let allowed = allowed_cpus()?;
        let (cpu, counter, calibration) = {
            // Read once, before the first pin: afterwards this
            // thread's affinity is the pinned CPU alone, and
            // rotation would see no other candidate.
            let mut tried: Vec<usize> = Vec::new();
            let mut last_undecided: Option<ProbeRefusal> = None;
            loop {
                // One overall calibration budget across every CPU
                // tried: past it the named did-not-finish returns
                // at once, well before any per-case test bound
                // could kill the run unnamed.
                if let Some(why) = &last_undecided
                    && !rotation_continues(probe_started.elapsed(), CALIBRATION_BUDGET)
                {
                    return Err(why.clone());
                }
                let cpu = match probe_cpu_excluding(&allowed, &tried) {
                    Ok(cpu) => cpu,
                    Err(why) => return Err(last_undecided.unwrap_or(why)),
                };
                pin_to(cpu)?;
                // Bind the layout actually used to this pinned
                // CPU: a layout read elsewhere that differs here
                // is undecided, never a measurement under the
                // wrong layout.
                if Layout::host()? != layout {
                    return Err(ProbeRefusal::did_not_finish(format!(
                        "the XSAVE layout read on CPU {cpu} differs from the \
                         layout the probe measured with: {DID_NOT_FINISH_MARKER}"
                    )));
                }
                *measured = Some(MeasuredFacts {
                    cpu,
                    identity: cpu_identity(cpu),
                    facts: decided_key_facts(layout.xcr0, &options),
                });
                // Re-check after the candidate sampling: the budget
                // can run out inside it, and the first CPU's summary
                // must remain the final reason rather than the
                // generic deadline text of a later entry check.
                if let Some(why) = &last_undecided
                    && !rotation_continues(probe_started.elapsed(), CALIBRATION_BUDGET)
                {
                    return Err(why.clone());
                }
                match open_calibrated_counter(
                    cpu,
                    0,
                    probe_started,
                    CALIBRATION_BUDGET,
                    source,
                    hypervisor,
                    &allowed,
                ) {
                    Ok((counter, calibration)) => break (cpu, counter, calibration),
                    Err(CalibrateError::DidNotFinish(why)) => {
                        tracing::info!("xinuse probe: calibration undecided on CPU {cpu}: {why}");
                        tried.push(cpu);
                        // The first summary stays the final reason: a
                        // later generic entry-check text must not
                        // replace a window diagnosis already gathered.
                        if last_undecided.is_none() {
                            last_undecided = Some(why);
                        }
                    }
                    Err(CalibrateError::Refused(why)) => return Err(why),
                }
            }
        };
        let forced_exit = options.forced_exit.unwrap_or(hypervisor);

        let mut save = [Area::boxed(), Area::boxed(), Area::boxed()];
        // A kernel round trip plus a full save and restore: the least a CPUID
        // exit to a hypervisor and back can cost.
        let syscall_min = minimum(1001, || unsafe { asm::hermit_xinuse_syscall_cycles() });
        let area = save[0].0.as_mut_ptr();
        let save_restore_min = minimum(1001, || unsafe {
            asm::hermit_xinuse_save_restore_cycles(area, layout.xcr0)
        });
        let reload_bound = syscall_min + save_restore_min;
        let cpuid_min = minimum(1001, || unsafe { asm::hermit_xinuse_cpuid_cycles() });
        if forced_exit && cpuid_min < reload_bound {
            return Err(ProbeRefusal::refused(format!(
                "v3 is not qualified under this hypervisor: CPUID does not exit \
                 (fastest of 1001 took {cpuid_min} cycles, under the {reload_bound}-cycle \
                 cost of a kernel round trip plus a full save and restore)"
            )));
        }

        let mut ones = Area::boxed();
        for (i, b) in ones.0.iter_mut().enumerate().take(64) {
            *b = (i as u8) | 0x81;
        }
        let mut to_peer = [0i32; 2];
        let mut from_peer = [0i32; 2];
        // SAFETY: each array has room for the two descriptors pipe2 writes.
        if unsafe { libc::pipe2(to_peer.as_mut_ptr(), libc::O_CLOEXEC) } != 0
            || unsafe { libc::pipe2(from_peer.as_mut_ptr(), libc::O_CLOEXEC) } != 0
        {
            return Err(ProbeRefusal::refused(format!(
                "cannot create the handshake pipes: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: getpid and gettid have no preconditions.
        let (tgid, tid) = unsafe { (libc::getpid(), libc::gettid()) };
        PROBE_TID.store(tid as u64, Ordering::SeqCst);
        install_signal_counter()?;
        let peer_image = Area::boxed();
        let mut arm_mpx = Area::boxed();
        let mut peer_mpx = Area::boxed();
        if mpx {
            fill_mpx_dirty_image(&mut arm_mpx, &layout, false);
            fill_mpx_dirty_image(&mut peer_mpx, &layout, true);
        }
        let peer = Box::new(PeerCtx {
            state: PeerState::DirtyPkruDiffers as u32,
            fd_in: to_peer[0],
            fd_out: from_peer[1],
            avx512: (layout.xcr0 & AVX512_COMPONENTS != 0) as u32,
            image: peer_image.0.as_ptr(),
            xcr0: layout.xcr0,
            ones: ones.0.as_ptr(),
            tgid,
            tid: 0,
            expected_cpu: cpu as u32,
            wrong_cpu: 0,
            status: 0,
            rounds: 0,
            byte: 0,
            reply: 0,
            pkru: u8::from(pkru),
            _pad: 0,
            cpu_out: 0,
            saved_pkru: 0,
            saved_mxcsr: 0,
            mpx_image: peer_mpx.0.as_ptr(),
            mpx: u8::from(mpx),
            _pad_tail: [0; 7],
        });
        let mut probe = Probe {
            cpu,
            report: ProbeReport {
                cpu,
                xcr0: layout.xcr0,
                cases: cases.len(),
                cells: 0,
                repetitions: options.repetitions,
                certified_pairs: 0,
                forced_exit,
                reload_bound,
                cpuid_min_cycles: cpuid_min,
                calibration,
                retried_references: 0,
                retried_reloads: 0,
                retried_exits: 0,
                counter_reopens: 0,
            },
            layout,
            counter,
            save,
            first: Area::boxed(),
            image: Area::boxed(),
            peer_image,
            arm_mpx,
            _peer_mpx: peer_mpx,
            mpx,
            ones,
            to_peer,
            from_peer,
            peer_reply_fd: Arc::new(AtomicI32::new(from_peer[1])),
            pkru,
            peer,
            tgid,
            tid,
            seq: 0,
            forced_exit,
            reload_bound,
            started: probe_started,
            deadline: options.deadline.unwrap_or(PROBE_WALL_DEADLINE),
            source,
            hypervisor,
            allowed,
        };
        if probe.report.calibration.starts_with("reused calibration") {
            tracing::info!(
                "xinuse probe: calibration reused on CPU {cpu} ({}); reload bound {reload_bound} cycles",
                probe.report.calibration
            );
        } else {
            tracing::info!(
                "xinuse probe: calibrated on CPU {cpu} ({}); reload bound {reload_bound} cycles",
                probe.report.calibration
            );
        }
        let matrix_started = std::time::Instant::now();
        let result = probe.with_peer(|probe| probe.matrix(&cases, options.repetitions));
        tracing::info!(
            "xinuse probe: matrix took {:?}: {} cells, retried {} reference, {} reload and {} exit trials",
            matrix_started.elapsed(),
            probe.report.cells,
            probe.report.retried_references,
            probe.report.retried_reloads,
            probe.report.retried_exits
        );
        close_peer_reply(&probe.peer_reply_fd);
        for fd in to_peer.into_iter().chain([from_peer[0]]) {
            // SAFETY: these descriptors were created above and are not used again.
            unsafe { libc::close(fd) };
        }
        result.map(|()| probe.report)
    }

    /// Runs `f` with the peer thread serving handshakes, then stops it.
    fn with_peer(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<(), ProbeRefusal>,
    ) -> Result<(), ProbeRefusal> {
        let cpu = self.cpu;
        let peer = &mut *self.peer as *mut PeerCtx as usize;
        let tid_slot = std::sync::Arc::new(AtomicU64::new(0));
        let tid_out = tid_slot.clone();
        let reply_fd = self.peer_reply_fd.clone();
        let handle = std::thread::Builder::new()
            .name("xinuse-peer".into())
            .spawn(move || -> Result<u32, ProbeRefusal> {
                pin_to(cpu)?;
                // SAFETY: gettid has no preconditions.
                let tid = unsafe { libc::gettid() };
                let peer = peer as *mut PeerCtx;
                // SAFETY: the probe thread keeps the context alive until this
                // thread is joined, and touches it only while this thread is
                // blocked in its handshake read.
                unsafe { (*peer).tid = tid };
                tid_out.store(tid as u64, Ordering::SeqCst);
                // SAFETY: as above.
                let status = unsafe { asm::hermit_xinuse_peer_loop(peer) };
                if ArmStatus::from_raw(status) != Some(ArmStatus::Ok) {
                    // A probe arm may be waiting for this peer's reply: close
                    // the only write end so that its read ends.
                    close_peer_reply(&reply_fd);
                }
                Ok(status)
            })
            .map_err(|e| ProbeRefusal::refused(format!("cannot start the peer thread: {e}")))?;
        let handle = await_peer_start(&tid_slot, handle)?;
        let result = f(self);
        let exit = [asm::PEER_EXIT];
        // SAFETY: writes one byte from a live buffer to our pipe.
        let wrote = unsafe { libc::write(self.to_peer[1], exit.as_ptr().cast(), 1) };
        let joined = handle
            .join()
            .map_err(|_| ProbeRefusal::refused("the peer thread panicked"))?;
        let status = joined?;
        result?;
        if wrote != 1 {
            return Err(ProbeRefusal::refused("could not stop the peer thread"));
        }
        match ArmStatus::from_raw(status) {
            Some(ArmStatus::Ok) => {}
            other => {
                return Err(ProbeRefusal::refused(format!(
                    "the peer thread failed: {other:?}"
                )));
            }
        }
        if self.peer.wrong_cpu != 0 {
            return Err(ProbeRefusal::refused(format!(
                "the peer ran off CPU {cpu} in {} of {} rounds",
                self.peer.wrong_cpu, self.peer.rounds
            )));
        }
        Ok(())
    }

    fn matrix(&mut self, cases: &[Case], repetitions: u32) -> Result<(), ProbeRefusal> {
        let peer_states = [
            PeerState::DirtyPkruDiffers,
            PeerState::DirtyWrpkruZero,
            PeerState::XrstorInitAll,
            PeerState::DirtyPkruHeaderLoaded,
            PeerState::DirtyPkruSigreturn,
            PeerState::InitValuesAllHeaderBits,
        ];
        let pkru = self.layout.xcr0 & (1 << PKRU_COMPONENT) != 0;
        for case in cases {
            for peer in peer_states {
                if !pkru
                    && matches!(
                        peer,
                        PeerState::DirtyWrpkruZero
                            | PeerState::DirtyPkruHeaderLoaded
                            | PeerState::DirtyPkruSigreturn
                    )
                {
                    continue;
                }
                for mxcsr in MXCSR_VALUES {
                    check_probe_deadline(self.started, self.deadline)?;
                    self.cell(case, peer, mxcsr, repetitions)?;
                    self.report.cells += 1;
                }
            }
        }
        let expected = self.report.cells as u64 * u64::from(repetitions);
        if self.report.certified_pairs != expected {
            return Err(ProbeRefusal::refused(format!(
                "the probe certified {} pairs, expected {expected}",
                self.report.certified_pairs
            )));
        }
        Ok(())
    }

    fn cell(
        &mut self,
        case: &Case,
        peer: PeerState,
        mxcsr: u32,
        repetitions: u32,
    ) -> Result<(), ProbeRefusal> {
        let where_ = || format!("case {}, peer {peer:?}, MXCSR {mxcsr:#x}", case.name());
        let size = self.layout.size;
        for repetition in 0..repetitions {
            self.trial(case, Mode::Reference, peer, mxcsr, 0)
                .map_err(|e| e.map_why(|why| format!("{why} ({})", where_())))?;
            self.check_reached(case, &where_)?;
            self.trial(case, Mode::Reload, peer, mxcsr, 1)
                .map_err(|e| e.map_why(|why| format!("{why} ({})", where_())))?;
            self.compare(0, 1, FPU_RELOAD_INSTABILITY, &where_)?;
            if self.forced_exit {
                self.trial(case, Mode::ForcedExit, peer, mxcsr, 2)
                    .map_err(|e| e.map_why(|why| format!("{why} ({})", where_())))?;
                self.compare(0, 2, HYPERVISOR_EXIT_INSTABILITY, &where_)?;
            }
            if repetition == 0 {
                self.first.0[..size + 4].copy_from_slice(&self.save[0].0[..size + 4]);
            } else if self.first.0[..size + 4] != self.save[0].0[..size + 4] {
                return Err(ProbeRefusal::refused(format!(
                    "{REPETITIONS_INSTABILITY} the reference image changed \
                     at repetition {repetition} ({})",
                    where_()
                )));
            }
            self.report.certified_pairs += 1;
        }
        Ok(())
    }

    /// Runs one arm into save area `slot` until its certificate holds.
    fn trial(
        &mut self,
        case: &Case,
        mode: Mode,
        peer: PeerState,
        mxcsr: u32,
        slot: usize,
    ) -> Result<(), ProbeRefusal> {
        for _attempt in 0..MAX_ATTEMPTS {
            check_probe_deadline(self.started, self.deadline)?;
            self.prepare_image(case, mxcsr);
            self.prepare_peer(peer);
            clear(&mut self.save[slot]);
            self.seq = (self.seq + 1) % asm::PEER_EXIT;
            let mut ctx = ArmCtx {
                kind: case.kind as u32,
                component: case.component,
                mxcsr,
                mode: mode as u32,
                xcr0: self.layout.xcr0,
                save_area: self.save[slot].0.as_mut_ptr(),
                image: self.image.0.as_ptr(),
                fd_to_peer: self.to_peer[1],
                fd_from_peer: self.from_peer[0],
                tgid: self.tgid,
                tid: self.tid,
                ones: self.ones.0.as_ptr(),
                pkru_out: 0,
                avx512: (self.layout.xcr0 & AVX512_COMPONENTS != 0) as u32,
                cpuid_cycles: 0,
                seq: self.seq,
                reply: 0,
                pkru: u8::from(self.pkru),
                _pad: 0,
                status: 0,
                saved_pkru: 0,
                saved_mxcsr: 0,
                mpx_image: self.arm_mpx.0.as_ptr(),
                mpx: u8::from(self.mpx),
                _pad_tail: [0; 7],
            };
            let probe_signals = PROBE_SIGNALS.load(Ordering::SeqCst);
            let peer_signals = PEER_SIGNALS.load(Ordering::SeqCst);
            let timeslices = match mode {
                Mode::Reload => cpu_timeslices(self.cpu)?,
                _ => 0,
            };
            let switches = switches_and_faults()?;
            let irqs = match self.counter.read() {
                Ok(irqs) => irqs,
                Err(e) => {
                    self.reopen_counter(e)?;
                    continue;
                }
            };
            // SAFETY: the context and every buffer it points at outlive the call.
            let status = unsafe { asm::hermit_xinuse_arm(&mut ctx) };
            let irqs_after = match self.counter.read() {
                Ok(irqs) => irqs,
                Err(e) => {
                    self.reopen_counter(e)?;
                    continue;
                }
            };
            let switches_after = switches_and_faults()?;
            let timeslices_after = match mode {
                Mode::Reload => cpu_timeslices(self.cpu)?,
                _ => 0,
            };
            if current_cpu()? != self.cpu {
                return Err(ProbeRefusal::refused(format!(
                    "the probe thread ran off CPU {}",
                    self.cpu
                )));
            }
            match ArmStatus::from_raw(status) {
                Some(ArmStatus::Ok) => {}
                other => {
                    return Err(ProbeRefusal::refused(format!(
                        "a probe arm failed: {other:?}"
                    )));
                }
            }
            // A sigreturn trial must actually take its signal; a peer round
            // that sends one must too.
            if case.kind == Kind::Sigreturn
                && PROBE_SIGNALS.load(Ordering::SeqCst) != probe_signals + 1
            {
                return Err(ProbeRefusal::refused(
                    "the sigreturn case's signal was not delivered",
                ));
            }
            if mode == Mode::Reload
                && peer == PeerState::DirtyPkruSigreturn
                && PEER_SIGNALS.load(Ordering::SeqCst) != peer_signals + 1
            {
                return Err(ProbeRefusal::refused(
                    "the peer's sigreturn signal was not delivered",
                ));
            }
            self.save[slot].0[self.layout.size..self.layout.size + 4]
                .copy_from_slice(&ctx.pkru_out.to_le_bytes());
            let certified = match mode {
                Mode::Reference => switches_after == switches && irqs_after == irqs,
                // Exactly the peer's timeslice and then ours: no other task,
                // with its own PKRU, ran between them.
                Mode::Reload => timeslices_after - timeslices == 2,
                Mode::ForcedExit => {
                    switches_after == switches
                        && irqs_after == irqs
                        && ctx.cpuid_cycles >= self.reload_bound
                }
            };
            if certified {
                return Ok(());
            }
            match mode {
                Mode::Reference => self.report.retried_references += 1,
                Mode::Reload => self.report.retried_reloads += 1,
                Mode::ForcedExit => self.report.retried_exits += 1,
            }
        }
        Err(inconclusive_refusal(mode, MAX_ATTEMPTS))
    }

    /// Replaces a counter that failed a read (another PMU user kept it off the
    /// PMU, so its coverage is broken for good) with a newly opened and
    /// calibrated one. The trial in progress is discarded. Refuses after
    /// [`MAX_COUNTER_REOPENS`].
    fn reopen_counter(&mut self, why: irq_counter::CounterRefusal) -> Result<(), ProbeRefusal> {
        self.report.counter_reopens += 1;
        if self.report.counter_reopens > MAX_COUNTER_REOPENS {
            return Err(unreliable_refusal(&why.to_string(), MAX_COUNTER_REOPENS));
        }
        let (counter, calibration) = open_calibrated_counter(
            self.cpu,
            self.report.counter_reopens,
            self.started,
            self.deadline,
            self.source,
            self.hypervisor,
            &self.allowed,
        )
        .map_err(CalibrateError::into_refusal)?;
        self.counter = counter;
        self.report.calibration = calibration;
        Ok(())
    }

    fn prepare_image(&mut self, case: &Case, mxcsr: u32) {
        match case.kind {
            Kind::XrstorInit => fill_standard_image(&mut self.image, mxcsr, 0),
            Kind::XrstorHeaderSet => {
                fill_standard_image(&mut self.image, mxcsr, 1 << case.component)
            }
            Kind::CompactedXrstorInit => {
                fill_compacted_image(&mut self.image, mxcsr, self.layout.xcr0)
            }
            Kind::FxrstorInit => fill_fx_image(&mut self.image, mxcsr),
            _ => {}
        }
    }

    fn prepare_peer(&mut self, peer: PeerState) {
        let header = match peer {
            PeerState::DirtyPkruHeaderLoaded => 1 << PKRU_COMPONENT,
            PeerState::InitValuesAllHeaderBits => self.layout.xcr0,
            _ => 0,
        };
        fill_standard_image(&mut self.peer_image, 0x1f80, header);
        // The peer is blocked in its handshake read, so it sees this before it
        // acts on the next byte.
        self.peer.state = peer as u32;
    }

    /// Condition C7: the reference reached the case's intended state.
    fn check_reached(&self, case: &Case, where_: &dyn Fn() -> String) -> Result<(), ProbeRefusal> {
        let image = &self.save[0].0[..self.layout.size];
        let pkru = u32::from_le_bytes(
            self.save[0].0[self.layout.size..self.layout.size + 4]
                .try_into()
                .unwrap(),
        );
        for component in 0..64 {
            let bit = 1u64 << component;
            if case.targets & bit != 0 && !self.layout.is_initial(image, pkru, component) {
                return Err(ProbeRefusal::refused(format!(
                    "the probe case did not bring component {component} to its initial state ({})",
                    where_()
                )));
            }
            if case.live & bit != 0 && self.layout.is_initial(image, pkru, component) {
                return Err(ProbeRefusal::refused(format!(
                    "the probe case left component {component} initial where it should be live ({})",
                    where_()
                )));
            }
        }
        Ok(())
    }

    /// Refuses, led by `lead` verbatim, when the two save images differ.
    fn compare(
        &self,
        reference: usize,
        other: usize,
        lead: &str,
        where_: &dyn Fn() -> String,
    ) -> Result<(), ProbeRefusal> {
        let n = self.layout.size + 4;
        if self.save[reference].0[..n] == self.save[other].0[..n] {
            return Ok(());
        }
        let header =
            |slot: usize| u64::from_le_bytes(self.save[slot].0[512..520].try_into().unwrap());
        let offset = (0..n)
            .find(|i| self.save[reference].0[*i] != self.save[other].0[*i])
            .unwrap_or(0);
        Err(ProbeRefusal::refused(format!(
            "{lead} XSTATE_BV {:#x} against {:#x}, first difference at save-area byte {offset} ({})",
            header(reference),
            header(other),
            where_()
        )))
    }
}

fn install_signal_counter() -> Result<(), ProbeRefusal> {
    // SAFETY: the handler only calls gettid and updates atomics.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = count_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(SIGUSR1, &action, std::ptr::null_mut()) != 0 {
            return Err(ProbeRefusal::refused(format!(
                "cannot install the probe's SIGUSR1 handler: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, SIGUSR1);
        if libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(ProbeRefusal::refused(
                "cannot unblock SIGUSR1 for the probe",
            ));
        }
    }
    Ok(())
}

/// How many times a counter that lost PMU coverage may be replaced.
const MAX_COUNTER_REOPENS: u32 = 5;

/// A calibration that ended without a verdict about the counter,
/// distinguished from every refusal that decided something: the
/// caller in `Probe::run` may try another CPU, and no
/// classifier may ever treat it as a host fact.
enum CalibrateError {
    Refused(ProbeRefusal),
    DidNotFinish(ProbeRefusal),
}

impl CalibrateError {
    fn into_refusal(self) -> ProbeRefusal {
        match self {
            CalibrateError::Refused(why) | CalibrateError::DidNotFinish(why) => why,
        }
    }
}

/// Opens the interrupt counter and calibrates it. A counter that fails a read
/// during calibration is replaced, up to [`MAX_COUNTER_REOPENS`] times in all.
fn open_calibrated_counter(
    cpu: usize,
    reopens: u32,
    started: std::time::Instant,
    bound: std::time::Duration,
    source: CalibrationSource,
    hypervisor: bool,
    allowed: &[usize],
) -> Result<(IrqCounter, String), CalibrateError> {
    let mut reopens = reopens;
    loop {
        check_probe_deadline(started, bound).map_err(CalibrateError::DidNotFinish)?;
        let counter = IrqCounter::open(CpuModel::host())
            .map_err(|e| CalibrateError::Refused(ProbeRefusal::refused(e.to_string())))?;
        match calibrate_or_reuse(
            source,
            || consult_calibration_cache(hypervisor),
            || calibrate(&counter, cpu, started, bound, allowed),
            |sums| store_calibration(cpu, hypervisor, sums),
        ) {
            Ok(calibration) => return Ok((counter, calibration)),
            Err(CalibrationFailure::CounterLost(why)) if reopens < MAX_COUNTER_REOPENS => {
                reopens += 1;
                tracing::debug!("xinuse probe: reopening the interrupt counter: {why}");
            }
            Err(CalibrationFailure::CounterLost(why)) => {
                // Refused here only means "do not rotate CPUs": the
                // refusal itself is typed undecided, so admission may
                // still retry the whole qualification once.
                return Err(CalibrateError::Refused(unreliable_refusal(
                    &why.to_string(),
                    MAX_COUNTER_REOPENS,
                )));
            }
            Err(CalibrationFailure::Refused(why)) => return Err(CalibrateError::Refused(why)),
            Err(CalibrationFailure::DidNotFinish(why)) => {
                return Err(CalibrateError::DidNotFinish(why));
            }
        }
    }
}

#[derive(Debug)]
enum CalibrationFailure {
    /// The counter lost PMU coverage; a new one may do better.
    CounterLost(irq_counter::CounterRefusal),
    Refused(ProbeRefusal),
    /// No verdict about the counter was reached on this CPU
    /// (attempts or the calibration sub-budget spent): another CPU
    /// may still decide, and nothing here is a host fact.
    DidNotFinish(ProbeRefusal),
}

/// Condition C11's binding calibration, judged by
/// [`irq_counter::calibration_verdict`] over accounted windows
/// ([`irq_counter::sum_windows`]): each used window's timer
/// interrupts are scaled by the share of it the probe thread ran
/// for - runtime from the counter's own enabled time - and only
/// windows whose CPU stayed busy (never idle, so its timer was
/// periodic) and within the read-share cap are summed. Host load
/// changes how many windows the sums need, never what they decide;
/// a window is discarded only where it cannot bind, or when its
/// counter read fails (the counter is then reopened).
///
/// Each window is short, [`CALIBRATION_SPIN`] at first, and starts
/// after a short sleep, which lets pending work on the CPU run
/// first. Windows are summed until the expected timer interrupts
/// reach [`irq_counter::MIN_CALIBRATION_TICKS`]. Up to
/// [`CALIBRATION_ATTEMPTS`] windows are tried. A window expecting
/// fewer than [`SHORT_SPIN_TICKS`] interrupts (a host with a lower
/// timer frequency, or one so loaded the thread barely ran), or
/// discarded for its read share, makes the next windows twice as
/// long, up to [`CALIBRATION_SPIN_MAX`] - longer windows also
/// dilute the fixed read cost below the read-share cap. A tickless
/// (nohz_full) CPU is refused by name before any window. A CPU with
/// fewer than two deciding windows - or none near-exclusive - in
/// the first [`CALIBRATION_ABANDON_WINDOWS`], or calibration past its
/// [`CALIBRATION_BUDGET`], ends in the named did-not-finish - the
/// caller rotates only within that same overall budget, and past
/// it the did-not-finish is the outcome. At extreme contention (a share below about
/// 2r/37, where r is the CPU-milliseconds one `/proc/interrupts`
/// read costs: 0.03 at 0.5 ms reads to 0.21 at 4 ms) no window can
/// both run at a deciding share and stay within the read-share cap,
/// so did-not-finish is the honest outcome there, never a verdict
/// about the counter.
/// One measured attempt, as the calibration loop consumes it: a
/// made window, or a wrapped/incomparable one that decides
/// nothing. The seam exists so tests drive the loop's own
/// abandonment and verdict decisions with planted windows;
/// production measures through [`measure_window`].
enum MeasuredWindow {
    Made(irq_counter::CalibrationWindow),
    Wrapped,
}

/// The calibration loop over an injected window source: budget
/// exits, recording, the ONE post-attempt abandonment decision
/// (counting wrapped windows), spin growth and the verdict.
/// `measure` receives the current spin and returns the window it
/// made plus the context-switch delta if the thread moved.
fn calibrate_with(
    cpu: usize,
    started: std::time::Instant,
    bound: std::time::Duration,
    mut spin: std::time::Duration,
    unavailable: Option<&str>,
    mut measure: impl FnMut(
        std::time::Duration,
    ) -> Result<(MeasuredWindow, Option<Switches>), CalibrationFailure>,
) -> Result<(String, irq_counter::CalibrationSums), CalibrationFailure> {
    let calibration_started = std::time::Instant::now();
    let mut lost_spins = Switches::default();
    let (mut switched, mut wrapped) = (0, 0);
    let mut recorded: Vec<irq_counter::CalibrationWindow> = Vec::new();
    let mut sum = irq_counter::CalibrationSums::default();
    let did_not_finish = |sum: &irq_counter::CalibrationSums,
                          windows_tried: usize,
                          switched: u32,
                          wrapped: u32,
                          lost_spins: &Switches|
     -> CalibrationFailure {
        CalibrationFailure::DidNotFinish(ProbeRefusal::did_not_finish(format!(
            "the interrupt-counter calibration on CPU {cpu} {DID_NOT_FINISH_MARKER} in \
             {windows_tried} windows: {} used windows expected {} local-timer \
             interrupts while the probe thread ran and {} on near-exclusive \
             windows (need {} of each), discarded {} \
             ({} idle, {} migrated, {} read share, {} below share floor, {} sibling idle) \
             and {wrapped} wrapped, \
             {switched} with the thread switched out or faulted in them ({} \
             involuntary and {} voluntary context switches and {} page faults \
             in all)",
            sum.used,
            sum.timer_expected(),
            sum.timer_near_expected(),
            irq_counter::MIN_CALIBRATION_TICKS,
            sum.discarded,
            sum.discarded_idle,
            sum.discarded_migrated,
            sum.discarded_outside,
            sum.discarded_share,
            sum.discarded_sibling,
            lost_spins.involuntary,
            lost_spins.voluntary,
            lost_spins.faults
        )))
    };
    for attempt in 0..CALIBRATION_ATTEMPTS {
        if started.elapsed() > bound || calibration_started.elapsed() > CALIBRATION_BUDGET {
            return Err(did_not_finish(
                &sum,
                attempt,
                switched,
                wrapped,
                &lost_spins,
            ));
        }
        check_probe_deadline(started, bound).map_err(CalibrationFailure::DidNotFinish)?;
        std::thread::sleep(CALIBRATION_PAUSE);
        let (measured, moved) = measure(spin)?;
        if let Some(delta) = moved {
            switched += 1;
            lost_spins.add(&delta);
        }
        let outside_before = sum.discarded_outside;
        let window = match measured {
            MeasuredWindow::Made(window) => Some(window),
            MeasuredWindow::Wrapped => {
                wrapped += 1;
                None
            }
        };
        if let Some(window) = window {
            recorded.push(window);
            sum = irq_counter::sum_windows(&recorded);
        }
        if abandon_after(attempt + 1, sum.used, sum.used_near) {
            return Err(did_not_finish(
                &sum,
                attempt + 1,
                switched,
                wrapped,
                &lost_spins,
            ));
        }
        let Some(window) = window else { continue };
        let expected =
            irq_counter::expected_timer(window.local_timer, window.runtime_us, window.wall_us);
        tracing::debug!(
            "xinuse probe calibration window: cpu={cpu} share={:.3} decision={} \
             near_exclusive={} read_outside={:.3} spin_ms={} wall_us={} counter={} \
             timer={} total={}",
            irq_counter::window_share(&window),
            irq_counter::window_discard_reason(&window).unwrap_or("used"),
            irq_counter::window_share(&window) >= irq_counter::NEAR_EXCLUSIVE_SHARE,
            window.outside,
            spin.as_millis(),
            window.wall_us,
            window.counter,
            window.local_timer,
            window.cpu_total,
        );
        if expected < SHORT_SPIN_TICKS as f64 || sum.discarded_outside > outside_before {
            spin = (spin * 2).min(CALIBRATION_SPIN_MAX);
        }
        let timer_expected = sum.timer_expected();
        if timer_expected < irq_counter::MIN_CALIBRATION_TICKS
            || sum.timer_near_expected() < irq_counter::MIN_CALIBRATION_TICKS
        {
            continue;
        }
        let allowance = sum.allowance();
        let cpu_total = sum.total_near;
        match (sum.verdict(), unavailable) {
            // The busy core is part of what the binding means where
            // the event needs it, in both directions. Without it an
            // overcount can't be told from the known received-event
            // effect, and a pass can't be trusted either, since that
            // same effect inflates the counter and can carry a
            // counter that misses interrupts over the lower bound.
            // Either way the calibration ends as did-not-finish, which
            // rotates and never caches. An undercount is different:
            // nothing measured says a missing busy core makes the
            // counter read low, and it's the unsafe direction, so it
            // refuses at once and doesn't get retried into a pass.
            (Err(why), Some(reason)) if why.starts_with(irq_counter::CALIBRATION_DECIDED) => {
                return Err(CalibrationFailure::DidNotFinish(
                    ProbeRefusal::did_not_finish(format!(
                        "the interrupt-counter calibration on CPU {cpu} \
                         {DID_NOT_FINISH_MARKER}: the core couldn't be kept busy \
                         ({reason}), so this disagreement isn't decided: {}",
                        why.strip_prefix(irq_counter::CALIBRATION_DECIDED)
                            .unwrap_or(&why)
                    )),
                ));
            }
            (Ok(()), Some(reason)) => {
                return Err(CalibrationFailure::DidNotFinish(
                    ProbeRefusal::did_not_finish(format!(
                        "the interrupt-counter calibration on CPU {cpu} \
                         {DID_NOT_FINISH_MARKER}: the sums met both bounds, but \
                         the core couldn't be kept busy ({reason}), and an \
                         inflated counter can carry one that misses interrupts \
                         over the lower bound"
                    )),
                ));
            }
            (Err(why), _) => {
                return Err(CalibrationFailure::Refused(ProbeRefusal::refused(
                    irq_counter::CounterRefusal::Calibration(why).to_string(),
                )));
            }
            (Ok(()), None) => {}
        }
        return Ok((
            format!(
                "counter {}, local timer {} expected while running ({} on the CPU, \
             {} on near-exclusive windows in all), allowance {} (cap {}), margins lower {} \
             upper {}, over {} used windows ({} discarded: {} idle, {} \
             migrated, {} read share, {} below share floor, {} sibling idle, {} wrapped) \
             ({:.1}% of the interval outside the counter)",
                sum.counter,
                timer_expected,
                sum.timer_total,
                cpu_total,
                allowance,
                timer_expected / irq_counter::ALLOWANCE_CAP_DIVISOR,
                (sum.counter + allowance).saturating_sub(timer_expected),
                (cpu_total + irq_counter::CALIBRATION_SLACK).saturating_sub(sum.counter_near),
                sum.used,
                sum.discarded + u64::from(wrapped),
                sum.discarded_idle,
                sum.discarded_migrated,
                sum.discarded_outside,
                sum.discarded_share,
                sum.discarded_sibling,
                wrapped,
                sum.outside() * 100.0
            ),
            sum,
        ));
    }
    Err(did_not_finish(
        &sum,
        CALIBRATION_ATTEMPTS,
        switched,
        wrapped,
        &lost_spins,
    ))
}

/// Every sibling hyperthread calibration must keep busy, or why it
/// can't. Pure, so the unavailable shapes are tested without a host.
/// An unavailable sibling never becomes a skip. Calibration still
/// runs so an undercount can refuse at once, but neither a pass nor
/// an overcount stands without the condition: both end as
/// did-not-finish rather than deciding the boot. An Intel host
/// whose every allowed CPU has a withheld sibling therefore can't
/// qualify, and each run repeats the search, since nothing caches
/// an undecided result.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Sibling {
    /// The core has no other hyperthread, so the probe's own spin
    /// already keeps it busy.
    None,
    /// Some sibling exists but this process may not run on it, so
    /// the rest of the core can't be kept busy.
    NotAllowed(usize),
    Available(Vec<usize>),
}

fn sibling_for(cpu: usize, siblings: &[usize], allowed: &[usize]) -> Sibling {
    let others: Vec<usize> = siblings.iter().copied().filter(|o| *o != cpu).collect();
    if others.is_empty() {
        return Sibling::None;
    }
    match others.iter().copied().find(|o| !allowed.contains(o)) {
        Some(other) => Sibling::NotAllowed(other),
        None => Sibling::Available(others),
    }
}

/// Whether a window's sibling evidence shows the core stayed busy:
/// the spinner itself ran, and the sibling CPU never went idle. The
/// heartbeat alone wouldn't do, since a spinner descheduled for most
/// of a window still advances it at the edges.
fn sibling_stayed_busy(heartbeat_advanced: bool, sibling_busy: bool) -> bool {
    heartbeat_advanced && sibling_busy
}

/// A thread spinning on the sibling hyperthread for one calibration.
/// Dropping it stops and joins the thread, so no spinner outlives the
/// measurement it was part of.
struct SiblingSpinner {
    cpu: usize,
    stop: Arc<AtomicBool>,
    heartbeat: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SiblingSpinner {
    /// One spinner on `other`, pinned before this returns, so a
    /// failed pin is a named error here rather than a heartbeat that
    /// never moves.
    fn spawn(other: usize) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let heartbeat = Arc::new(AtomicU64::new(0));
        let (thread_stop, thread_heartbeat) = (stop.clone(), heartbeat.clone());
        let (ready, pinned) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("xinuse-sibling".into())
            .spawn(move || {
                let pin = pin_to(other);
                let _ = ready.send(pin.as_ref().map(|_| ()).map_err(|e| e.to_string()));
                if pin.is_err() {
                    return;
                }
                while !thread_stop.load(Ordering::Relaxed) {
                    for _ in 0..4096 {
                        std::hint::spin_loop();
                    }
                    thread_heartbeat.fetch_add(1, Ordering::Relaxed);
                }
            })
            .map_err(|e| format!("the sibling spinner wouldn't start: {e}"))?;
        pinned
            .recv()
            .map_err(|_| "the sibling spinner died before pinning".to_string())?
            .map_err(|e| format!("the sibling spinner couldn't pin to CPU {other}: {e}"))?;
        Ok(Self {
            cpu: other,
            stop,
            heartbeat,
            handle: Some(handle),
        })
    }

    /// Spinners for every sibling where the event needs a busy core,
    /// or the reason the condition couldn't be established. The
    /// second value is `None` when it was established, AMD and
    /// single-thread cores included.
    fn start_all(cpu: usize, allowed: &[usize]) -> (Vec<Self>, Option<String>) {
        if !irq_counter::needs_busy_core(CpuModel::host()) {
            return (Vec::new(), None);
        }
        let list = match std::fs::read_to_string(format!(
            "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        )) {
            Ok(list) => list,
            Err(e) => {
                return (
                    Vec::new(),
                    Some(format!("the sibling list is unreadable: {e}")),
                );
            }
        };
        Self::from_list(cpu, &list, allowed)
    }

    /// Everything after the vendor check and the sysfs read, so the
    /// withheld, malformed and doesn't-name-this-CPU branches are
    /// tested on any host rather than only where Intel runs.
    fn from_list(cpu: usize, list: &str, allowed: &[usize]) -> (Vec<Self>, Option<String>) {
        let Some(siblings) = parse_cpu_list_checked(list.trim()) else {
            return (
                Vec::new(),
                Some(format!("the sibling list {:?} is malformed", list.trim())),
            );
        };
        if !siblings.contains(&cpu) {
            return (
                Vec::new(),
                Some(format!(
                    "the sibling list {siblings:?} doesn't name CPU {cpu}"
                )),
            );
        }
        let others = match sibling_for(cpu, &siblings, allowed) {
            Sibling::Available(others) => others,
            Sibling::None => return (Vec::new(), None),
            Sibling::NotAllowed(other) => {
                return (
                    Vec::new(),
                    Some(format!("sibling CPU {other} is outside the allowed set")),
                );
            }
        };
        let mut spinners = Vec::new();
        for other in others {
            match Self::spawn(other) {
                Ok(spinner) => spinners.push(spinner),
                Err(why) => return (Vec::new(), Some(why)),
            }
        }
        (spinners, None)
    }

    fn sample(&self) -> (u64, Option<u64>, Option<u64>) {
        (
            self.heartbeat.load(Ordering::Relaxed),
            cpu_idle_us(self.cpu),
            cpu_idle_usage(self.cpu),
        )
    }

    fn stayed_busy(
        &self,
        before: (u64, Option<u64>, Option<u64>),
        stat_before: &str,
        stat_after: &str,
        wall_us: u64,
    ) -> bool {
        let after = self.sample();
        let exact = match (before.1, after.1, before.2, after.2) {
            (Some(t0), Some(t1), Some(u0), Some(u1)) => {
                Some((t1.checked_sub(t0), u1.checked_sub(u0)))
            }
            _ => None,
        };
        let jiffy = match (
            cpu_idle_jiffies(stat_before, self.cpu),
            cpu_idle_jiffies(stat_after, self.cpu),
        ) {
            (Some(a), Some(b)) => b.checked_sub(a),
            _ => None,
        };
        sibling_stayed_busy(
            after.0 > before.0,
            cpu_busy_throughout(exact, jiffy, wall_us),
        )
    }
}

impl Drop for SiblingSpinner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn calibrate(
    counter: &IrqCounter,
    cpu: usize,
    started: std::time::Instant,
    bound: std::time::Duration,
    allowed: &[usize],
) -> Result<(String, irq_counter::CalibrationSums), CalibrationFailure> {
    if cpu_is_nohz_full(cpu) {
        return Err(CalibrationFailure::Refused(ProbeRefusal::refused(
            irq_counter::CounterRefusal::Calibration(format!(
                "CPU {cpu} is tickless (nohz_full): its local timer is not \
                     periodic, so the counter cannot bind here"
            ))
            .to_string(),
        )));
    }
    let exact_idle = cpu_idle_us(cpu).is_some();
    let spin = if exact_idle {
        CALIBRATION_SPIN
    } else {
        // Idle is then read in USER_HZ ticks (10 ms at USER_HZ
        // 100), which can hide that much idle in a window: only
        // windows long enough for that bias to stay inside the
        // read-share fraction are scaled. The fallback's guarantee
        // is then about 0.82 of the true timer ticks: the
        // allowance cap's 7/8 times the 15/16 a hidden tick in a
        // 160 ms window can cost.
        CALIBRATION_SPIN.max(JIFFY_IDLE_MIN_WINDOW)
    };
    // Intel's event counts interrupts received, and it reads above
    // the interrupts the CPU took while the sibling hyperthread
    // isn't kept busy. A spinner on the sibling is therefore part
    // of the measurement condition, the way the probe's own spin
    // is. It covers calibration alone: in a trial the counter only
    // has to stay equal, so an extra count can force a retry and
    // can't hide an interrupt.
    let (siblings, unavailable) = SiblingSpinner::start_all(cpu, allowed);
    calibrate_with(cpu, started, bound, spin, unavailable.as_deref(), |spin| {
        measure_window(counter, cpu, spin, &siblings)
    })
}

/// Measure one calibration window on `cpu` with the real counter:
/// snapshot, spin, snapshot, and build the window (or report it
/// wrapped). Production's window source for [`calibrate_with`].
fn measure_window(
    counter: &IrqCounter,
    cpu: usize,
    spin: std::time::Duration,
    siblings: &[SiblingSpinner],
) -> Result<(MeasuredWindow, Option<Switches>), CalibrationFailure> {
    let refused = |e: irq_counter::CounterRefusal| {
        CalibrationFailure::Refused(ProbeRefusal::refused(e.to_string()))
    };
    let lost = CalibrationFailure::CounterLost;
    // SAFETY: RDTSC is available on every x86_64 processor.
    let tsc = || unsafe { std::arch::x86_64::_rdtsc() };
    let measured_from = tsc();
    let before = irq_counter::snapshot_proc_interrupts().map_err(refused)?;
    let stat_before = snapshot_proc_stat().map_err(CalibrationFailure::Refused)?;
    let idle_before = cpu_idle_us(cpu);
    let usage_before = cpu_idle_usage(cpu);
    let sibling_before: Vec<_> = siblings.iter().map(|spinner| spinner.sample()).collect();
    let cpu_before = current_cpu().map_err(CalibrationFailure::Refused)?;
    let switches = Switches::now().map_err(CalibrationFailure::Refused)?;
    let window_start = std::time::Instant::now();
    let (start_count, start_enabled) = counter.read_with_enabled().map_err(lost)?;
    let start = tsc();
    let spin_start = std::time::Instant::now();
    while spin_start.elapsed() < spin {
        std::hint::spin_loop();
    }
    let (end_count, end_enabled) = counter.read_with_enabled().map_err(lost)?;
    let end = tsc();
    let switches_after = Switches::now().map_err(CalibrationFailure::Refused)?;
    let wall_us = window_start.elapsed().as_micros() as u64;
    let cpu_after = current_cpu().map_err(CalibrationFailure::Refused)?;
    let idle_after = cpu_idle_us(cpu);
    let after = irq_counter::snapshot_proc_interrupts().map_err(refused)?;
    let stat_after = snapshot_proc_stat().map_err(CalibrationFailure::Refused)?;
    let measured_to = tsc();
    let outside = 1.0 - (end - start) as f64 / (measured_to - measured_from) as f64;
    let moved = switches_after
        .moved(&switches)
        .then(|| switches_after.since(&switches));
    let before_self = irq_counter::interrupts_of(&before, cpu).map_err(refused)?;
    let after_self = irq_counter::interrupts_of(&after, cpu).map_err(refused)?;
    // Busy throughout, decided by [`cpu_busy_throughout`]:
    // exact cpuidle deltas where a driver publishes them, else
    // idle+iowait USER_HZ ticks over a long-enough window.
    let usage_after = cpu_idle_usage(cpu);
    let core_busy = siblings
        .iter()
        .zip(&sibling_before)
        .all(|(spinner, before)| spinner.stayed_busy(*before, &stat_before, &stat_after, wall_us));
    let exact_idle = match (idle_before, idle_after, usage_before, usage_after) {
        (Some(t0), Some(t1), Some(u0), Some(u1)) => Some((t1.checked_sub(t0), u1.checked_sub(u0))),
        _ => None,
    };
    let jiffy_idle = match (
        cpu_idle_jiffies(&stat_before, cpu),
        cpu_idle_jiffies(&stat_after, cpu),
    ) {
        (Some(a), Some(b)) => b.checked_sub(a),
        _ => None,
    };
    let cpu_busy = cpu_busy_throughout(exact_idle, jiffy_idle, wall_us);
    let window = irq_counter::window_from_samples(
        (start_count, end_count),
        (start_enabled, end_enabled),
        &before_self,
        &after_self,
        wall_us,
        outside,
        cpu_busy,
        cpu_before != cpu || cpu_after != cpu,
        core_busy,
    )
    .map_err(|why| {
        CalibrationFailure::Refused(ProbeRefusal::refused(
            irq_counter::CounterRefusal::Calibration(why).to_string(),
        ))
    })?;
    Ok((
        match window {
            Some(window) => MeasuredWindow::Made(window),
            None => {
                tracing::debug!(
                    "xinuse probe calibration window: cpu={cpu} decision=wrapped \
                     wall_us={wall_us}"
                );
                MeasuredWindow::Wrapped
            }
        },
        moved,
    ))
}

/// The shortest window the USER_HZ idle count can certify busy:
/// one tick of undetectable idle (10 ms at USER_HZ 100) is 1/16
/// of it. With that hidden tick, scaled expectations can understate
/// true timer ticks by 1/16, so the fallback's binding guarantee
/// is about 0.82 of the true timer ticks (the allowance cap's
/// 7/8 times 15/16), against 7/8 with exact cpuidle readings.
const JIFFY_IDLE_MIN_WINDOW: std::time::Duration = std::time::Duration::from_millis(160);

/// `cpu`'s exact idle time in microseconds, summed over its cpuidle
/// states, where a driver publishes them; None where it does not.
fn cpu_idle_us(cpu: usize) -> Option<u64> {
    let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle");
    let mut total = 0u64;
    let mut any = false;
    for state in 0..16 {
        let Ok(text) = std::fs::read_to_string(format!("{dir}/state{state}/time")) else {
            break;
        };
        total += text.trim().parse::<u64>().ok()?;
        any = true;
    }
    any.then_some(total)
}

/// `cpu`'s exact idle entries, summed over its cpuidle states
/// (the `usage` counters beside the `time` ones [`cpu_idle_us`]
/// reads), where a driver publishes them.
fn cpu_idle_usage(cpu: usize) -> Option<u64> {
    let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle");
    let mut total = 0u64;
    let mut any = false;
    for state in 0..16 {
        let Ok(text) = std::fs::read_to_string(format!("{dir}/state{state}/usage")) else {
            break;
        };
        total += text.trim().parse::<u64>().ok()?;
        any = true;
    }
    any.then_some(total)
}

/// Whether the CPU was busy throughout a window - pure, so both
/// branches are table-tested. With exact cpuidle deltas
/// (time, entries): busy exactly where neither advanced. With only
/// USER_HZ idle ticks: busy where they did not advance over a
/// window of at least [`JIFFY_IDLE_MIN_WINDOW`], which bounds the
/// undetectable idle (one tick, 10 ms at USER_HZ 100) to 1/16 of
/// the window - so the fallback binds at about 0.82 of the true
/// timer ticks (7/8 allowance cap times 15/16), not 7/8. No
/// reading at all is never busy.
fn cpu_busy_throughout(
    exact_idle: Option<(Option<u64>, Option<u64>)>,
    jiffy_idle: Option<u64>,
    wall_us: u64,
) -> bool {
    match exact_idle {
        Some((time, usage)) => time == Some(0) && usage == Some(0),
        None => jiffy_idle == Some(0) && wall_us >= JIFFY_IDLE_MIN_WINDOW.as_micros() as u64,
    }
}

/// Whether `cpu` is in the kernel's nohz_full set
/// (/sys/devices/system/cpu/nohz_full, a CPU list like "1-3,8").
fn cpu_is_nohz_full(cpu: usize) -> bool {
    let Ok(text) = std::fs::read_to_string("/sys/devices/system/cpu/nohz_full") else {
        return false;
    };
    cpu_in_list(text.trim(), cpu)
}

/// The kernel's nohz_full set, read once
/// (/sys/devices/system/cpu/nohz_full, a CPU list); empty where
/// the file does not exist.
fn nohz_full_cpus() -> Vec<usize> {
    let Ok(text) = std::fs::read_to_string("/sys/devices/system/cpu/nohz_full") else {
        return Vec::new();
    };
    parse_cpu_list(text.trim())
}

/// A sysfs CPU list (`0,158`, `0-3,8-11`) as CPU numbers.
fn parse_cpu_list(text: &str) -> Vec<usize> {
    let mut cpus = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        match part.split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.parse::<usize>(), hi.parse::<usize>()) {
                    cpus.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(cpu) = part.parse::<usize>() {
                    cpus.push(cpu);
                }
            }
        }
    }
    cpus
}

/// Whether `cpu` is in a sysfs CPU list (`0,158`, `0-3,8-11`):
/// the one parser ([`parse_cpu_list`]) every reader shares.
fn cpu_in_list(text: &str, cpu: usize) -> bool {
    parse_cpu_list(text).contains(&cpu)
}

/// Reads `/proc/stat` whole (its per-CPU lines carry the idle count
/// the busy-throughout test needs).
fn snapshot_proc_stat() -> Result<String, ProbeRefusal> {
    std::fs::read_to_string("/proc/stat")
        .map_err(|e| ProbeRefusal::refused(format!("cannot read /proc/stat: {e}")))
}

/// `cpu`'s idle plus iowait jiffies in a `/proc/stat` text (fields
/// four and five of its line, as [`choose_probe_cpu`] reads them).
fn cpu_idle_jiffies(text: &str, cpu: usize) -> Option<u64> {
    let want = format!("cpu{cpu} ");
    let line = text.lines().find(|line| line.starts_with(&want))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|field| field.parse().ok())
        .collect();
    Some(fields.get(3)? + fields.get(4)?)
}

/// The calibration cache's code version is the probe-source digest in
/// [`calibration_digest`]: one value is both the pin and the version, so
/// no source change can pass its test without changing every key.
/// The host facts a cached calibration holds for. The binding it certifies
/// (the PMU interrupts-taken event counts this thread's interrupts) is a
/// property of the event, the core, the microcode, the kernel and bare
/// metal, so the key names exactly those - never the Hermit binary, whose
/// build changes only how slowly the probe reads, which calibration's own
/// spin rejection already judges. Process conditions (cpuset, cpu.max,
/// load) decide only whether a calibration completes, never whether the
/// binding is true, so they are not fields. A cpuset that withholds the
/// sibling is exactly that case: without the busy-core condition a
/// refusal ends as did-not-finish and is never stored here.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CalibrationKey {
    pub(crate) kernel_release: String,
    pub(crate) boot_id: String,
    pub(crate) cpu: String,
    pub(crate) microcode: String,
    /// The exact `/sys/devices/system/cpu/online` string: captures SMT
    /// control and hotplug, which a count or the affinity mask cannot.
    pub(crate) online_cpus: String,
    /// The interrupts-taken PMU event config for this CPU model.
    pub(crate) event_config: u64,
    /// [`calibration_digest::CALIBRATION_CODE_DIGEST`] of the measuring build.
    pub(crate) code_version: String,
}

impl CalibrationKey {
    fn current(event_config: u64) -> Self {
        let host = crate::host_qualification::HostKey::current();
        Self {
            kernel_release: host.kernel_release,
            boot_id: host.boot_id,
            cpu: host.cpu,
            microcode: host.microcode,
            online_cpus: read_trimmed_file("/sys/devices/system/cpu/online"),
            event_config,
            code_version: calibration_digest::CALIBRATION_CODE_DIGEST.to_owned(),
        }
    }

    /// The first field in which `self` and `other` differ, in declared
    /// order, or `None` when equal. Exhaustive by construction: a new
    /// field does not compile here until it is compared.
    fn mismatch(&self, other: &Self) -> Option<&'static str> {
        let Self {
            kernel_release,
            boot_id,
            cpu,
            microcode,
            online_cpus,
            event_config,
            code_version,
        } = self;
        if kernel_release != &other.kernel_release {
            Some("kernel_release")
        } else if boot_id != &other.boot_id {
            Some("boot_id")
        } else if cpu != &other.cpu {
            Some("cpu")
        } else if microcode != &other.microcode {
            Some("microcode")
        } else if online_cpus != &other.online_cpus {
            Some("online_cpus")
        } else if event_config != &other.event_config {
            Some("event_config")
        } else if code_version != &other.code_version {
            Some("code_version")
        } else {
            None
        }
    }

    /// The key field that could not be read, if any. An empty field is
    /// never keyed on: it would match another unreadable host's empty
    /// field across boots and kernels.
    fn empty_field(&self) -> Option<&'static str> {
        let Self {
            kernel_release,
            boot_id,
            cpu,
            microcode,
            online_cpus,
            event_config: _,
            code_version,
        } = self;
        if kernel_release.is_empty() {
            Some("kernel_release")
        } else if boot_id.is_empty() {
            Some("boot_id")
        } else if cpu.is_empty() {
            Some("cpu")
        } else if microcode.is_empty() {
            Some("microcode")
        } else if online_cpus.is_empty() {
            Some("online_cpus")
        } else if code_version.is_empty() {
            Some("code_version")
        } else {
            None
        }
    }
}

fn read_trimmed_file(path: &str) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// A passed calibration's sums, as cached per host. Only passes are
/// stored; a load re-runs the verdict on these sums before trusting them.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct CachedCalibration {
    counter: u64,
    timer_expected: f64,
    timer_total: u64,
    counter_near: u64,
    total_near: u64,
    timer_near_expected: f64,
    /// The share of the summed interval outside the counter's reads
    /// (`irq_counter::CalibrationSumss::outside`), for the allowance and the report.
    outside: f64,
    /// The CPU the binding was measured on (provenance for the reused
    /// report string; the binding itself is per core type).
    cpu: usize,
}

/// Why the calibration cache gave no binding. Logged and carried in the
/// calibration report string on every measured run.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CalibrationMiss {
    Load(crate::host_qualification::LoadMiss),
    KeyField(&'static str),
    EmptyField(&'static str),
    Inputs,
    Hybrid,
    Hypervisor,
    NoEvent,
    VerdictRefused(String),
}

impl std::fmt::Display for CalibrationMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CalibrationMiss::Load(miss) => write!(f, "{miss}"),
            CalibrationMiss::KeyField(field) => write!(f, "key field {field} changed"),
            CalibrationMiss::EmptyField(field) => {
                write!(f, "key field {field} unreadable, so no cache use")
            }
            CalibrationMiss::Inputs => write!(f, "cached inputs differ"),
            CalibrationMiss::Hybrid => write!(f, "hybrid CPU: no calibration cache use"),
            CalibrationMiss::Hypervisor => {
                write!(f, "under a hypervisor: no calibration cache use")
            }
            CalibrationMiss::NoEvent => {
                write!(f, "no documented interrupts-taken event for this CPU")
            }
            CalibrationMiss::VerdictRefused(why) => write!(f, "cached sums do not bind: {why}"),
        }
    }
}

/// Whether CPUID names a hybrid part (leaf 7 EDX bit 15), where a binding
/// proven on one core type must not be reused on another.
fn hybrid_cpu() -> bool {
    std::arch::x86_64::__cpuid_count(7, 0).edx & (1 << 15) != 0
}

fn calibration_inputs(event_config: u64) -> String {
    format!("event={event_config:#x}")
}

/// The report text for a reused binding: the sums it was measured with,
/// its tightness (the outside share), and where it was measured, so a
/// loose binding extended to later builds stays visible in every report.
fn reused_calibration_text(key: &CalibrationKey, cached: CachedCalibration) -> String {
    let outside = cached.outside * 100.0;
    let boot: String = key.boot_id.chars().take(8).collect();
    let version: String = key.code_version.chars().take(12).collect();
    format!(
        "reused calibration: counter {}, local timer {}, CPU total {}, \
         outside {outside:.1}% measured on CPU {} boot {boot} probe {version}",
        cached.counter,
        cached.timer_expected.floor() as u64,
        cached.total_near,
        cached.cpu
    )
}

/// The cached binding's report text when one applies, with its miss named
/// either way at info level. The production key and event config are read
/// from the host here; tests inject them through
/// [`consult_calibration_cache_at`].
fn consult_calibration_cache(hypervisor: bool) -> Result<String, CalibrationMiss> {
    let config =
        irq_counter::interrupts_taken_event(CpuModel::host()).ok_or(CalibrationMiss::NoEvent)?;
    let key = CalibrationKey::current(config);
    let path = crate::host_qualification::calibration_cache_path(
        calibration_digest::calibration_code_digest_prefix(),
    );
    match consult_calibration_cache_at(path, &key, config, hypervisor, hybrid_cpu()) {
        Ok(cached) => {
            let text = reused_calibration_text(&key, cached);
            tracing::info!(
                target: "xstate_probe::calibration_cache",
                "calibration cache hit: {text}"
            );
            Ok(text)
        }
        Err(miss) => {
            tracing::info!(
                target: "xstate_probe::calibration_cache",
                "calibration cache miss: {miss}"
            );
            Err(miss)
        }
    }
}

/// [`consult_calibration_cache`] with key, event config, path and hybrid
/// fact injected, so it behaves identically on every test host.
fn consult_calibration_cache_at(
    path: std::path::PathBuf,
    key: &CalibrationKey,
    config: u64,
    hypervisor: bool,
    hybrid: bool,
) -> Result<CachedCalibration, CalibrationMiss> {
    if hypervisor {
        return Err(CalibrationMiss::Hypervisor);
    }
    if hybrid {
        return Err(CalibrationMiss::Hybrid);
    }
    if let Some(field) = key.empty_field() {
        return Err(CalibrationMiss::EmptyField(field));
    }
    let (stored, inputs, cached) =
        crate::host_qualification::load_entry::<CalibrationKey, CachedCalibration>(&path)
            .map_err(CalibrationMiss::Load)?;
    if let Some(field) = key.mismatch(&stored) {
        return Err(CalibrationMiss::KeyField(field));
    }
    if inputs != calibration_inputs(config) {
        return Err(CalibrationMiss::Inputs);
    }
    // The cached sums are judged again by the same verdict the
    // measurement passed, near-exclusive upper bound included: a
    // file whose sums no longer bind is a miss, never a binding.
    irq_counter::calibration_verdict(
        cached.counter,
        cached.timer_expected.floor() as u64,
        irq_counter::calibration_allowance(
            cached.timer_total,
            cached.outside,
            cached.timer_expected.floor() as u64,
        ),
        cached.counter_near,
        cached.total_near,
        cached.timer_near_expected.floor() as u64,
    )
    .map_err(CalibrationMiss::VerdictRefused)?;
    Ok(cached)
}

/// Stores a passed calibration's sums for the production key and config.
fn store_calibration(cpu: usize, hypervisor: bool, sums: &irq_counter::CalibrationSums) {
    let Some(config) = irq_counter::interrupts_taken_event(CpuModel::host()) else {
        return;
    };
    let key = CalibrationKey::current(config);
    let path = crate::host_qualification::calibration_cache_path(
        calibration_digest::calibration_code_digest_prefix(),
    );
    store_calibration_at(path, &key, config, hypervisor, hybrid_cpu(), cpu, sums);
}

/// [`store_calibration`] with its facts injected: writes nothing and says
/// so (returns `false`) under a hypervisor, on a hybrid part, or with an
/// unreadable key field. Best effort like every cache here; called only on
/// calibration success, under the probe lock, before the matrix runs.
fn store_calibration_at(
    path: std::path::PathBuf,
    key: &CalibrationKey,
    config: u64,
    hypervisor: bool,
    hybrid: bool,
    cpu: usize,
    sums: &irq_counter::CalibrationSums,
) -> bool {
    if hypervisor || hybrid || key.empty_field().is_some() {
        return false;
    }
    let cached = CachedCalibration {
        counter: sums.counter,
        timer_expected: sums.timer_expected,
        timer_total: sums.timer_total,
        counter_near: sums.counter_near,
        total_near: sums.total_near,
        timer_near_expected: sums.timer_near_expected,
        outside: sums.outside(),
        cpu,
    };
    crate::host_qualification::store_for(&path, key, &calibration_inputs(config), &cached)
}

/// The calibrate-or-reuse decision behind seams, so its ordering is
/// testable without a counter: Fresh neither consults nor stores; Cached
/// reuses on a hit, and on a miss carries the reason in the measured text
/// and stores a success before returning (a refusal stores nothing).
fn calibrate_or_reuse(
    source: CalibrationSource,
    consult: impl FnOnce() -> Result<String, CalibrationMiss>,
    measure: impl FnOnce() -> Result<(String, irq_counter::CalibrationSums), CalibrationFailure>,
    store: impl FnOnce(&irq_counter::CalibrationSums),
) -> Result<String, CalibrationFailure> {
    match source {
        CalibrationSource::Fresh => {
            let (text, _) = measure()?;
            Ok(format!(
                "measured (calibration cache not consulted: fresh qualification); {text}"
            ))
        }
        CalibrationSource::Cached => match consult() {
            Ok(text) => Ok(text),
            Err(miss) => {
                let (text, sums) = measure()?;
                store(&sums);
                Ok(format!(
                    "measured; calibration cache refused: {miss}; {text}"
                ))
            }
        },
    }
}

/// How long a calibration window's spin lasts at first: about 70
/// local-timer interrupts at 1000 Hz.
const CALIBRATION_SPIN: std::time::Duration = std::time::Duration::from_millis(70);
/// The longest a calibration spin may grow to on a host with a lower timer
/// frequency: 56 interrupts at 100 Hz.
const CALIBRATION_SPIN_MAX: std::time::Duration = std::time::Duration::from_millis(560);
/// A window expecting fewer local-timer interrupts than this doubles the
/// next windows' length.
const SHORT_SPIN_TICKS: u64 = 30;
/// How many calibration windows are tried. At 1000 Hz three windows the
/// thread ran through reach the floor.
const CALIBRATION_ATTEMPTS: usize = 100;
/// A CPU with fewer than two deciding windows - or no
/// near-exclusive one at all - in this many is abandoned for the
/// caller to rotate: sustained contention shows within the first
/// windows, and spending the whole attempt budget on it would
/// only prove the same thing slower (on a large host, at the
/// overall budget's edge).
const CALIBRATION_ABANDON_WINDOWS: usize = 20;
/// Calibration's own sub-budget inside [`PROBE_WALL_DEADLINE`]:
/// past it the calibration ends in its named did-not-finish
/// instead of spinning on, so rotation across CPUs and the named
/// outcome both stay inside the probe deadline and any per-case
/// test bound a caller runs under. At a share too low for any
/// window to decide it is attempts and abandonment that end
/// calibration first; this bounds the slow-read hosts, where one
/// window's reads plus a stretched spin cost the most wall time.
pub(crate) const CALIBRATION_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether CPU rotation may try another CPU within the overall
/// calibration budget - pure, so the bound that keeps the named
/// did-not-finish ahead of any per-case test bound is tested
/// without a host.
fn rotation_continues(elapsed: std::time::Duration, budget: std::time::Duration) -> bool {
    elapsed <= budget
}

/// The early-abandon decision after one calibration attempt,
/// counted over EVERY attempt - recorded, discarded and wrapped
/// alike - on the common post-attempt path, with `>=`. The
/// one-shot attempt-keyed equality it replaces was skipped
/// entirely when the 20th attempt wrapped (its `continue` ran
/// first), so that CPU calibrated to the attempt or budget end
/// instead of rotating; keying only on recorded windows would
/// still let repeated wraps burn the budget the rotation needs.
/// Pure, so a
/// planted trace whose 20th window wraps - and one where every
/// window from the 20th on wraps - is a unit test, not a host
/// experiment. `used`/`used_near` are the recorded sums so far.
fn abandon_after(attempts: usize, used: u64, used_near: u64) -> bool {
    attempts >= CALIBRATION_ABANDON_WINDOWS && (used < 2 || used_near == 0)
}
/// The sleep before each calibration window.
const CALIBRATION_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

/// This thread's context switches and page faults, from
/// getrusage: what [`Switches::moved`] judges. (Calibration
/// runtime comes from the counter's own enabled time, not rusage.)
#[derive(Clone, Copy, Debug, Default)]
struct Switches {
    voluntary: i64,
    involuntary: i64,
    faults: i64,
}

impl Switches {
    fn now() -> Result<Self, ProbeRefusal> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `usage` is writable and RUSAGE_THREAD names the calling thread.
        if unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) } != 0 {
            return Err(ProbeRefusal::refused(format!(
                "getrusage failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: getrusage succeeded and initialized it.
        let u = unsafe { usage.assume_init() };
        Ok(Self {
            voluntary: u.ru_nvcsw,
            involuntary: u.ru_nivcsw,
            faults: u.ru_minflt + u.ru_majflt,
        })
    }

    /// Whether the thread was switched out or faulted since `earlier`
    /// (its CPU time advancing is not movement).
    fn moved(&self, earlier: &Self) -> bool {
        self.voluntary != earlier.voluntary
            || self.involuntary != earlier.involuntary
            || self.faults != earlier.faults
    }

    fn since(&self, earlier: &Self) -> Self {
        Self {
            voluntary: self.voluntary - earlier.voluntary,
            involuntary: self.involuntary - earlier.involuntary,
            faults: self.faults - earlier.faults,
        }
    }

    fn add(&mut self, other: &Self) {
        self.voluntary += other.voluntary;
        self.involuntary += other.involuntary;
        self.faults += other.faults;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `compare` writes each lead verbatim, so the reload refusal begins with
    /// [`FPU_RELOAD_INSTABILITY`] by construction. What admission also needs
    /// is that no other refusal begins with it: a hypervisor-exit refusal must
    /// be neither cached nor named. The leads are pinned to the bytes the
    /// probe wrote before they became constants.
    #[test]
    fn the_reload_refusal_begins_with_the_lead_admission_matches() {
        assert_eq!(
            FPU_RELOAD_INSTABILITY,
            "XINUSE is not stable across a host FPU reload:"
        );
        assert_eq!(
            HYPERVISOR_EXIT_INSTABILITY,
            "XINUSE is not stable across a hypervisor exit:"
        );
        assert!(
            !HYPERVISOR_EXIT_INSTABILITY.starts_with(FPU_RELOAD_INSTABILITY)
                && !FPU_RELOAD_INSTABILITY.starts_with(HYPERVISOR_EXIT_INSTABILITY),
            "only the reload refusal carries the lead admission matches"
        );
    }

    /// The forced-refusal seam can only refuse: unset is the only
    /// value with no refusal, every set value refuses (malformed
    /// included), and the refused bytes are the producers' own
    /// forms, so no value admits, passes or measures.
    #[test]
    fn the_forced_refusal_seam_never_admits() {
        use std::ffi::OsStr;
        assert_eq!(forced_refusal_from(None), None);
        let fresh =
            forced_refusal_from(Some(OsStr::new("fpu-reload"))).expect("fpu-reload refuses");
        assert!(fresh.why().starts_with(FPU_RELOAD_INSTABILITY), "{fresh}");
        let calibration =
            forced_refusal_from(Some(OsStr::new("calibration"))).expect("calibration refuses");
        assert!(
            calibration
                .why()
                .starts_with("the interrupts-taken counter failed calibration:"),
            "{calibration}"
        );
        for refusal in [&fresh, &calibration] {
            assert!(refusal.why().contains(PROBE_REFUSAL_TEST_ENV), "{refusal}");
        }
        for bad in ["", "pass", "admit", "none", "FPU-RELOAD"] {
            let refusal =
                forced_refusal_from(Some(OsStr::new(bad))).expect("every set value refuses");
            assert!(refusal.why().contains(PROBE_REFUSAL_TEST_ENV), "{refusal}");
        }
    }

    /// Attempt-local calibration: every
    /// qualification measures for itself under the lock - a second
    /// call runs its probe again instead of reusing the first
    /// call's verdict, pass or refusal alike.
    #[test]
    fn every_qualification_measures_for_itself() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        let directory =
            std::env::temp_dir().join(format!("hermit-probe-attempt-local-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let lock_path = directory.join("probe.lock");
        let runs = AtomicUsize::new(0);
        for _ in 0..2 {
            let outcome = qualify_serialized(ProbeOptions::default(), &lock_path, |_| {
                runs.fetch_add(1, Ordering::SeqCst);
                Err(ProbeRefusal::refused(
                    "the interrupts-taken counter failed calibration: \
                         counter disagreement: planted",
                ))
            });
            assert!(
                matches!(&outcome, Err(reason) if is_decided_calibration_refusal(reason.why())),
                "{outcome:?}"
            );
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "no verdict may stand in for measuring"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Two initial misses, one holder and one waiter: the
    /// holder stores its decided verdict under the lock, the
    /// waiter's under-lock recheck finds it, and exactly ONE
    /// probe run happens for both.
    #[test]
    fn a_waiter_collapses_onto_the_holders_stored_verdict() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        let directory =
            std::env::temp_dir().join(format!("hermit-probe-collapse-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let lock_path = directory.join("probe.lock");
        let stored = std::sync::Mutex::new(None::<Result<ProbeReport, ProbeRefusal>>);
        let runs = AtomicUsize::new(0);
        let run_once = |stored: &std::sync::Mutex<Option<Result<ProbeReport, ProbeRefusal>>>,
                        runs: &AtomicUsize,
                        lock_path: &std::path::Path| {
            let recheck = || stored.lock().unwrap().clone();
            let store = |_: Option<&MeasuredFacts>, result: &Result<ProbeReport, ProbeRefusal>| {
                // A store that is NOT instant: it completes long
                // after the waiter has queued on the lock, so a
                // publish-after-unlock mutant lets the waiter's
                // recheck miss and measure a second time.
                std::thread::sleep(std::time::Duration::from_millis(300));
                *stored.lock().unwrap() = Some(result.clone());
            };
            qualify_serialized_within(
                ProbeOptions::default(),
                lock_path,
                std::time::Instant::now(),
                CALIBRATION_BUDGET,
                Some(&DecidedHooks {
                    recheck: &recheck,
                    store: &store,
                    announce: &|| {},
                }),
                |_options| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    ProbeOutcome {
                        measured: None,
                        result: Err(ProbeRefusal::refused(
                            "counter disagreement: planted decided",
                        )),
                    }
                },
            )
        };
        let (first, second) = std::thread::scope(|scope| {
            let holder = scope.spawn(|| run_once(&stored, &runs, &lock_path));
            std::thread::sleep(std::time::Duration::from_millis(50));
            let waiter = scope.spawn(|| run_once(&stored, &runs, &lock_path));
            (holder.join().unwrap(), waiter.join().unwrap())
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1, "exactly one probe run");
        assert_eq!(first.result, second.result);
        assert!(!first.cached, "the holder measured");
        assert!(second.cached, "the waiter's verdict came from the recheck");
        assert!(matches!(&first.result, Err(why) if why.why().contains("planted decided")));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A waiter cannot measure while a holder owns the probe lock,
    /// and measures for itself once the holder releases: with no
    /// decided hooks the lock serializes contention and never
    /// hands over a verdict. The negative observation is the
    /// absence of the waiter's entered signal within a bounded
    /// receive, not a sleep-then-peek.
    #[test]
    fn a_waiter_measures_only_after_the_holder_releases_the_lock() {
        let directory =
            std::env::temp_dir().join(format!("hermit-probe-holder-waiter-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let lock_path = directory.join("probe.lock");
        let holder = ProbeLock::acquire(&lock_path).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let waiter_path = lock_path.clone();
        let waiter = std::thread::spawn(move || {
            qualify_serialized(ProbeOptions::default(), &waiter_path, |_| {
                entered_tx.send(()).unwrap();
                Err(ProbeRefusal::refused("planted refusal"))
            })
        });
        assert_eq!(
            entered_rx.recv_timeout(std::time::Duration::from_millis(200)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "the waiter measured while the holder owned the lock"
        );
        drop(holder);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the waiter measures once the holder releases");
        let outcome = waiter.join().unwrap();
        assert!(matches!(&outcome, Err(reason) if reason.why() == "planted refusal"));
        // The wait itself is bounded: a held lock refuses by name
        // instead of queueing without bound.
        let holder = ProbeLock::acquire(&lock_path).unwrap();
        let refused = ProbeLock::acquire_within(&lock_path, std::time::Duration::from_millis(50))
            .err()
            .expect("a held lock past the bound refuses");
        assert!(refused.why().contains("still held after"), "{refused}");
        // A queueing event is load-dependent: it classifies as
        // undecided, never as a decided refusal.
        assert!(refused.is_undecided(), "{refused}");
        assert!(!is_decided_calibration_refusal(refused.why()), "{refused}");
        drop(holder);
        // Timeout-then-admitted: a holder that releases inside the
        // bound lets the waiter in; only past the bound refuses.
        let holder = ProbeLock::acquire(&lock_path).unwrap();
        let (released_tx, released_rx) = std::sync::mpsc::channel::<()>();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(holder);
            released_tx.send(()).unwrap();
        });
        let admitted = ProbeLock::acquire_within(&lock_path, std::time::Duration::from_secs(10));
        assert!(admitted.is_ok(), "released inside the bound admits");
        released_rx.recv().unwrap();
        releaser.join().unwrap();
        drop(admitted);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A verdictless holder finishes holding the lock without
    /// publishing any verdict: the waiter takes the lock, its
    /// under-lock recheck still misses, it measures for itself,
    /// publishes its decided verdict before the lock drops, and
    /// the next waiter's recheck finds that verdict without a
    /// second probe run (U39: main's
    /// `a_concurrent_qualification_measures_after_a_verdictless_holder`,
    /// 79d99eb3 mod.rs:1964, whose publish-for-the-next-waiter half
    /// no other test at this head covers).
    #[test]
    fn a_concurrent_qualification_measures_and_publishes_after_a_verdictless_holder() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        let directory =
            std::env::temp_dir().join(format!("hermit-probe-verdictless-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let lock_path = directory.join("probe.lock");
        let stored = std::sync::Mutex::new(None::<Result<ProbeReport, ProbeRefusal>>);
        let runs = AtomicUsize::new(0);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let holder_path = lock_path.clone();
        let holder = std::thread::spawn(move || {
            let _lock = ProbeLock::acquire(&holder_path).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
        });
        held_rx.recv().unwrap();
        let qualify_once = |stored: &std::sync::Mutex<
            Option<Result<ProbeReport, ProbeRefusal>>,
        >,
                            runs: &AtomicUsize,
                            lock_path: &std::path::Path| {
            let recheck = || stored.lock().unwrap().clone();
            let store = |_: Option<&MeasuredFacts>, result: &Result<ProbeReport, ProbeRefusal>| {
                *stored.lock().unwrap() = Some(result.clone());
            };
            qualify_serialized_within(
                ProbeOptions::default(),
                lock_path,
                std::time::Instant::now(),
                CALIBRATION_BUDGET,
                Some(&DecidedHooks {
                    recheck: &recheck,
                    store: &store,
                    announce: &|| {},
                }),
                |_options| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    ProbeOutcome {
                        measured: None,
                        result: Err(ProbeRefusal::refused(
                            "counter disagreement: planted decided",
                        )),
                    }
                },
            )
        };
        let waiter = qualify_once(&stored, &runs, &lock_path);
        holder.join().unwrap();
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "the waiter measured for itself after the verdictless holder"
        );
        assert!(
            matches!(&waiter.result, Err(why) if why.why().contains("planted decided")),
            "{waiter:?}"
        );
        assert!(!waiter.cached, "the waiter measured for itself");
        assert_eq!(
            stored.lock().unwrap().clone(),
            Some(waiter.result.clone()),
            "the waiter published its decided verdict before the lock dropped"
        );
        let next = qualify_once(&stored, &runs, &lock_path);
        assert_eq!(
            next.result, waiter.result,
            "the next waiter reuses the published verdict"
        );
        assert!(next.cached, "and says so as a field, not in its text");
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "no second probe run for the next waiter"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The cooperative wall deadline the matrix, trials and calibration
    /// check refuses once its bound has passed, and not before.
    #[test]
    fn the_probe_deadline_refuses_after_its_bound() {
        let started = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(check_probe_deadline(started, std::time::Duration::from_secs(60)).is_ok());
        let refusal =
            check_probe_deadline(started, std::time::Duration::from_millis(1)).unwrap_err();
        assert!(refusal.why().contains("did not finish"), "{refusal}");
    }

    /// The overall calibration budget ends rotation with the named
    /// did-not-finish well before the smallest caller wall could
    /// kill the run unnamed: caller walls are 60 s
    /// (command_strict_verify), the 120 s cli launch and test
    /// deadlines and the 180 s nextest backstop, and one clock
    /// bounds wait + calibration + matrix by this budget.
    #[test]
    fn decided_classification_needs_the_marker_at_the_lead() {
        // The bare verdict text and the wrapped refusal lead agree.
        assert!(is_decided_calibration_refusal(
            "counter disagreement: the counter saw 312 interrupts"
        ));
        assert!(is_decided_calibration_refusal(
            "the interrupts-taken counter failed calibration: \
             counter disagreement: the counter saw 312 interrupts"
        ));
        // A mention later in the string is not the marker: the old
        // contains() rule classified these decided, the harness
        // leading-prefix rule never did.
        assert!(!is_decided_calibration_refusal(
            "the probe thread panicked while reporting counter disagreement: x"
        ));
        assert!(!is_decided_calibration_refusal(
            "the interrupts-taken counter failed calibration: \
             it did not finish (no counter disagreement: was decided)"
        ));
        // A did-not-finish calibration sentence is never decided.
        assert!(!is_decided_calibration_refusal(
            "the interrupts-taken counter failed calibration: \
             calibration did not finish within 30 seconds"
        ));
    }

    #[test]
    fn refusal_reuse_binds_signatures_not_core_ids() {
        // The equivalence key is built only from the actual
        // signature and microcode: two different CPU numbers
        // with those same facts are one identity, while a
        // different signature or microcode is another.
        let one = cpu_identity_from("Vendor family 0x6 model 0x1 stepping 0x2", "0x10");
        let another_cpu = cpu_identity_from("Vendor family 0x6 model 0x1 stepping 0x2", "0x10");
        assert_eq!(one, another_cpu);
        assert!(!one.contains("core="), "{one}");
        assert_ne!(
            one,
            cpu_identity_from("Vendor family 0x6 model 0x2 stepping 0x2", "0x10")
        );
        assert_ne!(
            one,
            cpu_identity_from("Vendor family 0x6 model 0x1 stepping 0x2", "0x11")
        );
    }

    #[test]
    fn known_absence_requires_a_mounted_sysfs() {
        // Present parent on sysfs: known absent.
        assert!(interface_known_absent(Some(SYSFS_MAGIC)));
        assert!(livepatch_absent_known(false, Some(SYSFS_MAGIC)));
        // Masked /sys (parent on another filesystem, or no
        // statfs at all): unknown, never known-absent.
        assert!(!interface_known_absent(Some(0x794c_7630)));
        assert!(!interface_known_absent(None));
        assert!(!livepatch_absent_known(false, None));
        // A set livepatch taint with the directory absent is
        // contradictory: unknown, even on sysfs.
        assert!(!livepatch_absent_known(true, Some(SYSFS_MAGIC)));
    }

    #[test]
    fn live_key_fact_producers_return_keyable_state() {
        // The producers themselves, not only planted facts:
        // each either yields its keyed form or fails closed as
        // unknown (None), never a substitute value.
        if let Some(pkru) = init_pkru_observed() {
            assert!(
                pkru.starts_with("pkru:"),
                "unexpected pkru observation {pkru}"
            );
        }
        if let Some(state) = livepatch_state() {
            assert!(state.contains("init_pkru=pkru:"), "{state}");
            assert!(state.contains("livepatch_taint="), "{state}");
        }
        if let Some(state) = nohz_full_state() {
            assert!(state.starts_with("nohz="), "{state}");
        }
        assert_eq!(expected_cell_count(0x2ff, 2), 24);
        assert_eq!(expected_cell_count(0x07, 2), 12);
        assert_eq!(expected_cell_count(0x2ff, usize::MAX), usize::MAX);
    }

    #[test]
    fn unknown_key_inputs_are_not_usable_facts() {
        assert_eq!(parse_cpu_list_checked(""), Some(Vec::new()));
        assert_eq!(parse_cpu_list_checked("1-3,8"), Some(vec![1, 2, 3, 8]));
        assert_eq!(parse_cpu_list_checked("3-1"), None);
        assert_eq!(parse_cpu_list_checked("1,,2"), None);
        assert_eq!(parse_cpu_list_checked("x"), None);
        // The usable gate itself: fully observed facts are
        // usable, and any one unknown input is not.
        let base = DecidedKeyFacts {
            xcr0: 0x2ff,
            repetitions: 4096,
            forced_exit: None,
            cpuid_facts: "planted cpuid".to_owned(),
            livepatch: Some("planted livepatch".to_owned()),
            nohz_full: Some("planted nohz".to_owned()),
            perf_opens: true,
        };
        assert!(base.usable());
        assert!(
            !DecidedKeyFacts {
                livepatch: None,
                ..base.clone()
            }
            .usable()
        );
        assert!(
            !DecidedKeyFacts {
                nohz_full: None,
                ..base.clone()
            }
            .usable()
        );
        assert!(
            !DecidedKeyFacts {
                perf_opens: false,
                ..base
            }
            .usable()
        );
    }

    /// Two processors differing only in processor number and
    /// core id spell one signature: the identity is the CPU
    /// signature and microcode, never its core id. A block
    /// missing a required field makes the whole map unknown.
    #[test]
    fn cpuinfo_signatures_ignore_core_identity_fields() {
        let text = "processor\t: 0\nvendor_id\t: Vendor\ncpu family\t: 6\nmodel\t\t: 1\nstepping\t: 2\ncore id\t\t: 0\nphysical id\t: 0\n\nprocessor\t: 1\nvendor_id\t: Vendor\ncpu family\t: 6\nmodel\t\t: 1\nstepping\t: 2\ncore id\t\t: 7\nphysical id\t: 1\n";
        let signatures = cpu_signatures_from_cpuinfo(text).expect("fixture parses");
        assert_eq!(signatures.len(), 2);
        assert_eq!(signatures[&0], signatures[&1]);
        assert_eq!(
            cpu_identity_from(&signatures[&0], "0x10"),
            cpu_identity_from(&signatures[&1], "0x10")
        );
        let missing_stepping =
            "processor\t: 0\nvendor_id\t: Vendor\ncpu family\t: 6\nmodel\t\t: 1\n";
        assert_eq!(cpu_signatures_from_cpuinfo(missing_stepping), None);
    }

    /// The init_pkru observation: no OSPKE is the explicit n/a
    /// state (and the read never runs); a spawn failure is
    /// unknown, never a constant.
    #[test]
    fn init_pkru_spawn_failure_is_unknown_never_a_constant() {
        assert_eq!(
            init_pkru_observed_with(false, &|| panic!("read PKRU without OSPKE")),
            Some("pkru:n/a (no OSPKE)".to_owned())
        );
        assert_eq!(init_pkru_observed_with(true, &|| None), None);
        assert_eq!(
            init_pkru_observed_with(true, &|| Some(0x5555_5554)),
            Some("pkru:0x55555554".to_owned())
        );
    }

    /// Key facts are read on the CPU they name: the read spawns
    /// its own pinned thread, and a CPU that cannot be pinned
    /// yields unknown facts, never facts read elsewhere.
    #[test]
    fn decided_key_facts_on_reads_on_the_named_cpu() {
        // CPU_SETSIZE - 1: in bounds for CPU_SET, but no host
        // this test runs on has that CPU to pin to.
        let unknown = decided_key_facts_on(1023, &ProbeOptions::default());
        assert!(!unknown.usable(), "facts for an unpinnable CPU were usable");
        assert_eq!(unknown.xcr0, 0);
        if let Some(cpu) = candidate_cpu() {
            let facts = decided_key_facts_on(cpu, &ProbeOptions::default());
            assert_ne!(facts.xcr0, 0);
            assert_eq!(facts.xcr0, {
                // SAFETY: XGETBV with ECX 0, as in Layout::host.
                unsafe { std::arch::x86_64::_xgetbv(0) }
            });
        }
    }

    /// Every key fact changes the key: mutating any one field
    /// of the planted facts changes the inputs string, so a
    /// dropped component in the builder turns this red.
    #[test]
    fn every_key_fact_changes_the_decided_inputs() {
        let base = DecidedKeyFacts {
            xcr0: 0x2ff,
            repetitions: 4096,
            forced_exit: None,
            cpuid_facts: "planted cpuid".to_owned(),
            livepatch: Some("planted livepatch".to_owned()),
            nohz_full: Some("planted nohz".to_owned()),
            perf_opens: true,
        };
        let base_inputs = decided_cache_inputs_from(&base);
        let variants = [
            DecidedKeyFacts {
                xcr0: 0x2e7,
                ..base.clone()
            },
            DecidedKeyFacts {
                repetitions: 8192,
                ..base.clone()
            },
            DecidedKeyFacts {
                forced_exit: Some(true),
                ..base.clone()
            },
            DecidedKeyFacts {
                cpuid_facts: "other cpuid".to_owned(),
                ..base.clone()
            },
            DecidedKeyFacts {
                livepatch: Some("other livepatch".to_owned()),
                ..base.clone()
            },
            DecidedKeyFacts {
                nohz_full: Some("other nohz".to_owned()),
                ..base.clone()
            },
            DecidedKeyFacts {
                livepatch: None,
                ..base.clone()
            },
            DecidedKeyFacts {
                nohz_full: None,
                ..base.clone()
            },
            DecidedKeyFacts {
                perf_opens: false,
                ..base.clone()
            },
        ];
        for variant in &variants {
            assert_ne!(decided_cache_inputs_from(variant), base_inputs);
        }
    }

    /// Every real did-not-finish producer types its own output
    /// undecided: the probe deadline, the calibration budget (the
    /// same producer at the 30 s bound), the calibration loop's
    /// builder, inconclusive trials and exhausted reopenings. The
    /// stored-text classifier still agrees, because a verdict an
    /// older binary wrote carries only its text.
    #[test]
    fn every_did_not_finish_producer_classifies_as_undecided() {
        let started = std::time::Instant::now() - std::time::Duration::from_secs(61);
        for bound in [
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(57),
        ] {
            let refusal = check_probe_deadline(started, bound).unwrap_err();
            assert!(
                refusal.is_undecided() && is_did_not_finish_refusal(refusal.why()),
                "deadline producer: {refusal}"
            );
            assert!(!is_decided_calibration_refusal(refusal.why()), "{refusal}");
        }
        let outcome = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            |_| Ok((MeasuredWindow::Wrapped, None)),
        );
        let Err(CalibrationFailure::DidNotFinish(why)) = outcome else {
            panic!("all-wrapped calibration must not decide: {outcome:?}");
        };
        assert!(why.is_undecided(), "builder producer: {why}");
        assert!(!is_decided_calibration_refusal(why.why()), "{why}");
        // The other load-dependent producers, called directly:
        // inconclusive trials and counter reopenings exhausted.
        for refusal in [
            inconclusive_refusal(Mode::Reload, MAX_ATTEMPTS),
            unreliable_refusal("the counter lost coverage", MAX_COUNTER_REOPENS),
            lock_wait_refusal(
                std::path::Path::new("/run/user/probe.lock"),
                std::time::Duration::from_millis(1),
            ),
        ] {
            assert!(refusal.is_undecided(), "{refusal}");
            assert!(!is_decided_calibration_refusal(refusal.why()), "{refusal}");
            // Rewording cannot flip it: the same refusal with every
            // marker word removed stays undecided, and context added
            // on the way up keeps the flag.
            let reworded = refusal.map_why(|_| "no verdict this time".to_owned());
            assert!(reworded.is_undecided());
            assert!(!is_did_not_finish_refusal(reworded.why()));
        }
        // And a decided refusal stays decided however it is worded.
        let decided = ProbeRefusal::refused("the probe did not finish deciding");
        assert!(!decided.is_undecided());
    }

    #[test]
    fn the_calibration_budget_ends_rotation_before_any_case_bound() {
        // The smallest caller wall is 60 s (command_strict_verify;
        // cli launch and test deadlines are 120 s, nextest's
        // backstop 180 s): the one total clock - lock wait,
        // calibration and matrix, retry included - stays inside
        // it with launch margin.
        assert!(CALIBRATION_BUDGET < std::time::Duration::from_secs(60));
        assert!(CALIBRATION_BUDGET < PROBE_WALL_DEADLINE);
        assert!(rotation_continues(
            std::time::Duration::from_secs(29),
            CALIBRATION_BUDGET
        ));
        assert!(!rotation_continues(
            std::time::Duration::from_secs(31),
            CALIBRATION_BUDGET
        ));
        let started = std::time::Instant::now() - std::time::Duration::from_secs(31);
        let refusal = check_probe_deadline(started, CALIBRATION_BUDGET).unwrap_err();
        assert!(
            refusal.why().contains("did not finish within 30 seconds"),
            "{refusal}"
        );
    }

    /// The required abandonment traces: the
    /// abandonment decision sits on the common post-attempt path
    /// counting discarded (wrapped) windows, with `>=`, so a wrap
    /// can neither skip nor defer it. The pre-fix check was a
    /// one-shot `attempt + 1 == 20` placed after the wrapped
    /// window's `continue`: a wrapped 20th window disabled it for
    /// that CPU entirely.
    #[test]
    fn abandonment_fires_when_the_twentieth_window_wraps() {
        // Attempts 1..19 recorded, none near-exclusive: not yet.
        for attempts in 1..CALIBRATION_ABANDON_WINDOWS {
            assert!(!abandon_after(attempts, 0, 0), "attempts={attempts}");
        }
        // Attempt 20 wraps (no window recorded): fires at once,
        // on the sums the 19 recorded windows produced.
        assert!(abandon_after(CALIBRATION_ABANDON_WINDOWS, 0, 0));
        // Either sum condition alone fires; deciding windows do not.
        assert!(abandon_after(CALIBRATION_ABANDON_WINDOWS, 1, 1));
        assert!(abandon_after(CALIBRATION_ABANDON_WINDOWS, 5, 0));
        assert!(!abandon_after(CALIBRATION_ABANDON_WINDOWS, 5, 1));
    }

    #[test]
    fn repeated_wrapped_windows_cannot_burn_the_rotation_budget() {
        // Every window from the 20th on wraps: abandonment must
        // already have fired at the 20th attempt, so no later
        // attempt is ever reached with these sums; the decision
        // stays fired for every attempt at or past the count.
        for attempts in CALIBRATION_ABANDON_WINDOWS..=CALIBRATION_ATTEMPTS {
            assert!(abandon_after(attempts, 0, 0), "attempts={attempts}");
        }
        // A CPU that produced deciding windows is never abandoned,
        // however many later windows wrap.
        for attempts in CALIBRATION_ABANDON_WINDOWS..=CALIBRATION_ATTEMPTS {
            assert!(!abandon_after(attempts, 5, 1), "attempts={attempts}");
        }
    }

    #[test]
    fn an_unavailable_sibling_is_named_and_never_a_skip() {
        assert_eq!(
            sibling_for(33, &[33, 73], &[0, 33, 73]),
            Sibling::Available(vec![73])
        );
        assert_eq!(sibling_for(33, &[33, 73], &[33]), Sibling::NotAllowed(73));
        assert_eq!(sibling_for(33, &[33], &[33]), Sibling::None);
        assert_eq!(sibling_for(33, &[], &[33]), Sibling::None);
        // More than two threads: every sibling must be spinnable,
        // and a later allowed one doesn't rescue an earlier withheld one.
        assert_eq!(
            sibling_for(1, &[0, 1, 2, 3], &[0, 1, 2, 3]),
            Sibling::Available(vec![0, 2, 3])
        );
        assert_eq!(sibling_for(1, &[0, 1, 2], &[1, 2]), Sibling::NotAllowed(0));
    }

    /// The spinner itself, on a real allowed CPU: it pins before it
    /// returns, its heartbeat moves, and dropping it joins the
    /// thread. Vendor doesn't matter here, which is why `spawn`
    /// takes a CPU number rather than deciding for itself.
    #[test]
    fn a_spawned_spinner_pins_runs_and_joins_on_drop() {
        let cpu = allowed_cpus().unwrap()[0];
        let spinner = SiblingSpinner::spawn(cpu).unwrap();
        let before = spinner.sample();
        let heartbeat = spinner.heartbeat.clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while spinner.sample().0 == before.0 {
            assert!(
                std::time::Instant::now() < deadline,
                "heartbeat didn't move"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(spinner);
        assert_eq!(Arc::strong_count(&heartbeat), 1, "drop didn't join");
        // A CPU the machine doesn't have. One outside the affinity
        // mask wouldn't do: a process can widen its own mask, so the
        // pin succeeds under taskset.
        let possible = std::fs::read_to_string("/sys/devices/system/cpu/possible").unwrap();
        let nonexistent = parse_cpu_list(possible.trim()).iter().max().unwrap() + 1;
        assert!(nonexistent < 1024, "cpu_set_t can't name the next CPU");
        assert!(SiblingSpinner::spawn(nonexistent).is_err());
        // The successful wiring: an allowed sibling in the list
        // really produces a spinner on it, with no unavailable reason.
        let allowed = allowed_cpus().unwrap();
        if allowed.len() >= 2 {
            let (a, b) = (allowed[0], allowed[1]);
            let (spinners, why) = SiblingSpinner::from_list(a, &format!("{a},{b}"), &allowed);
            assert_eq!(why, None);
            assert_eq!(spinners.len(), 1);
            assert_eq!(spinners[0].cpu, b);
        }
    }

    /// The loop's own verdicts for the two sibling paths. An
    /// overcount measured without the busy-core condition can't
    /// decide the boot, however large it is, and sibling-idle
    /// windows reach did-not-finish rather than a verdict.
    #[test]
    fn an_unspun_overcount_never_decides_the_boot() {
        let over = |_: std::time::Duration| {
            let mut w = planted_window(1.0, 0.0);
            w.counter = 140;
            Ok((MeasuredWindow::Made(w), None))
        };
        let spun = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            over,
        );
        let Err(CalibrationFailure::Refused(why)) = spun else {
            panic!("a spun overcount must decide: {spun:?}");
        };
        assert!(is_decided_calibration_refusal(why.why()), "{why}");
        let unspun = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            Some("sibling CPU 73 is outside the allowed set"),
            over,
        );
        let Err(CalibrationFailure::DidNotFinish(why)) = unspun else {
            panic!("an unspun overcount must not decide: {unspun:?}");
        };
        assert!(
            why.is_undecided() && !is_decided_calibration_refusal(why.why()),
            "{why}"
        );
        assert!(why.why().contains("outside the allowed set"), "{why}");
        // A pass doesn't stand either: the same inflation can carry
        // a counter that misses interrupts over the lower bound.
        // An undercount does decide, because nothing measured says a
        // missing busy core makes the counter read low.
        let clean = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            Some("sibling CPU 73 is outside the allowed set"),
            |_| Ok((MeasuredWindow::Made(planted_window(1.0, 0.0)), None)),
        );
        assert!(
            matches!(clean, Err(CalibrationFailure::DidNotFinish(_))),
            "{clean:?}"
        );
        let low = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            Some("sibling CPU 73 is outside the allowed set"),
            |_| {
                let mut w = planted_window(1.0, 0.0);
                w.counter = 10;
                Ok((MeasuredWindow::Made(w), None))
            },
        );
        let Err(CalibrationFailure::Refused(why)) = low else {
            panic!("an unspun undercount must still refuse: {low:?}");
        };
        assert!(!why.is_undecided(), "{why}");
        // The wiring between the topology text and that reason.
        for (list, allowed) in [
            ("33,73", vec![33]),
            ("33,73garbage", vec![33, 73]),
            ("73", vec![33, 73]),
        ] {
            let (spinners, why) = SiblingSpinner::from_list(33, list, &allowed);
            assert!(spinners.is_empty() && why.is_some(), "{list}: {why:?}");
        }
        assert_eq!(SiblingSpinner::from_list(33, "33", &[33]).1, None);
        let idle = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            |_| {
                let mut w = planted_window(1.0, 0.0);
                w.core_busy = false;
                Ok((MeasuredWindow::Made(w), None))
            },
        );
        assert!(
            matches!(idle, Err(CalibrationFailure::DidNotFinish(_))),
            "{idle:?}"
        );
    }

    #[test]
    fn a_descheduled_spinner_does_not_count_as_a_busy_core() {
        assert!(sibling_stayed_busy(true, true));
        assert!(!sibling_stayed_busy(false, true), "spinner never ran");
        assert!(!sibling_stayed_busy(true, false), "sibling went idle");
        assert!(!sibling_stayed_busy(false, false));
    }

    fn planted_window(share: f64, outside: f64) -> irq_counter::CalibrationWindow {
        irq_counter::CalibrationWindow {
            counter: 70,
            local_timer: 70,
            cpu_total: 77,
            runtime_us: (70_000.0 * share) as u64,
            wall_us: 70_000,
            outside,
            cpu_busy: true,
            migrated: false,
            core_busy: true,
        }
    }

    /// The loop itself, through its injected source: 19 deciding-
    /// nothing windows then a wrapped 20th ends the CPU at exactly
    /// 20 attempts. Deleting the loop's abandon_after call makes
    /// this run to the full attempt budget instead.
    #[test]
    fn calibrate_abandons_at_twenty_when_the_twentieth_wraps() {
        let calls = std::cell::Cell::new(0usize);
        let outcome = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            |_| {
                calls.set(calls.get() + 1);
                Ok((
                    if calls.get() == CALIBRATION_ABANDON_WINDOWS {
                        MeasuredWindow::Wrapped
                    } else {
                        MeasuredWindow::Made(planted_window(0.40, 0.0))
                    },
                    None,
                ))
            },
        );
        assert_eq!(calls.get(), CALIBRATION_ABANDON_WINDOWS);
        assert!(
            matches!(outcome, Err(CalibrationFailure::DidNotFinish(_))),
            "{outcome:?}"
        );
    }

    /// Every window wraps: abandonment still fires at the 20th
    /// attempt, so wrapped windows cannot burn the budget the
    /// caller's rotation needs.
    #[test]
    fn calibrate_abandons_at_twenty_under_repeated_wraps() {
        let calls = std::cell::Cell::new(0usize);
        let outcome = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            |_| {
                calls.set(calls.get() + 1);
                Ok((MeasuredWindow::Wrapped, None))
            },
        );
        assert_eq!(calls.get(), CALIBRATION_ABANDON_WINDOWS);
        assert!(
            matches!(outcome, Err(CalibrationFailure::DidNotFinish(_))),
            "{outcome:?}"
        );
    }

    /// A window discarded for read share doubles the next spin:
    /// the loop compares the discard count from BEFORE the window
    /// was recorded. Taking it after the recompute (the delta
    /// regression) leaves the spin unchanged here.
    #[test]
    fn calibrate_doubles_the_spin_after_a_read_share_discard() {
        let spins = std::cell::RefCell::new(Vec::new());
        let outcome = calibrate_with(
            0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(60),
            CALIBRATION_SPIN,
            None,
            |spin| {
                spins.borrow_mut().push(spin);
                Ok((
                    if spins.borrow().len() == 1 {
                        MeasuredWindow::Made(planted_window(0.90, 0.5))
                    } else {
                        MeasuredWindow::Made(planted_window(0.40, 0.0))
                    },
                    None,
                ))
            },
        );
        assert!(
            matches!(outcome, Err(CalibrationFailure::DidNotFinish(_))),
            "{outcome:?}"
        );
        let spins = spins.borrow();
        assert_eq!(spins.len(), CALIBRATION_ABANDON_WINDOWS);
        assert_eq!(spins[1], spins[0] * 2, "spins: {spins:?}");
    }

    /// At its predictable shared-directory path the probe lock follows
    /// neither a planted link nor a planted FIFO: both refuse promptly
    /// instead of locking whatever they name or blocking on the FIFO.
    #[test]
    fn the_probe_lock_refuses_a_link_or_fifo_instead_of_a_regular_file() {
        use std::os::unix::ffi::OsStrExt;
        let directory = std::env::temp_dir().join(format!(
            "hermit-probe-lock-test-{}-hardened",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let lock_path = directory.join("probe.lock");
        let target = directory.join("elsewhere.lock");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();
        assert!(ProbeLock::try_acquire(&lock_path).is_err(), "link refused");
        assert!(ProbeLock::acquire(&lock_path).is_err(), "link refused");
        std::fs::remove_file(&lock_path).unwrap();
        let c_path = std::ffi::CString::new(lock_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a NUL-terminated path that does not exist.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(ProbeLock::try_acquire(&lock_path).is_err(), "FIFO refused");
        std::fs::remove_dir_all(&directory).ok();
    }

    /// PKRU instructions run only with both the XCR0 component and OSPKE; the
    /// subsets without PKRU (C6) run with neither, and a host with the
    /// component but without OSPKE is refused.
    #[test]
    fn pkru_instructions_need_the_component_and_ospke() {
        assert_eq!(pkru_usable(0x2e7, true), Ok(true));
        assert_eq!(pkru_usable(0xe7, true), Ok(false));
        assert_eq!(pkru_usable(0xe7, false), Ok(false));
        assert_eq!(pkru_usable(0x7, false), Ok(false));
        assert!(
            pkru_usable(0x2e7, false)
                .unwrap_err()
                .why()
                .contains("OSPKE")
        );
        assert!(pkru_usable(0x207, false).is_err());
    }

    #[test]
    fn busy_throughout_decides_both_branches() {
        let min = JIFFY_IDLE_MIN_WINDOW.as_micros() as u64;
        // Exact cpuidle: busy only where neither time nor entries moved.
        assert!(cpu_busy_throughout(Some((Some(0), Some(0))), None, 1));
        assert!(!cpu_busy_throughout(Some((Some(1), Some(0))), None, min));
        assert!(!cpu_busy_throughout(Some((Some(0), Some(1))), None, min));
        assert!(!cpu_busy_throughout(Some((None, Some(0))), Some(0), min));
        // Jiffy fallback: zero idle ticks over a long-enough window.
        assert!(cpu_busy_throughout(None, Some(0), min));
        assert!(!cpu_busy_throughout(None, Some(0), min - 1));
        assert!(!cpu_busy_throughout(None, Some(1), min));
        assert!(!cpu_busy_throughout(None, None, min));
    }

    #[test]
    fn cpu_lists_parse_for_nohz_membership() {
        assert!(cpu_in_list("2,160", 160));
        assert!(cpu_in_list("1-3,8", 2));
        assert!(!cpu_in_list("1-3,8", 4));
        assert!(!cpu_in_list("", 0));
        assert!(!cpu_in_list("(null)", 0));
    }

    #[test]
    fn cpu_idle_jiffies_reads_the_cpus_own_line() {
        let text = "cpu  1 2 3 40 5 6 7 8\ncpu0 1 2 3 40 5 6 7 8\ncpu12 1 2 3 400 50 6 7 8\n";
        assert_eq!(cpu_idle_jiffies(text, 0), Some(45));
        assert_eq!(cpu_idle_jiffies(text, 12), Some(450));
        assert_eq!(cpu_idle_jiffies(text, 3), None);
        assert_eq!(cpu_idle_jiffies("", 0), None);
    }

    /// RDPKRU. Safety: CR4.PKE must be set (CPUID.7.0:ECX.OSPKE).
    unsafe fn rdpkru() -> u32 {
        let pkru: u32;
        // SAFETY: the caller checked OSPKE; RDPKRU reads PKRU into EAX and
        // zeroes EDX.
        unsafe {
            std::arch::asm!("rdpkru", in("ecx") 0, out("eax") pkru, out("edx") _,
                options(nomem, nostack, preserves_flags));
        }
        pkru
    }

    /// WRPKRU. Safety: CR4.PKE must be set, and `pkru` must leave key 0
    /// accessible.
    unsafe fn wrpkru(pkru: u32) {
        // SAFETY: the caller checked OSPKE and the value.
        unsafe {
            std::arch::asm!("wrpkru", in("eax") pkru, in("ecx") 0, in("edx") 0,
                options(nostack, preserves_flags));
        }
    }

    /// The arm's PKRU guards in the assembly, both ways: with the flag clear it
    /// runs neither RDPKRU nor WRPKRU (and reports PKRU 0), which is how a host
    /// without protection keys runs the subset cases; with it set (where this
    /// host has OSPKE) it sets the probe's PKRU and restores the caller's.
    /// Where this host has OSPKE the caller's PKRU is a distinctive value, so an
    /// unguarded WRPKRU with the flag clear, or a missing restore with it set,
    /// leaves the caller's PKRU changed.
    #[test]
    fn an_arm_runs_with_and_without_pkru_instructions() {
        if std::arch::x86_64::__cpuid(1).ecx & (1 << 27) == 0 {
            return; // no OSXSAVE: not an x86-64-v3 host
        }
        // SAFETY: OSXSAVE is set.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        let ospke = native_ospke();
        for pkru in [false, true] {
            if pkru && !ospke {
                continue;
            }
            let mut save = Area::boxed();
            let image = Area::boxed();
            let mut ones = Area::boxed();
            ones.0[..64].fill(0xa5);
            let mut ctx = ArmCtx {
                kind: Kind::Vzeroupper as u32,
                component: 0,
                mxcsr: 0x1f80,
                mode: Mode::Reference as u32,
                xcr0,
                save_area: save.0.as_mut_ptr(),
                image: image.0.as_ptr(),
                fd_to_peer: -1,
                fd_from_peer: -1,
                tgid: 0,
                tid: 0,
                ones: ones.0.as_ptr(),
                pkru_out: 0xdead,
                avx512: (xcr0 & AVX512_COMPONENTS != 0) as u32,
                cpuid_cycles: 0,
                seq: 0,
                reply: 0,
                pkru: u8::from(pkru),
                _pad: 0,
                status: 0,
                saved_pkru: 0,
                saved_mxcsr: 0,
                mpx_image: image.0.as_ptr(),
                mpx: 0,
                _pad_tail: [0; 7],
            };
            // Keys 0 and 1 stay fully accessible, so this thread's memory, all
            // of it under key 0, stays usable whatever the arm does.
            const CALLER_PKRU: u32 = 0x5555_5550;
            let original = ospke.then(|| {
                // SAFETY: OSPKE is set, so RDPKRU and WRPKRU are enabled.
                let original = unsafe { rdpkru() };
                unsafe { wrpkru(CALLER_PKRU) };
                original
            });
            // SAFETY: the context and its buffers outlive the call; Reference
            // mode uses no descriptor.
            let status = unsafe { asm::hermit_xinuse_arm(&mut ctx) };
            if let Some(original) = original {
                // SAFETY: as above.
                let after = unsafe { rdpkru() };
                unsafe { wrpkru(original) };
                assert_eq!(after, CALLER_PKRU, "pkru {pkru}: the caller's PKRU changed");
            }
            assert_eq!(
                ArmStatus::from_raw(status),
                Some(ArmStatus::Ok),
                "pkru {pkru}"
            );
            assert_eq!(
                ctx.pkru_out,
                if pkru { 0x5555_5554 } else { 0 },
                "pkru {pkru}"
            );
        }
    }

    /// The peer loop's PKRU guards, both ways, as for the arm: in the two
    /// states that write PKRU with WRPKRU, a peer with the flag clear leaves
    /// its thread's PKRU alone, and one with the flag set restores it at the
    /// end. Where this host has OSPKE the thread's PKRU starts at a value
    /// neither state writes, so an unguarded WRPKRU or a missing restore shows.
    #[test]
    fn the_peer_loop_runs_with_and_without_pkru_instructions() {
        if std::arch::x86_64::__cpuid(1).ecx & (1 << 27) == 0 {
            return; // no OSXSAVE: not an x86-64-v3 host
        }
        // SAFETY: OSXSAVE is set.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        let ospke = native_ospke();
        for pkru in [false, true] {
            if pkru && !ospke {
                continue;
            }
            for state in [PeerState::DirtyPkruDiffers, PeerState::DirtyWrpkruZero] {
                let (mut to_peer, mut from_peer) = ([0i32; 2], [0i32; 2]);
                // SAFETY: each array has room for the two descriptors.
                unsafe {
                    assert_eq!(libc::pipe2(to_peer.as_mut_ptr(), libc::O_CLOEXEC), 0);
                    assert_eq!(libc::pipe2(from_peer.as_mut_ptr(), libc::O_CLOEXEC), 0);
                }
                // One handshake, then the byte that ends the loop.
                let bytes = [1u8, asm::PEER_EXIT];
                // SAFETY: writes two bytes from a live buffer into an empty pipe.
                assert_eq!(
                    unsafe { libc::write(to_peer[1], bytes.as_ptr().cast(), 2) },
                    2
                );
                let (fd_in, fd_out) = (to_peer[0], from_peer[1]);
                // PKRU is per thread, so the peer runs on a thread of its own,
                // as in the probe.
                let (status, rounds, after) = std::thread::spawn(move || {
                    // Keys 0 to 2 stay fully accessible, and neither state
                    // writes this value.
                    const THREAD_PKRU: u32 = 0x5555_5540;
                    let image = Area::boxed();
                    let mut ones = Area::boxed();
                    ones.0[..64].fill(0xa5);
                    let mut ctx = PeerCtx {
                        state: state as u32,
                        fd_in,
                        fd_out,
                        avx512: (xcr0 & AVX512_COMPONENTS != 0) as u32,
                        image: image.0.as_ptr(),
                        xcr0,
                        ones: ones.0.as_ptr(),
                        tgid: 0,
                        tid: 0,
                        expected_cpu: 0,
                        wrong_cpu: 0,
                        status: 0,
                        rounds: 0,
                        byte: 0,
                        reply: 0,
                        pkru: u8::from(pkru),
                        _pad: 0,
                        cpu_out: 0,
                        saved_pkru: 0,
                        saved_mxcsr: 0,
                        mpx_image: image.0.as_ptr(),
                        mpx: 0,
                        _pad_tail: [0; 7],
                    };
                    // SAFETY: OSPKE is set, so RDPKRU and WRPKRU are enabled.
                    let original = ospke.then(|| unsafe {
                        let original = rdpkru();
                        wrpkru(THREAD_PKRU);
                        original
                    });
                    // SAFETY: the context and its buffers outlive the call; the
                    // two states use neither the image nor tgid and tid.
                    let status = unsafe { asm::hermit_xinuse_peer_loop(&mut ctx) };
                    // SAFETY: as above.
                    let after = original.map(|original| unsafe {
                        let after = rdpkru();
                        wrpkru(original);
                        (after, THREAD_PKRU)
                    });
                    (status, ctx.rounds, after)
                })
                .join()
                .unwrap();
                let mut reply = [0u8; 1];
                // SAFETY: reads one byte into a live buffer; the peer wrote it.
                let read = unsafe { libc::read(from_peer[0], reply.as_mut_ptr().cast(), 1) };
                // SAFETY: the four descriptors were created above.
                unsafe {
                    for fd in to_peer.into_iter().chain(from_peer) {
                        libc::close(fd);
                    }
                }
                assert_eq!(status, 0, "pkru {pkru} {state:?}");
                assert_eq!((rounds, read, reply[0]), (1, 1, 2), "pkru {pkru} {state:?}");
                if let Some((after, before)) = after {
                    assert_eq!(
                        after, before,
                        "pkru {pkru} {state:?}: the thread's PKRU changed"
                    );
                }
            }
        }
    }

    /// A peer that fails before it serves a handshake is refused, not waited
    /// on.
    #[test]
    fn a_peer_that_cannot_start_is_refused() {
        let tid = AtomicU64::new(0);
        let handle = std::thread::spawn(|| -> Result<u32, ProbeRefusal> {
            Err(ProbeRefusal::refused(
                "cannot pin the probe to CPU 7: Invalid argument",
            ))
        });
        let refusal = await_peer_start(&tid, handle).unwrap_err();
        assert!(refusal.why().contains("did not start"), "{refusal}");
        assert!(refusal.why().contains("cannot pin"), "{refusal}");
    }

    /// When a failed peer closes its reply descriptor, an arm blocked reading
    /// a reply sees end-of-file instead of waiting forever; and the
    /// descriptor is closed only once.
    #[test]
    fn a_failed_peer_ends_a_pending_reply_read() {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` has room for the two descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let reply = Arc::new(AtomicI32::new(fds[1]));
        let peer = reply.clone();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            close_peer_reply(&peer);
        });
        let mut byte = [0u8; 1];
        // SAFETY: reads at most one byte into a live buffer.
        let read = unsafe { libc::read(fds[0], byte.as_mut_ptr().cast(), 1) };
        closer.join().unwrap();
        assert_eq!(read, 0);
        close_peer_reply(&reply);
        assert_eq!(reply.load(Ordering::SeqCst), -1);
        // SAFETY: the read end was created above and is not used again.
        unsafe { libc::close(fds[0]) };
    }

    /// A /proc/stat text whose cpuN lines have the given (busy, idle) jiffies.
    fn proc_stat(cpus: &[(usize, u64, u64)]) -> String {
        let mut text = String::from("cpu  0 0 0 0 0 0 0 0 0 0\n");
        for (cpu, busy, idle) in cpus {
            text.push_str(&format!("cpu{cpu} {busy} 0 0 {idle} 0 0 0 0 0 0\n"));
        }
        text
    }

    #[test]
    fn the_probe_takes_the_lowest_idle_cpu_and_otherwise_the_idlest() {
        let before = proc_stat(&[(1, 0, 0), (2, 0, 0), (40, 0, 0), (41, 0, 0)]);
        // CPUs 1 and 2 busy, 40 and 41 idle: the lowest idle one, 40.
        let after = proc_stat(&[(1, 10, 0), (2, 9, 1), (40, 0, 10), (41, 0, 10)]);
        assert_eq!(
            choose_probe_cpu(&[1, 2, 40, 41], &before, &after, &[]),
            Some(40)
        );
        // Every CPU at least partly busy: the idlest, the lower on a tie.
        let after = proc_stat(&[(1, 10, 0), (2, 5, 5), (40, 2, 8), (41, 2, 8)]);
        assert_eq!(
            choose_probe_cpu(&[1, 2, 40, 41], &before, &after, &[]),
            Some(40)
        );
        // Only allowed CPUs are considered.
        assert_eq!(choose_probe_cpu(&[1, 2], &before, &after, &[]), Some(2));
        assert_eq!(choose_probe_cpu(&[], &before, &after, &[]), None);
    }

    #[test]
    fn affinity_collapses_after_a_pin_but_the_pre_pin_set_rotates() {
        // The R1 trap itself, on a spawned thread (the test
        // process's own affinity is untouched): after pinning,
        // allowed_cpus() sees only the pinned CPU, while the set
        // read before the pin still offers another candidate.
        // The premise needs two allowed CPUs (one to pin, one to
        // rotate to): assert it by name rather than passing
        // silently on a one-CPU host.
        let before = allowed_cpus().expect("affinity readable");
        assert!(
            before.len() >= 2,
            "rotation premise needs at least 2 allowed CPUs, host offers {before:?}"
        );
        let first = before[0];
        let handle = std::thread::spawn(move || {
            pin_to(first).expect("pin succeeds");
            allowed_cpus().expect("affinity readable after pin")
        });
        let after = handle.join().expect("pin thread panicked");
        assert_eq!(after, vec![first], "post-pin affinity collapses");
        assert!(
            !rotation_candidates(&before, &[first]).is_empty(),
            "the pre-pin set still offers another CPU"
        );
    }

    #[test]
    fn rotation_sees_the_other_cpus_after_a_pin() {
        // The allowed set is read once before any pin; excluding
        // the tried ones from THAT set (not from a re-read of the
        // pinned thread's affinity) is what lets rotation reach
        // the other CPUs at all.
        assert_eq!(rotation_candidates(&[2, 160], &[2]), vec![160]);
        assert_eq!(rotation_candidates(&[2, 160], &[]), vec![2, 160]);
        assert_eq!(
            rotation_candidates(&[2, 160], &[2, 160]),
            Vec::<usize>::new()
        );
        assert_eq!(rotation_candidates(&[2, 160], &[3]), vec![2, 160]);
    }

    #[test]
    fn only_covered_component_sets_are_admitted() {
        assert_eq!(check_xcr0(0x2ff), Ok(()), "Skylake-SP with MPX");
        assert_eq!(check_xcr0(0x2e7), Ok(()));
        assert_eq!(check_xcr0(0xff), Ok(()), "MPX and AVX-512 without PKRU");
        assert_eq!(check_xcr0(0x21f), Ok(()), "MPX and PKRU without AVX-512");
        assert_eq!(check_xcr0(0x1f), Ok(()), "MPX without AVX-512 or PKRU");
        assert_eq!(check_xcr0(0x207), Ok(()), "AVX2-only host with PKRU");
        assert_eq!(check_xcr0(0x7), Ok(()));
        assert!(check_xcr0(0x3).is_err(), "no AVX");
        assert!(check_xcr0(0x267).is_err(), "partial AVX-512");
        assert!(check_xcr0(0x2ef).is_err(), "BNDREGS without BNDCSR");
        assert!(check_xcr0(0x2f7).is_err(), "BNDCSR without BNDREGS");
        assert!(check_xcr0(0x2ff | (1 << 17)).is_err(), "MPX plus TILECFG");
        assert!(check_xcr0(0x2ff | (1 << 19)).is_err(), "MPX plus APX");
        // APX (bit 19) and AMX (17, 18) are outside the probe.
        assert!(check_xcr0(0x802e7).is_err());
        assert!(check_xcr0(0x602e7).is_err());
        assert!(
            check_xcr0(0x2e7 | (1 << 62)).is_err(),
            "all 64 bits are checked"
        );
    }

    #[test]
    fn the_case_list_matches_its_independent_count() {
        for xcr0 in [0x2ffu64, 0x2e7, 0xff, 0x21f, 0x1f, 0x207, 0xe7, 0x7] {
            let cases = case_list(xcr0).unwrap();
            assert_eq!(cases.len(), expected_case_count(xcr0), "xcr0 {xcr0:#x}");
            for case in &cases {
                assert_eq!(case.targets & !xcr0, 0, "{case:?}");
                assert_eq!(case.live & !xcr0, 0, "{case:?}");
                assert_eq!(case.targets & case.live, 0, "{case:?}");
                assert_ne!(case.targets, 0, "{case:?}");
            }
        }
        assert_eq!(case_list(0x2ff).unwrap().len(), 39);
        assert_eq!(case_list(0xff).unwrap().len(), 34);
        assert_eq!(case_list(0x2e7).unwrap().len(), 33);
        assert_eq!(case_list(0x21f).unwrap().len(), 27);
        // AVX2-only hosts get no AVX-512 instruction.
        assert!(case_list(0x207).unwrap().iter().all(|c| !matches!(
            c.kind,
            Kind::Hi16Zero | Kind::PxorVzeroupperHi16 | Kind::OpmaskZero
        )));
    }

    #[test]
    fn schedstat_timeslices_are_read_by_version() {
        let text = "version 17\ntimestamp 5\ncpu0 0 0 0 0 0 0 7 8 440964198\ncpu3 0 0 0 0 0 0 1 2 1072656639\n";
        assert_eq!(parse_schedstat_timeslices(text, 3), Ok(1_072_656_639));
        assert!(parse_schedstat_timeslices(text, 4).is_err());
        assert!(parse_schedstat_timeslices("version 18\ncpu0 0 0 0 0 0 0 1 2 3\n", 0).is_err());
        assert!(parse_schedstat_timeslices("cpu0 0 0 0 0 0 0 1 2 3\n", 0).is_err());
    }

    /// The 0x2e7 (no-MPX) case set is byte-identical before and after MPX
    /// widening: this golden list was captured from the pre-widening code.
    /// A host without MPX must see exactly these cases, in this order.
    #[test]
    fn the_2e7_case_list_is_unchanged_by_mpx_widening() {
        let golden = vec![
            Case {
                kind: Kind::XrstorInit,
                component: 0,
                targets: 1,
                live: 742,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 0,
                targets: 1,
                live: 742,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 0,
                targets: 1,
                live: 742,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 1,
                targets: 2,
                live: 741,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 1,
                targets: 2,
                live: 741,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 1,
                targets: 2,
                live: 741,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 2,
                targets: 4,
                live: 739,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 2,
                targets: 4,
                live: 739,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 2,
                targets: 4,
                live: 739,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 5,
                targets: 32,
                live: 711,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 5,
                targets: 32,
                live: 711,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 5,
                targets: 32,
                live: 711,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 6,
                targets: 64,
                live: 679,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 6,
                targets: 64,
                live: 679,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 6,
                targets: 64,
                live: 679,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 7,
                targets: 128,
                live: 615,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 7,
                targets: 128,
                live: 615,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 7,
                targets: 128,
                live: 615,
            },
            Case {
                kind: Kind::XrstorInit,
                component: 9,
                targets: 512,
                live: 231,
            },
            Case {
                kind: Kind::XrstorHeaderSet,
                component: 9,
                targets: 512,
                live: 231,
            },
            Case {
                kind: Kind::CompactedXrstorInit,
                component: 9,
                targets: 512,
                live: 231,
            },
            Case {
                kind: Kind::WrpkruZero,
                component: 0,
                targets: 512,
                live: 231,
            },
            Case {
                kind: Kind::Sigreturn,
                component: 0,
                targets: 512,
                live: 231,
            },
            Case {
                kind: Kind::Vzeroupper,
                component: 0,
                targets: 68,
                live: 675,
            },
            Case {
                kind: Kind::LegacyPxor,
                component: 0,
                targets: 2,
                live: 741,
            },
            Case {
                kind: Kind::Vex128Zero,
                component: 0,
                targets: 70,
                live: 673,
            },
            Case {
                kind: Kind::Hi16Zero,
                component: 0,
                targets: 128,
                live: 615,
            },
            Case {
                kind: Kind::PxorVzeroupperHi16,
                component: 0,
                targets: 198,
                live: 545,
            },
            Case {
                kind: Kind::OpmaskZero,
                component: 0,
                targets: 32,
                live: 711,
            },
            Case {
                kind: Kind::X87FullInit,
                component: 0,
                targets: 1,
                live: 742,
            },
            Case {
                kind: Kind::X87DirtyFullInit,
                component: 0,
                targets: 1,
                live: 742,
            },
            Case {
                kind: Kind::FxrstorInit,
                component: 0,
                targets: 3,
                live: 740,
            },
            Case {
                kind: Kind::VzeroallAll,
                component: 0,
                targets: 198,
                live: 545,
            },
        ];
        assert_eq!(case_list(0x2e7).unwrap(), golden);
    }

    #[test]
    fn extra_bits_parse_decimal_and_hex_and_refuse_the_rest() {
        use std::ffi::OsStr;
        assert_eq!(extra_bits_from(None), Ok(0));
        assert_eq!(extra_bits_from(Some(OsStr::new("0"))), Ok(0));
        assert_eq!(extra_bits_from(Some(OsStr::new("131072"))), Ok(1 << 17));
        assert_eq!(extra_bits_from(Some(OsStr::new("0x20000"))), Ok(1 << 17));
        assert_eq!(extra_bits_from(Some(OsStr::new("0X18"))), Ok(0x18));
        for bad in ["", "0x", "junk", "0xzz", "-1", "1.5"] {
            let refusal = extra_bits_from(Some(OsStr::new(bad))).unwrap_err();
            assert!(
                refusal.why().contains(XCR0_EXTRA_TEST_ENV),
                "{bad:?}: {refusal}"
            );
        }
    }

    /// The dirty MPX images hold distinct arm/peer values at the layout's
    /// offsets, with BNDCFGU's enable and reserved bits clear.
    #[test]
    fn mpx_dirty_images_are_distinct_and_keep_bounds_checks_off() {
        let layout = Layout {
            xcr0: 0x2ff,
            size: 2696,
            components: vec![(2, 576, 256), (3, 960, 64), (4, 1024, 64)],
        };
        assert_eq!(mpx_offsets(&layout), Some((960, 1024)));
        let word =
            |area: &Area, at: usize| u64::from_le_bytes(area.0[at..at + 8].try_into().unwrap());
        let (mut arm, mut peer) = (Area::boxed(), Area::boxed());
        fill_mpx_dirty_image(&mut arm, &layout, false);
        fill_mpx_dirty_image(&mut peer, &layout, true);
        assert_eq!(word(&arm, 512), MPX_COMPONENTS);
        assert_eq!(word(&arm, 960), ARM_BND[0]);
        assert_eq!(word(&peer, 960), PEER_BND[0]);
        assert_ne!(arm.0[960..1088], peer.0[960..1088], "arm differs from peer");
        for area in [&arm, &peer] {
            let cfgu = word(area, 1024);
            assert_eq!(cfgu & 0xfff, 0, "EN, PRESERVE, reserved clear");
            assert_ne!(cfgu, 0, "nonzero bounds-directory base");
            assert_ne!(word(area, 1032), 0, "nonzero BNDSTATUS");
        }
        let no_mpx = Layout {
            xcr0: 0x2e7,
            size: 2568,
            components: vec![(2, 576, 256)],
        };
        assert_eq!(mpx_offsets(&no_mpx), None);
    }

    /// MPX components use the generic initial rule (all-zero values), as
    /// measured on a Xeon Gold 6138 (0xD.3 64@960, 0xD.4 64@1024, size 2696).
    #[test]
    fn mpx_components_are_recognized_initial_or_live() {
        let layout = Layout {
            xcr0: 0x2ff,
            size: 2696,
            components: vec![
                (2, 576, 256),
                (3, 960, 64),
                (4, 1024, 64),
                (5, 1088, 64),
                (6, 1152, 512),
                (7, 1664, 1024),
                (9, 2688, 8),
            ],
        };
        let mut image = vec![0u8; 2696];
        assert!(layout.is_initial(&image, 0, 3), "header bit clear");
        assert!(layout.is_initial(&image, 0, 4), "header bit clear");
        image[512..520].copy_from_slice(&0x18u64.to_le_bytes());
        assert!(layout.is_initial(&image, 0, 3), "zero BNDREGS values");
        assert!(layout.is_initial(&image, 0, 4), "zero BNDCSR values");
        image[960] = 1;
        assert!(!layout.is_initial(&image, 0, 3), "dirty BND0");
        assert!(layout.is_initial(&image, 0, 4));
        image[1024] = 1;
        assert!(!layout.is_initial(&image, 0, 4), "dirty BNDCFGU");
    }

    #[test]
    fn initial_state_is_recognized_from_the_header_or_the_values() {
        let layout = Layout {
            xcr0: 0x207,
            size: 832,
            components: vec![(2, 576, 256)],
        };
        let mut image = vec![0u8; 832];
        assert!(layout.is_initial(&image, 0, 0), "header bit clear");
        image[512] = 0b111;
        image[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        assert!(layout.is_initial(&image, 0, 0), "initial x87 values");
        image[40] = 1;
        assert!(!layout.is_initial(&image, 0, 0), "a nonzero ST register");
        assert!(layout.is_initial(&image, 0, 2));
        image[600] = 1;
        assert!(!layout.is_initial(&image, 0, 2));
        image[513] = 0b10;
        assert!(layout.is_initial(&image, 0, 9));
        assert!(!layout.is_initial(&image, 4, 9));
    }

    /// Recorded-layout SSE semantics (scope b): on the layouts recorded
    /// for an EPYC 9D85 (XCR0 0x2e7, 2440 bytes, detcore's `epyc_9d85`
    /// CPUID fixture) and a Xeon Gold 6138 (XCR0 0x2ff, 2696 bytes),
    /// pin what `is_initial` decides for SSE across the full zero-XMM
    /// matrix {MXCSR 0x1f80, 0x3f80} x {header bit clear, set}, plus
    /// dirty XMM under each header state. This pins only the
    /// `is_initial` half of the refusal: the measured Skylake-SP flip
    /// (headers 0x2a1 and 0x2a3, MXCSR 0x3f80, XMM zero) is initial
    /// on both sides here, and the probe refuses it through the
    /// full-image `compare`, which this test does not exercise.
    #[test]
    fn recorded_layout_sse_flip_is_initial_on_both_sides_yet_differs() {
        for (xcr0, size, components) in [
            (
                0x2e7u64,
                2440usize,
                vec![
                    (2, 576, 256),
                    (5, 832, 64),
                    (6, 896, 512),
                    (7, 1408, 1024),
                    (9, 2432, 8),
                ],
            ),
            (
                0x2ff,
                2696,
                vec![
                    (2, 576, 256),
                    (3, 960, 64),
                    (4, 1024, 64),
                    (5, 1088, 64),
                    (6, 1152, 512),
                    (7, 1664, 1024),
                    (9, 2688, 8),
                ],
            ),
        ] {
            let layout = Layout {
                xcr0,
                size,
                components,
            };
            let mut before = vec![0u8; size];
            before[24..28].copy_from_slice(&0x3f80u32.to_le_bytes());
            before[512..520].copy_from_slice(&0x2a1u64.to_le_bytes());
            let mut after = before.clone();
            after[512..520].copy_from_slice(&0x2a3u64.to_le_bytes());
            assert!(layout.is_initial(&before, 0, 1), "xcr0 {xcr0:#x} before");
            assert!(layout.is_initial(&after, 0, 1), "xcr0 {xcr0:#x} after");
            assert_ne!(before, after, "xcr0 {xcr0:#x}: header flip is visible");
            // Default MXCSR reaches the values check on the header-set side.
            after[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
            assert!(
                layout.is_initial(&after, 0, 1),
                "xcr0 {xcr0:#x} default MXCSR, header set"
            );
            // The fourth zero-XMM cell: default MXCSR, header clear.
            before[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
            assert!(
                layout.is_initial(&before, 0, 1),
                "xcr0 {xcr0:#x} default MXCSR, header clear"
            );
            // With the header bit clear, the component counts as initial
            // whatever the XMM area holds.
            before[160] = 1;
            assert!(
                layout.is_initial(&before, 0, 1),
                "xcr0 {xcr0:#x} dirty XMM under clear header"
            );
            // The same dirty bytes are live once the header bit is set,
            // at either end of the XMM area.
            before[512..520].copy_from_slice(&0x2a3u64.to_le_bytes());
            assert!(
                !layout.is_initial(&before, 0, 1),
                "xcr0 {xcr0:#x} dirty XMM"
            );
            before[160] = 0;
            before[415] = 1;
            assert!(
                !layout.is_initial(&before, 0, 1),
                "xcr0 {xcr0:#x} dirty last XMM byte"
            );
        }
    }

    fn calibration_key() -> CalibrationKey {
        CalibrationKey {
            kernel_release: "7.1.3".into(),
            boot_id: "boot-a".into(),
            cpu: "AuthenticAMD family 0x1a model 0x11 stepping 0x0".into(),
            microcode: "0xb101054".into(),
            online_cpus: "0-315".into(),
            event_config: 0x2c,
            code_version: calibration_digest::CALIBRATION_CODE_DIGEST.to_owned(),
        }
    }

    fn calibration_sum() -> irq_counter::CalibrationSums {
        let mut sums = irq_counter::CalibrationSums::default();
        sums.counter = 200;
        sums.timer_expected = 200.0;
        sums.timer_total = 200;
        sums.counter_near = 200;
        sums.total_near = 210;
        sums.timer_near_expected = 200.0;
        sums
    }

    fn cached_calibration() -> CachedCalibration {
        CachedCalibration {
            counter: 200,
            timer_expected: 200.0,
            timer_total: 200,
            counter_near: 200,
            total_near: 210,
            timer_near_expected: 200.0,
            outside: 0.0,
            cpu: 3,
        }
    }

    #[test]
    fn calibration_key_mismatch_names_each_field() {
        type Change = fn(&mut CalibrationKey);
        let changes: [(&str, Change); 7] = [
            ("kernel_release", |k| k.kernel_release.push('+')),
            ("boot_id", |k| k.boot_id = "boot-b".into()),
            ("cpu", |k| k.cpu.push('+')),
            ("microcode", |k| k.microcode = "0xb101055".into()),
            ("online_cpus", |k| k.online_cpus = "0-159".into()),
            ("event_config", |k| k.event_config += 1),
            ("code_version", |k| k.code_version.push('+')),
        ];
        let key = calibration_key();
        assert_eq!(key.mismatch(&key.clone()), None, "positive control");
        for (field, change) in changes {
            let mut other = key.clone();
            change(&mut other);
            assert_eq!(key.mismatch(&other), Some(field), "field {field}");
        }
    }

    #[test]
    fn calibration_key_empty_fields_are_named() {
        for field in [
            "kernel_release",
            "boot_id",
            "cpu",
            "microcode",
            "online_cpus",
        ] {
            let mut key = calibration_key();
            match field {
                "kernel_release" => key.kernel_release.clear(),
                "boot_id" => key.boot_id.clear(),
                "cpu" => key.cpu.clear(),
                "microcode" => key.microcode.clear(),
                _ => key.online_cpus.clear(),
            }
            assert_eq!(key.empty_field(), Some(field), "field {field}");
        }
        assert_eq!(calibration_key().empty_field(), None);
    }

    #[test]
    fn calibration_cache_hit_miss_reasons_are_named() {
        const CONFIG: u64 = 0x2c;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let key = calibration_key();
        // Absent, then a positive-control hit under the injected key (any
        // binary identity: the key has no binary field by construction).
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Absent
            ))
        );
        assert!(store_calibration_at(
            path.clone(),
            &key,
            CONFIG,
            false,
            false,
            3,
            &calibration_sum(),
        ));
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Ok(cached_calibration())
        );
        // A changed key field is refused through the real load path, by name.
        let mut other = key.clone();
        other.boot_id = "boot-b".into();
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &other, CONFIG, false, false),
            Err(CalibrationMiss::KeyField("boot_id"))
        );
        // Wrong inputs and an unreadable key field are each named.
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG + 1, false, false),
            Err(CalibrationMiss::Inputs)
        );
        let mut empty = key.clone();
        empty.online_cpus.clear();
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &empty, CONFIG, false, false),
            Err(CalibrationMiss::EmptyField("online_cpus"))
        );
        // Hypervisor and hybrid consult nothing, even with an entry stored.
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, true, false),
            Err(CalibrationMiss::Hypervisor)
        );
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, true),
            Err(CalibrationMiss::Hybrid)
        );
        // A stored entry whose sums no longer bind is refused by name.
        let mut bad = cached_calibration();
        bad.counter = 0;
        assert!(crate::host_qualification::store_for(
            &path,
            &key,
            &calibration_inputs(CONFIG),
            &bad,
        ));
        assert!(matches!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Err(CalibrationMiss::VerdictRefused(_))
        ));
        // Garbage and truncated bytes are Corrupt; a bumped schema is Schema.
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Corrupt
            ))
        );
        assert!(crate::host_qualification::store_for(
            &path,
            &key,
            &calibration_inputs(CONFIG),
            &cached_calibration(),
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, &text[..text.len() / 2]).unwrap();
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Corrupt
            ))
        );
        assert!(crate::host_qualification::store_for(
            &path,
            &key,
            &calibration_inputs(CONFIG),
            &cached_calibration(),
        ));
        let before = std::fs::read(&path).unwrap();
        let mut entry: serde_json::Value = serde_json::from_slice(&before).unwrap();
        entry["schema"] = serde_json::json!(999);
        std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
        assert_ne!(
            std::fs::read(&path).unwrap(),
            before,
            "the schema edit changed no bytes"
        );
        assert_eq!(
            consult_calibration_cache_at(path.clone(), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Schema
            ))
        );
        // A non-regular file at the path is refused even as root.
        let dirpath = directory.path().join("calibration-dir");
        std::fs::create_dir(&dirpath).unwrap();
        assert_eq!(
            consult_calibration_cache_at(dirpath, &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Unreadable
            ))
        );
    }

    #[test]
    fn calibration_cache_store_gates_write_nothing() {
        const CONFIG: u64 = 0x2c;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let key = calibration_key();
        let mut empty = key.clone();
        empty.microcode.clear();
        for (hypervisor, hybrid, candidate) in [
            (true, false, &key),
            (false, true, &key),
            (false, false, &empty),
        ] {
            assert!(!store_calibration_at(
                path.clone(),
                candidate,
                CONFIG,
                hypervisor,
                hybrid,
                3,
                &calibration_sum(),
            ));
            assert!(!path.exists(), "a gated store wrote the cache file");
        }
    }

    #[test]
    fn calibrate_or_reuse_orders_consult_measure_and_store() {
        use std::cell::Cell;
        // Fresh neither consults nor stores.
        let consulted = Cell::new(false);
        let stored = Cell::new(false);
        let text = calibrate_or_reuse(
            CalibrationSource::Fresh,
            || {
                consulted.set(true);
                Ok("reused".into())
            },
            || Ok(("fresh sums".into(), calibration_sum())),
            |_| stored.set(true),
        )
        .unwrap();
        assert!(text.contains("not consulted") && text.contains("fresh sums"));
        assert!(!consulted.get() && !stored.get());
        // Cached hit reuses without measuring.
        let text = calibrate_or_reuse(
            CalibrationSource::Cached,
            || Ok("reused".into()),
            || panic!("measured on a hit"),
            |_| panic!("stored on a hit"),
        )
        .unwrap();
        assert_eq!(text, "reused");
        // Cached miss measures, stores before returning, names the miss.
        let stored = Cell::new(false);
        let text = calibrate_or_reuse(
            CalibrationSource::Cached,
            || Err(CalibrationMiss::Inputs),
            || Ok(("fresh sums".into(), calibration_sum())),
            |_| stored.set(true),
        )
        .unwrap();
        assert!(stored.get());
        assert!(text.contains("calibration cache refused:"));
        // Refused and CounterLost calibrations store nothing.
        for failure in [
            CalibrationFailure::Refused(ProbeRefusal::refused("no")),
            CalibrationFailure::CounterLost(irq_counter::CounterRefusal::Read),
        ] {
            let stored = Cell::new(false);
            let result = calibrate_or_reuse(
                CalibrationSource::Cached,
                || Err(CalibrationMiss::Inputs),
                || Err(failure),
                |_| stored.set(true),
            );
            assert!(result.is_err() && !stored.get());
        }
    }

    #[test]
    fn reused_calibration_label_carries_outside_boot_and_version() {
        let key = calibration_key();
        let text = reused_calibration_text(&key, cached_calibration());
        assert!(
            text.starts_with("reused calibration: counter 200"),
            "{text}"
        );
        assert!(text.contains("outside 0.0%"), "{text}");
        assert!(text.contains("measured on CPU 3 boot boot-a"), "{text}");
        let version_prefix: String = calibration_digest::CALIBRATION_CODE_DIGEST
            .chars()
            .take(12)
            .collect();
        assert!(text.contains(&version_prefix), "{text}");
    }
}
