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

/// Why the host cannot use the v3 profile, as one sentence for the refusal.
pub type ProbeRefusal = String;

/// How the FPU-reload instability refusal begins. `Probe::compare` writes
/// this constant verbatim as that refusal's lead, so admission, which
/// recognizes that deterministic refusal by it (to cache it and to name the
/// host on it), matches the producer's own bytes by construction.
pub const FPU_RELOAD_INSTABILITY: &str = "XINUSE is not stable across a host FPU reload:";

/// How the hypervisor-exit instability refusal begins, written verbatim by
/// [`Probe::compare`] like [`FPU_RELOAD_INSTABILITY`]. Admission neither
/// caches nor names it.
const HYPERVISOR_EXIT_INSTABILITY: &str = "XINUSE is not stable across a hypervisor exit:";

/// The admitted component sets: x87, SSE and AVX are required by v3; the two
/// MPX components and the three AVX-512 components each come together or not
/// at all; PKRU is optional. Any other bit refuses, over all 64 bits.
pub fn check_xcr0(xcr0: u64) -> Result<(), ProbeRefusal> {
    if xcr0 & !COVERED_XCR0 != 0 {
        return Err(format!(
            "XCR0 {xcr0:#x} enables components the XINUSE probe does not cover \
             (it covers {COVERED_XCR0:#x})"
        ));
    }
    if xcr0 & 0b111 != 0b111 {
        return Err(format!(
            "XCR0 {xcr0:#x} does not enable x87, SSE and AVX, which x86-64-v3 needs"
        ));
    }
    let avx512 = xcr0 & AVX512_COMPONENTS;
    if avx512 != 0 && avx512 != AVX512_COMPONENTS {
        return Err(format!(
            "XCR0 {xcr0:#x} enables only some of the AVX-512 components"
        ));
    }
    let mpx = xcr0 & MPX_COMPONENTS;
    if mpx != 0 && mpx != MPX_COMPONENTS {
        return Err(format!(
            "XCR0 {xcr0:#x} enables only some of the MPX components"
        ));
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
        format!("{XCR0_EXTRA_TEST_ENV}={value:?} is not a bit mask (decimal, or 0x-prefixed hex)")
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
/// measures — and a forced refusal is never persisted to the
/// per-host cache or the shared verdict, and never read back as a
/// reused one, so it cannot outlive the process that set it. Unset
/// in every real run; no node, DAG or .bzl sets it.
pub const PROBE_REFUSAL_TEST_ENV: &str = "HERMIT_TEST_XSTATE_PROBE_REFUSAL";

/// The forced refusal for a value of [`PROBE_REFUSAL_TEST_ENV`]:
/// hand copies of the producers' texts. `fpu-reload` is
/// [`Probe::compare`]'s reload form (its lead constant verbatim),
/// `fpu-reload-reused` wraps that same reason in
/// [`reused_refusal`], and `calibration` copies the
/// interrupts-taken calibration sentence. An unrecognized value
/// refuses too, naming the seam.
fn forced_refusal_from(value: Option<&std::ffi::OsStr>) -> Option<ProbeRefusal> {
    let value = value?;
    let fresh = || {
        format!(
            "{FPU_RELOAD_INSTABILITY} XSTATE_BV 0x2fd against 0x2ff, \
             first difference at save-area byte 512 \
             (forced by {PROBE_REFUSAL_TEST_ENV} for tests)"
        )
    };
    Some(match value.to_str() {
        Some("fpu-reload") => fresh(),
        Some("fpu-reload-reused") => reused_refusal(fresh(), 1),
        Some("calibration") => format!(
            "the interrupts-taken counter failed calibration: \
             the counter saw 232 interrupts but the CPU took only 220 in all \
             (forced by {PROBE_REFUSAL_TEST_ENV} for tests)"
        ),
        _ => format!(
            "{PROBE_REFUSAL_TEST_ENV}={value:?} is not fpu-reload, \
             fpu-reload-reused or calibration"
        ),
    })
}

/// The forced refusal when [`PROBE_REFUSAL_TEST_ENV`] is set, else
/// `None`. Callers return it before any cached or shared verdict
/// can stand in for measuring and never publish it, so the seam is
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
        return Err(format!(
            "XCR0 {xcr0:#x} enables PKRU but the kernel has not enabled protection keys \
             (OSPKE is clear)"
        ));
    }
    Ok(component)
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
            return Err(format!(
                "the XSAVE area for XCR0 {xcr0:#x} is {} bytes, outside what the probe holds",
                layout.size
            ));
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
        return Err(format!(
            "getrusage failed: {}",
            std::io::Error::last_os_error()
        ));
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
        .map_err(|e| format!("cannot read /proc/schedstat: {e}"))?;
    let want = format!("cpu{cpu} ");
    let mut text = String::new();
    for line in std::io::BufReader::with_capacity(4096, file).lines() {
        let line = line.map_err(|e| format!("cannot read /proc/schedstat: {e}"))?;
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
        .ok_or("/proc/schedstat has no version line")?;
    if !(15..=17).contains(&version) {
        return Err(format!(
            "/proc/schedstat version {version} is not one whose cpu line the probe reads (15-17)"
        ));
    }
    let want = format!("cpu{cpu}");
    for line in lines {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(want.as_str()) {
            return fields
                .nth(8)
                .and_then(|f| f.parse::<u64>().ok())
                .ok_or_else(|| format!("/proc/schedstat line for {want} has no timeslice count"));
        }
    }
    Err(format!("/proc/schedstat has no line for {want}"))
}

/// What the probe found, bound into a run's manifest and printed on request.
/// Serialized into the host qualification cache.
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
}

impl Default for ProbeOptions {
    fn default() -> Self {
        ProbeOptions {
            repetitions: MIN_REPETITIONS,
            forced_exit: None,
        }
    }
}

/// How long a process that finds another user's probe already running
/// waits for its shared verdict before falling back to queueing for the
/// lock itself. A probe's trials and counter reopens are bounded
/// ([`MAX_ATTEMPTS`], [`MAX_COUNTER_REOPENS`]), and the slowest passing
/// probe measured under donor load took about 12 s, so this is an order
/// of magnitude past a healthy holder.
const SHARED_VERDICT_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

/// The longest one probe may run, wall clock, before it refuses itself.
/// The holder of the per-user probe lock is a process other qualifications
/// wait behind, so a holder wedged by host load must not hold them up
/// without bound: [`Probe::matrix`], its trials and calibration check this
/// between cells, trials and spins and refuse past it. It is an order of
/// magnitude past the slowest passing probe measured under donor load
/// (about 12 s), so a healthy probe never reaches it, and it leaves the
/// per-trial attempt and counter-reopen bounds to judge progress within it.
const PROBE_WALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Refuses once `started` is more than `bound` ago.
fn check_probe_deadline(
    started: std::time::Instant,
    bound: std::time::Duration,
) -> Result<(), ProbeRefusal> {
    if started.elapsed() > bound {
        return Err(format!(
            "the XINUSE probe did not finish within {} seconds, so its result \
             would be inconclusive",
            bound.as_secs()
        ));
    }
    Ok(())
}

/// Whether a report read from the shared verdict file is one this call's
/// probe would produce on this host: the XCR0 and case count for the XCR0
/// this process reads, and the same repetitions, forced-exit choice and
/// certified-pair count the cached-verdict check in
/// `cpu_profile_admission` requires. A report that disagrees is ignored,
/// never a refusal: the caller measures for itself.
fn shared_report_matches(
    report: &ProbeReport,
    xcr0: u64,
    options: ProbeOptions,
    hypervisor: bool,
) -> bool {
    report.xcr0 == xcr0
        && report.cases == expected_case_count(xcr0)
        && report.repetitions == options.repetitions
        && report.forced_exit == options.forced_exit.unwrap_or(hypervisor)
        && report.certified_pairs == report.cells as u64 * u64::from(report.repetitions)
}

/// How long a probe refusal published in the shared verdict is reused
/// instead of measuring again. A refusal can be transient (host load
/// switched the probe's calibration spins out), so it is never kept
/// like a pass; but a caller that spawns Hermit processes in a loop —
/// a chaos search starts one per iteration — must not pay a fresh
/// multi-second refusal in every process while the condition lasts.
/// One minute bounds that to at most one probe attempt per minute per
/// host and binary, and a host that recovers is re-measured within it.
/// The verdict's key (the host key and the probe options) does not
/// include CPU affinity, so a refusal measured by a CPU-confined
/// process — the probe chooses its CPU among the ones that process
/// may run on — can be reused by an unconfined process for at most
/// this minute; that bounded over-refusal is accepted rather than
/// keying coordination by every affinity mask.
const REFUSAL_REUSE: std::time::Duration = std::time::Duration::from_secs(60);

/// One probe outcome as published for other processes of this user on
/// this host: a passing report, or a refusal with the
/// `CLOCK_BOOTTIME` second it was measured, reused only within
/// [`REFUSAL_REUSE`]. The per-host cache in
/// `crate::host_qualification` still stores passes only; this file
/// is coordination between concurrent processes, not a record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SharedVerdict {
    Passed(ProbeReport),
    Refused {
        reason: String,
        at_boottime_secs: u64,
    },
}

/// The current `CLOCK_BOOTTIME` in seconds, or 0 if the clock cannot
/// be read. Zero therefore means "unknown" — a failed clock read, or
/// the first second after boot — and is never treated as a usable
/// stamp ([`refusal_age`]). Boottime, not wall time, so a backward
/// clock step cannot keep a refusal fresh; the host key the verdict
/// is stored under already pins the boot (`HostKey.boot_id`), so
/// boottime stamps are only ever compared within one boot.
fn boottime_now_secs() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a writable timespec and CLOCK_BOOTTIME is a
    // valid clock id.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        return 0;
    }
    u64::try_from(ts.tv_sec).unwrap_or(0)
}

/// The age in seconds of a refusal stamped `at_boottime_secs` when
/// the boottime clock now reads `now`, or `None` when the age is
/// unknown: either value is the unknown stamp 0 (with a persistently
/// unreadable clock both read 0 and an age of 0 would keep the first
/// refusal "fresh" until reboot, breaking the [`REFUSAL_REUSE`]
/// bound), or the stamp is ahead of the reader's clock (a different
/// time namespace has its own `CLOCK_BOOTTIME`). An unknown age
/// measures instead of reusing (fail-closed).
fn refusal_age(at_boottime_secs: u64, now: u64) -> Option<u64> {
    if at_boottime_secs == 0 || now == 0 {
        return None;
    }
    now.checked_sub(at_boottime_secs)
}

/// A refusal measured by another Hermit process and reused within
/// [`REFUSAL_REUSE`], marked as such: the run that presents it did
/// not measure this host itself.
fn reused_refusal(reason: String, age_secs: u64) -> ProbeRefusal {
    format!(
        "{reason} (reused refusal: measured by another Hermit process on this \
         host {age_secs}s ago and reused for up to {}s instead of measuring again)",
        REFUSAL_REUSE.as_secs()
    )
}

/// Whether a qualification may take its calibration from the per-host
/// calibration cache (admission) or must measure it (host-capabilities).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationSource {
    Cached,
    Fresh,
}

/// Runs the qualification on a new thread pinned to an idle, low-numbered CPU.
/// Returns the report, or the reason v3 cannot be offered on this host.
/// The calibration may come from the per-host cache (`CalibrationKey`).
pub fn qualify(options: ProbeOptions) -> Result<ProbeReport, ProbeRefusal> {
    qualify_with_source(options, CalibrationSource::Cached)
}

/// [`qualify`] measuring its calibration fresh: no calibration-cache load
/// or store. The shared-verdict coordination is unchanged.
pub fn qualify_fresh(options: ProbeOptions) -> Result<ProbeReport, ProbeRefusal> {
    qualify_with_source(options, CalibrationSource::Fresh)
}

fn qualify_with_source(
    options: ProbeOptions,
    source: CalibrationSource,
) -> Result<ProbeReport, ProbeRefusal> {
    // The refuse-only test seam, before any shared or cached
    // verdict can stand in for measuring: with it unset nothing
    // here runs.
    if let Some(forced) = forced_probe_refusal() {
        return Err(forced);
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    // The lock serializes probes of every Hermit build of this user
    // (they contend for the same pinned CPU), so its name is per user
    // only. The verdict is one binary's measurement, so its name also
    // carries the binary suffix: two builds no longer overwrite each
    // other's verdict on every run (issue 452). Both live in the
    // coordination directory, which per-test TMPDIR isolation cannot
    // split ([`crate::host_qualification::coordination_dir`]).
    let dir = crate::host_qualification::coordination_dir();
    let lock_path = dir.join(format!("hermit-xinuse-probe-{uid}.lock"));
    let verdict_path = dir.join(format!(
        "hermit-xinuse-probe-{uid}-{}.json",
        crate::host_qualification::binary_suffix()
    ));
    qualify_coordinated(
        options,
        &lock_path,
        &verdict_path,
        SHARED_VERDICT_WAIT,
        move |options| {
            std::thread::Builder::new()
                .name("xinuse-probe".into())
                .spawn(move || Probe::run(options, source))
                .map_err(|e| format!("cannot start the probe thread: {e}"))?
                .join()
                .map_err(|_| "the probe thread panicked".to_owned())?
        },
    )
}

/// [`qualify`] with its coordination paths, wait bound and probe runner
/// named, for tests. Probes pin themselves to the same CPU, so two at once
/// would switch each other out until both refused; they serialize per user
/// on `lock_path`. A waiter does not just queue on that lock: the holder
/// publishes its outcome at `verdict_path` (under the host qualification
/// key, like the per-host cache), and a waiter polls for it and reuses
/// it, so concurrent Hermit processes on one host — donor validations
/// with separate cache directories included — measure the host once
/// instead of one timing out behind the other. A refusal is published
/// too but reused only within [`REFUSAL_REUSE`], so processes started
/// in a loop do not each pay a fresh multi-second refusal while the
/// condition lasts, and no refusal outlives it by more than that bound.
/// Under a hypervisor
/// nothing is shared, for the live-migration reason the per-host cache
/// gives; waiters there queue as before.
fn qualify_coordinated(
    options: ProbeOptions,
    lock_path: &std::path::Path,
    verdict_path: &std::path::Path,
    wait: std::time::Duration,
    run: impl FnOnce(ProbeOptions) -> Result<ProbeReport, ProbeRefusal>,
) -> Result<ProbeReport, ProbeRefusal> {
    if !(MIN_REPETITIONS..=MAX_REPETITIONS).contains(&options.repetitions) {
        return Err(format!(
            "the probe needs {MIN_REPETITIONS} to {MAX_REPETITIONS} repetitions, not {}",
            options.repetitions
        ));
    }
    // The refuse-only test seam, before any cached or shared verdict can
    // stand in for measuring: with it unset nothing here runs.
    if std::env::var_os(XCR0_EXTRA_TEST_ENV).is_some() {
        // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        check_forced_extra_bits(xcr0)?;
    }
    let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
    if hypervisor {
        let _serialized = ProbeLock::acquire(lock_path)?;
        return run(options);
    }
    let host = crate::host_qualification::HostKey::current();
    let inputs = format!("options={options:?}");
    // The shared verdict as this call may use it: a passing report this
    // host's probe would produce, or a refusal still within
    // REFUSAL_REUSE. A mismatched pass and a stale refusal are both
    // ignored, never a refusal: the caller measures for itself.
    let shared = |path: &std::path::Path| -> Option<Result<ProbeReport, ProbeRefusal>> {
        // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        match crate::host_qualification::load::<SharedVerdict>(path, &host, &inputs)? {
            SharedVerdict::Passed(report) => {
                shared_report_matches(&report, xcr0, options, hypervisor).then_some(Ok(report))
            }
            SharedVerdict::Refused {
                reason,
                at_boottime_secs,
            } => refusal_age(at_boottime_secs, boottime_now_secs())
                .filter(|age| *age < REFUSAL_REUSE.as_secs())
                .map(|age| Err(reused_refusal(reason, age))),
        }
    };
    let publish = |verdict: &SharedVerdict| {
        crate::host_qualification::store(verdict_path, &host, &inputs, verdict);
    };
    // Measure once (the caller holds the probe lock) and publish the
    // outcome, pass or refusal, for the processes waiting on it.
    fn measure<F: FnOnce(ProbeOptions) -> Result<ProbeReport, ProbeRefusal>>(
        run: F,
        options: ProbeOptions,
        publish: &impl Fn(&SharedVerdict),
    ) -> Result<ProbeReport, ProbeRefusal> {
        match run(options) {
            Ok(report) => {
                publish(&SharedVerdict::Passed(report.clone()));
                Ok(report)
            }
            Err(reason) => {
                publish(&SharedVerdict::Refused {
                    reason: reason.clone(),
                    at_boottime_secs: boottime_now_secs(),
                });
                Err(reason)
            }
        }
    }
    if let Some(outcome) = shared(verdict_path) {
        return outcome;
    }
    if let Some(_serialized) = ProbeLock::try_acquire(lock_path)? {
        if let Some(outcome) = shared(verdict_path) {
            return outcome;
        }
        return measure(run, options, &publish);
    }
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(outcome) = shared(verdict_path) {
            return outcome;
        }
        if let Some(_serialized) = ProbeLock::try_acquire(lock_path)? {
            if let Some(outcome) = shared(verdict_path) {
                return outcome;
            }
            return measure(run, options, &publish);
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // No verdict within the bound and the holder is still running (a dead
    // holder's lock is free, and the loop above takes it): queue for the
    // lock as before rather than refuse a host that may well qualify.
    let _serialized = ProbeLock::acquire(lock_path)?;
    if let Some(outcome) = shared(verdict_path) {
        return outcome;
    }
    measure(run, options, &publish)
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
            .map_err(|e| format!("cannot open the probe lock {}: {e}", path.display()))?;
        let is_file = file
            .metadata()
            .map_err(|e| format!("cannot stat the probe lock {}: {e}", path.display()))?
            .is_file();
        if !is_file {
            return Err(format!(
                "the probe lock {} is not a regular file",
                path.display()
            ));
        }
        Ok(file)
    }

    fn acquire(path: &std::path::Path) -> Result<Self, ProbeRefusal> {
        use std::os::fd::AsRawFd;
        let file = Self::open(path)?;
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "cannot lock {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(ProbeLock { _file: file })
    }

    /// The lock if no probe holds it, `None` if one does. An open or lock
    /// failure other than contention is the refusal
    /// [`ProbeLock::acquire`] reports.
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
        Err(format!("cannot lock {}: {error}", path.display()))
    }
}

fn pin_to(cpu: usize) -> Result<(), ProbeRefusal> {
    // SAFETY: cpu_set_t is plain data; CPU_SET writes within it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) != 0 {
            return Err(format!(
                "cannot pin the probe to CPU {cpu}: {}",
                std::io::Error::last_os_error()
            ));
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
fn probe_cpu() -> Result<usize, ProbeRefusal> {
    let allowed = allowed_cpus()?;
    let read = || {
        std::fs::read_to_string("/proc/stat").map_err(|e| format!("cannot read /proc/stat: {e}"))
    };
    let before = read()?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    let after = read()?;
    choose_probe_cpu(&allowed, &before, &after)
        .ok_or_else(|| "the probe may run on no CPU".to_owned())
}

/// The fraction of the sampled interval a CPU must have been idle for
/// [`probe_cpu`] to prefer it by number rather than by idleness.
const IDLE_ENOUGH: f64 = 0.95;

/// [`probe_cpu`]'s choice among `allowed`, from two /proc/stat texts.
fn choose_probe_cpu(allowed: &[usize], before: &str, after: &str) -> Option<usize> {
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
            return Err(format!(
                "cannot read the probe's CPU affinity: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok((0..libc::CPU_SETSIZE as usize)
            .filter(|cpu| libc::CPU_ISSET(*cpu, &set))
            .collect())
    }
}

fn current_cpu() -> Result<usize, ProbeRefusal> {
    // SAFETY: sched_getcpu has no preconditions.
    let cpu = unsafe { libc::sched_getcpu() };
    usize::try_from(cpu).map_err(|_| "sched_getcpu failed".to_owned())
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
        .map_err(|_| "the peer thread panicked".to_owned())?;
    Err(match ended {
        Err(why) => format!("the peer thread did not start: {why}"),
        Ok(status) => format!("the peer thread ended at once: {status}"),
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
}

impl Probe {
    fn run(options: ProbeOptions, source: CalibrationSource) -> Result<ProbeReport, ProbeRefusal> {
        let probe_started = std::time::Instant::now();
        let cpu = probe_cpu()?;
        pin_to(cpu)?;
        let layout = Layout::host()?;
        check_forced_extra_bits(layout.xcr0)?;
        let mpx = layout.xcr0 & MPX_COMPONENTS == MPX_COMPONENTS;
        if mpx && mpx_offsets(&layout).is_none() {
            return Err(format!(
                "XCR0 {:#x} enables MPX but CPUID leaf 0xD leaves no room for \
                 BNDREGS and BNDCSR in the probe's save area",
                layout.xcr0
            ));
        }
        let pkru = pkru_usable(layout.xcr0, native_ospke())?;
        let cases = case_list(layout.xcr0)?;
        if cases.len() != expected_case_count(layout.xcr0) {
            return Err(format!(
                "the probe built {} cases for XCR0 {:#x}, expected {}",
                cases.len(),
                layout.xcr0,
                expected_case_count(layout.xcr0)
            ));
        }
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let (counter, calibration) = open_calibrated_counter(
            cpu,
            0,
            probe_started,
            PROBE_WALL_DEADLINE,
            source,
            hypervisor,
        )?;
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
            return Err(format!(
                "v3 is not qualified under this hypervisor: CPUID does not exit \
                 (fastest of 1001 took {cpuid_min} cycles, under the {reload_bound}-cycle \
                 cost of a kernel round trip plus a full save and restore)"
            ));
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
            return Err(format!(
                "cannot create the handshake pipes: {}",
                std::io::Error::last_os_error()
            ));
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
            deadline: PROBE_WALL_DEADLINE,
            source,
            hypervisor,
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
            .map_err(|e| format!("cannot start the peer thread: {e}"))?;
        let handle = await_peer_start(&tid_slot, handle)?;
        let result = f(self);
        let exit = [asm::PEER_EXIT];
        // SAFETY: writes one byte from a live buffer to our pipe.
        let wrote = unsafe { libc::write(self.to_peer[1], exit.as_ptr().cast(), 1) };
        let joined = handle
            .join()
            .map_err(|_| "the peer thread panicked".to_owned())?;
        let status = joined?;
        result?;
        if wrote != 1 {
            return Err("could not stop the peer thread".into());
        }
        match ArmStatus::from_raw(status) {
            Some(ArmStatus::Ok) => {}
            other => return Err(format!("the peer thread failed: {other:?}")),
        }
        if self.peer.wrong_cpu != 0 {
            return Err(format!(
                "the peer ran off CPU {cpu} in {} of {} rounds",
                self.peer.wrong_cpu, self.peer.rounds
            ));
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
            return Err(format!(
                "the probe certified {} pairs, expected {expected}",
                self.report.certified_pairs
            ));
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
                .map_err(|e| format!("{e} ({})", where_()))?;
            self.check_reached(case, &where_)?;
            self.trial(case, Mode::Reload, peer, mxcsr, 1)
                .map_err(|e| format!("{e} ({})", where_()))?;
            self.compare(0, 1, FPU_RELOAD_INSTABILITY, &where_)?;
            if self.forced_exit {
                self.trial(case, Mode::ForcedExit, peer, mxcsr, 2)
                    .map_err(|e| format!("{e} ({})", where_()))?;
                self.compare(0, 2, HYPERVISOR_EXIT_INSTABILITY, &where_)?;
            }
            if repetition == 0 {
                self.first.0[..size + 4].copy_from_slice(&self.save[0].0[..size + 4]);
            } else if self.first.0[..size + 4] != self.save[0].0[..size + 4] {
                return Err(format!(
                    "XINUSE is not stable across repetitions: the reference image changed \
                     at repetition {repetition} ({})",
                    where_()
                ));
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
                return Err(format!("the probe thread ran off CPU {}", self.cpu));
            }
            match ArmStatus::from_raw(status) {
                Some(ArmStatus::Ok) => {}
                other => return Err(format!("a probe arm failed: {other:?}")),
            }
            // A sigreturn trial must actually take its signal; a peer round
            // that sends one must too.
            if case.kind == Kind::Sigreturn
                && PROBE_SIGNALS.load(Ordering::SeqCst) != probe_signals + 1
            {
                return Err("the sigreturn case's signal was not delivered".into());
            }
            if mode == Mode::Reload
                && peer == PeerState::DirtyPkruSigreturn
                && PEER_SIGNALS.load(Ordering::SeqCst) != peer_signals + 1
            {
                return Err("the peer's sigreturn signal was not delivered".into());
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
        Err(format!(
            "no {mode:?} trial was certified in {MAX_ATTEMPTS} attempts; the result is inconclusive"
        ))
    }

    /// Replaces a counter that failed a read (another PMU user kept it off the
    /// PMU, so its coverage is broken for good) with a newly opened and
    /// calibrated one. The trial in progress is discarded. Refuses after
    /// [`MAX_COUNTER_REOPENS`].
    fn reopen_counter(&mut self, why: irq_counter::CounterRefusal) -> Result<(), ProbeRefusal> {
        self.report.counter_reopens += 1;
        if self.report.counter_reopens > MAX_COUNTER_REOPENS {
            return Err(format!(
                "{why}, and it stayed unreliable after {MAX_COUNTER_REOPENS} reopenings"
            ));
        }
        let (counter, calibration) = open_calibrated_counter(
            self.cpu,
            self.report.counter_reopens,
            self.started,
            self.deadline,
            self.source,
            self.hypervisor,
        )?;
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
                return Err(format!(
                    "the probe case did not bring component {component} to its initial state ({})",
                    where_()
                ));
            }
            if case.live & bit != 0 && self.layout.is_initial(image, pkru, component) {
                return Err(format!(
                    "the probe case left component {component} initial where it should be live ({})",
                    where_()
                ));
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
        Err(format!(
            "{lead} XSTATE_BV {:#x} against {:#x}, first difference at save-area byte {offset} ({})",
            header(reference),
            header(other),
            where_()
        ))
    }
}

fn install_signal_counter() -> Result<(), ProbeRefusal> {
    // SAFETY: the handler only calls gettid and updates atomics.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = count_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(SIGUSR1, &action, std::ptr::null_mut()) != 0 {
            return Err(format!(
                "cannot install the probe's SIGUSR1 handler: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, SIGUSR1);
        if libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err("cannot unblock SIGUSR1 for the probe".into());
        }
    }
    Ok(())
}

/// How many times a counter that lost PMU coverage may be replaced.
const MAX_COUNTER_REOPENS: u32 = 5;

/// Opens the interrupt counter and calibrates it. A counter that fails a read
/// during calibration is replaced, up to [`MAX_COUNTER_REOPENS`] times in all.
fn open_calibrated_counter(
    cpu: usize,
    reopens: u32,
    started: std::time::Instant,
    bound: std::time::Duration,
    source: CalibrationSource,
    hypervisor: bool,
) -> Result<(IrqCounter, String), ProbeRefusal> {
    let mut reopens = reopens;
    loop {
        check_probe_deadline(started, bound)?;
        let counter = IrqCounter::open(CpuModel::host()).map_err(|e| e.to_string())?;
        match calibrate_or_reuse(
            source,
            || consult_calibration_cache(hypervisor),
            || calibrate(&counter, cpu, started, bound),
            |sums| store_calibration(cpu, hypervisor, sums),
        ) {
            Ok(text) => return Ok((counter, text)),
            Err(CalibrationFailure::CounterLost(why)) if reopens < MAX_COUNTER_REOPENS => {
                reopens += 1;
                tracing::debug!("xinuse probe: reopening the interrupt counter: {why}");
            }
            Err(CalibrationFailure::CounterLost(why)) => {
                return Err(format!(
                    "{why}, and it stayed unreliable after {MAX_COUNTER_REOPENS} reopenings"
                ));
            }
            Err(CalibrationFailure::Refused(why)) => return Err(why),
        }
    }
}

#[derive(Debug)]
enum CalibrationFailure {
    /// The counter lost PMU coverage; a new one may do better.
    CounterLost(irq_counter::CounterRefusal),
    Refused(ProbeRefusal),
}

/// Condition C11's binding calibration: over spins with no context switch or
/// fault, summed, the counter sees at least this CPU's local-timer interrupts
/// and no more than all of them.
///
/// On a busy machine a long spin is often preempted, by per-CPU kernel work if
/// nothing else, and a preempted spin says nothing. So each spin is short,
/// [`CALIBRATION_SPIN`] at first, and starts after a short sleep, which lets
/// pending work on the CPU run first. The clean spins' counts are summed until
/// they hold [`irq_counter::MIN_CALIBRATION_TICKS`] local-timer interrupts, and
/// the verdict judges the sums, so its absolute slack is as tight a share as
/// one long spin's was. Up to [`CALIBRATION_ATTEMPTS`] spins are tried. A clean
/// spin that saw fewer than [`SHORT_SPIN_TICKS`] interrupts (a host with a
/// lower timer frequency) makes the next spins twice as long, up to
/// [`CALIBRATION_SPIN_MAX`]; a tickless CPU never reaches the floor and is
/// refused.
fn calibrate(
    counter: &IrqCounter,
    cpu: usize,
    started: std::time::Instant,
    bound: std::time::Duration,
) -> Result<(String, CalibrationSum), CalibrationFailure> {
    let refused = |e: irq_counter::CounterRefusal| CalibrationFailure::Refused(e.to_string());
    let lost = CalibrationFailure::CounterLost;
    let mut spin = CALIBRATION_SPIN;
    let mut lost_spins = Switches::default();
    let (mut switched, mut slow_reads, mut clean) = (0, 0, 0);
    let mut sum = CalibrationSum::default();
    for _attempt in 0..CALIBRATION_ATTEMPTS {
        check_probe_deadline(started, bound).map_err(CalibrationFailure::Refused)?;
        std::thread::sleep(CALIBRATION_PAUSE);
        // SAFETY: RDTSC is available on every x86_64 processor.
        let tsc = || unsafe { std::arch::x86_64::_rdtsc() };
        let measured_from = tsc();
        let before = irq_counter::snapshot_proc_interrupts().map_err(refused)?;
        let switches = Switches::now().map_err(CalibrationFailure::Refused)?;
        let start_count = counter.read().map_err(lost)?;
        let start = tsc();
        let spin_start = std::time::Instant::now();
        while spin_start.elapsed() < spin {
            std::hint::spin_loop();
        }
        let end_count = counter.read().map_err(lost)?;
        let end = tsc();
        let switches_after = Switches::now().map_err(CalibrationFailure::Refused)?;
        let after = irq_counter::snapshot_proc_interrupts().map_err(refused)?;
        let measured_to = tsc();
        let outside = 1.0 - (end - start) as f64 / (measured_to - measured_from) as f64;
        // A spin that was switched out or faulted says nothing, and one whose
        // surrounding reads took over 30% of the interval binds loosely.
        if switches_after != switches {
            switched += 1;
            lost_spins.add(&switches_after.since(&switches));
            continue;
        }
        if outside > 0.3 {
            slow_reads += 1;
            continue;
        }
        let before = irq_counter::interrupts_of(&before, cpu).map_err(refused)?;
        let after = irq_counter::interrupts_of(&after, cpu).map_err(refused)?;
        let kernel = irq_counter::CpuInterrupts {
            local_timer: after.local_timer - before.local_timer,
            total: after.total - before.total,
        };
        clean += 1;
        sum.add(end_count - start_count, kernel, outside);
        if kernel.local_timer < SHORT_SPIN_TICKS {
            spin = (spin * 2).min(CALIBRATION_SPIN_MAX);
        }
        if sum.kernel.local_timer < irq_counter::MIN_CALIBRATION_TICKS {
            continue;
        }
        let outside = sum.outside();
        irq_counter::calibration_verdict(sum.counter, sum.kernel, outside).map_err(|why| {
            CalibrationFailure::Refused(irq_counter::CounterRefusal::Calibration(why).to_string())
        })?;
        return Ok((
            format!(
                "counter {}, local timer {}, CPU total {} over {clean} clean spins \
                 ({:.1}% of the interval outside the counter)",
                sum.counter,
                sum.kernel.local_timer,
                sum.kernel.total,
                outside * 100.0
            ),
            sum,
        ));
    }
    Err(CalibrationFailure::Refused(format!(
        "the interrupt-counter calibration on CPU {cpu} did not finish in \
         {CALIBRATION_ATTEMPTS} spins: {clean} clean spins saw {} local-timer interrupts \
         (need {}), {switched} were switched out or faulted ({} involuntary and {} \
         voluntary context switches and {} page faults in all), and {slow_reads} spent \
         over 30% of their interval reading /proc/interrupts",
        sum.kernel.local_timer,
        irq_counter::MIN_CALIBRATION_TICKS,
        lost_spins.involuntary,
        lost_spins.voluntary,
        lost_spins.faults
    )))
}

/// The clean calibration spins' counts, summed.
#[derive(Clone, Copy, Debug, Default)]
struct CalibrationSum {
    counter: u64,
    kernel: irq_counter::CpuInterrupts,
    /// The kernel's interrupts during the reads around each spin, estimated
    /// as that spin's total times its share of time outside the counter.
    outside_interrupts: f64,
}

impl CalibrationSum {
    fn add(&mut self, counter: u64, kernel: irq_counter::CpuInterrupts, outside: f64) {
        self.counter += counter;
        self.kernel.local_timer += kernel.local_timer;
        self.kernel.total += kernel.total;
        self.outside_interrupts += kernel.total as f64 * outside;
    }

    /// The share of the summed interval the counter did not cover, weighted by
    /// each spin's interrupts, for [`irq_counter::calibration_verdict`].
    fn outside(&self) -> f64 {
        if self.kernel.total == 0 {
            0.0
        } else {
            self.outside_interrupts / self.kernel.total as f64
        }
    }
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
/// binding is true, so they are not fields.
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
    local_timer: u64,
    total: u64,
    outside_interrupts: f64,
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
    NoCacheDir,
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
            CalibrationMiss::NoCacheDir => write!(f, "no cache directory on this host"),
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
    let outside = if cached.total == 0 {
        0.0
    } else {
        cached.outside_interrupts / cached.total as f64 * 100.0
    };
    let boot: String = key.boot_id.chars().take(8).collect();
    let version: String = key.code_version.chars().take(12).collect();
    format!(
        "reused calibration: counter {}, local timer {}, CPU total {}, \
         outside {outside:.1}% measured on CPU {} boot {boot} probe {version}",
        cached.counter, cached.local_timer, cached.total, cached.cpu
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
    path: Option<std::path::PathBuf>,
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
    let path = path.ok_or(CalibrationMiss::NoCacheDir)?;
    let (stored, inputs, cached) =
        crate::host_qualification::load_entry::<CalibrationKey, CachedCalibration>(&path)
            .map_err(CalibrationMiss::Load)?;
    if let Some(field) = key.mismatch(&stored) {
        return Err(CalibrationMiss::KeyField(field));
    }
    if inputs != calibration_inputs(config) {
        return Err(CalibrationMiss::Inputs);
    }
    let kernel = irq_counter::CpuInterrupts {
        local_timer: cached.local_timer,
        total: cached.total,
    };
    let outside = if cached.total == 0 {
        0.0
    } else {
        cached.outside_interrupts / cached.total as f64
    };
    irq_counter::calibration_verdict(cached.counter, kernel, outside)
        .map_err(CalibrationMiss::VerdictRefused)?;
    Ok(cached)
}

/// Stores a passed calibration's sums for the production key and config.
fn store_calibration(cpu: usize, hypervisor: bool, sums: &CalibrationSum) {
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
    path: Option<std::path::PathBuf>,
    key: &CalibrationKey,
    config: u64,
    hypervisor: bool,
    hybrid: bool,
    cpu: usize,
    sums: &CalibrationSum,
) -> bool {
    if hypervisor || hybrid || key.empty_field().is_some() {
        return false;
    }
    let Some(path) = path else {
        return false;
    };
    let cached = CachedCalibration {
        counter: sums.counter,
        local_timer: sums.kernel.local_timer,
        total: sums.kernel.total,
        outside_interrupts: sums.outside_interrupts,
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
    measure: impl FnOnce() -> Result<(String, CalibrationSum), CalibrationFailure>,
    store: impl FnOnce(&CalibrationSum),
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

/// How long a calibration spin lasts at first: about 70 local-timer
/// interrupts at 1000 Hz.
const CALIBRATION_SPIN: std::time::Duration = std::time::Duration::from_millis(70);
/// The longest a calibration spin may grow to on a host with a lower timer
/// frequency: 56 interrupts at 100 Hz.
const CALIBRATION_SPIN_MAX: std::time::Duration = std::time::Duration::from_millis(560);
/// A clean spin with fewer local-timer interrupts than this doubles the next
/// spins' length.
const SHORT_SPIN_TICKS: u64 = 30;
/// How many calibration spins are tried. At 1000 Hz three clean spins reach the
/// floor.
const CALIBRATION_ATTEMPTS: usize = 100;
/// The sleep before each calibration spin.
const CALIBRATION_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

/// This thread's context switches and page faults, from getrusage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
            return Err(format!(
                "getrusage failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: getrusage succeeded and initialized it.
        let u = unsafe { usage.assume_init() };
        Ok(Self {
            voluntary: u.ru_nvcsw,
            involuntary: u.ru_nivcsw,
            faults: u.ru_minflt + u.ru_majflt,
        })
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
        assert!(fresh.starts_with(FPU_RELOAD_INSTABILITY), "{fresh}");
        let reused = forced_refusal_from(Some(OsStr::new("fpu-reload-reused")))
            .expect("fpu-reload-reused refuses");
        assert!(reused.starts_with(&fresh), "{reused}");
        assert!(reused.contains("(reused refusal:"), "{reused}");
        let calibration =
            forced_refusal_from(Some(OsStr::new("calibration"))).expect("calibration refuses");
        assert!(
            calibration.starts_with("the interrupts-taken counter failed calibration:"),
            "{calibration}"
        );
        for refusal in [&fresh, &reused, &calibration] {
            assert!(refusal.contains(PROBE_REFUSAL_TEST_ENV), "{refusal}");
        }
        for bad in ["", "pass", "admit", "none", "FPU-RELOAD"] {
            let refusal =
                forced_refusal_from(Some(OsStr::new(bad))).expect("every set value refuses");
            assert!(refusal.contains(PROBE_REFUSAL_TEST_ENV), "{refusal}");
        }
    }

    fn coordinated_paths(
        name: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "hermit-probe-lock-test-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        (
            directory.join("probe.lock"),
            directory.join("probe.json"),
            directory,
        )
    }

    fn fake_report(cpu: usize) -> ProbeReport {
        // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
        let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
        ProbeReport {
            cpu,
            xcr0,
            cases: expected_case_count(xcr0),
            cells: 0,
            repetitions: MIN_REPETITIONS,
            certified_pairs: 0,
            forced_exit: false,
            reload_bound: 0,
            cpuid_min_cycles: 0,
            calibration: "test".into(),
            retried_references: 0,
            retried_reloads: 0,
            retried_exits: 0,
            counter_reopens: 0,
        }
    }

    /// A qualification that finds another process's probe already running
    /// succeeds with that probe's published verdict instead of queueing
    /// behind it until its caller gives up (dh-jqhfx): the synthetic
    /// holder below still holds the lock when the waiter returns, and the
    /// waiter's own probe never runs. Under a hypervisor nothing is
    /// shared, so the waiter there queues and measures for itself; the
    /// assertions cover whichever host this is.
    #[test]
    fn a_concurrent_qualification_reuses_the_first_probers_verdict() {
        use std::sync::atomic::AtomicBool;
        let (lock_path, verdict_path, directory) = coordinated_paths("reuse");
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let holder_verdict = verdict_path.clone();
        let holder_lock = lock_path.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = ProbeLock::acquire(&holder_lock).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
            let host = crate::host_qualification::HostKey::current();
            crate::host_qualification::store(
                &holder_verdict,
                &host,
                &format!("options={:?}", ProbeOptions::default()),
                &SharedVerdict::Passed(fake_report(98765)),
            );
            std::thread::sleep(std::time::Duration::from_secs(2));
        });
        held_rx.recv().unwrap();
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let waiter_ran = ran.clone();
        let started = std::time::Instant::now();
        let report = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            move |_| {
                waiter_ran.store(true, Ordering::SeqCst);
                Ok(fake_report(12345))
            },
        )
        .unwrap();
        if hypervisor {
            assert_eq!(report.cpu, 12345, "under a hypervisor nothing is shared");
            assert!(ran.load(Ordering::SeqCst));
        } else {
            assert_eq!(report.cpu, 98765, "the waiter reuses the holder's verdict");
            assert!(!ran.load(Ordering::SeqCst), "the waiter's probe never ran");
            assert!(
                ProbeLock::try_acquire(&lock_path).unwrap().is_none(),
                "the waiter returned while the holder still holds the lock"
            );
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
        }
        holder.join().unwrap();
        std::fs::remove_dir_all(&directory).ok();
    }

    /// The other concurrent outcome: the holder finishes without a
    /// publishable verdict, so the waiter takes the lock, measures for
    /// itself, and publishes for the next waiter.
    #[test]
    fn a_concurrent_qualification_measures_after_a_verdictless_holder() {
        use std::sync::atomic::AtomicBool;
        let (lock_path, verdict_path, directory) = coordinated_paths("measure");
        let holder_lock = lock_path.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = ProbeLock::acquire(&holder_lock).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(250));
        });
        held_rx.recv().unwrap();
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let waiter_ran = ran.clone();
        let report = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            move |_| {
                waiter_ran.store(true, Ordering::SeqCst);
                Ok(fake_report(12345))
            },
        )
        .unwrap();
        assert_eq!(report.cpu, 12345);
        assert!(ran.load(Ordering::SeqCst), "the waiter measured for itself");
        holder.join().unwrap();
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        if !hypervisor {
            let published: Option<SharedVerdict> = crate::host_qualification::load(
                &verdict_path,
                &crate::host_qualification::HostKey::current(),
                &format!("options={:?}", ProbeOptions::default()),
            );
            assert_eq!(published, Some(SharedVerdict::Passed(fake_report(12345))));
        }
        std::fs::remove_dir_all(&directory).ok();
    }

    /// A shared verdict that is not one this host's probe would produce
    /// (here its XCR0 disagrees with the XCR0 this process reads) is
    /// ignored: the waiter measures for itself instead of reusing it.
    #[test]
    fn a_mismatched_shared_verdict_is_ignored() {
        use std::sync::atomic::AtomicBool;
        let (lock_path, verdict_path, directory) = coordinated_paths("mismatch");
        let mut mismatched = fake_report(98765);
        mismatched.xcr0 ^= 1 << PKRU_COMPONENT;
        crate::host_qualification::store(
            &verdict_path,
            &crate::host_qualification::HostKey::current(),
            &format!("options={:?}", ProbeOptions::default()),
            &SharedVerdict::Passed(mismatched),
        );
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let waiter_ran = ran.clone();
        let report = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            move |_| {
                waiter_ran.store(true, Ordering::SeqCst);
                Ok(fake_report(12345))
            },
        )
        .unwrap();
        assert_eq!(report.cpu, 12345, "the mismatched verdict was not reused");
        assert!(ran.load(Ordering::SeqCst), "the waiter measured for itself");
        std::fs::remove_dir_all(&directory).ok();
    }

    /// A fresh shared refusal is the waiter's outcome without its probe
    /// running, so a loop of Hermit processes pays one refusal per
    /// REFUSAL_REUSE instead of one per process. Under a hypervisor
    /// nothing is shared and the waiter measures.
    #[test]
    fn a_fresh_shared_refusal_is_reused_without_measuring() {
        use std::sync::atomic::AtomicBool;
        let (lock_path, verdict_path, directory) = coordinated_paths("refused");
        crate::host_qualification::store(
            &verdict_path,
            &crate::host_qualification::HostKey::current(),
            &format!("options={:?}", ProbeOptions::default()),
            &SharedVerdict::Refused {
                reason: "synthetic refusal".into(),
                at_boottime_secs: boottime_now_secs(),
            },
        );
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let waiter_ran = ran.clone();
        let outcome = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            move |_| {
                waiter_ran.store(true, Ordering::SeqCst);
                Ok(fake_report(12345))
            },
        );
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        if hypervisor {
            assert_eq!(outcome.unwrap().cpu, 12345);
            assert!(ran.load(Ordering::SeqCst));
        } else {
            let refusal = outcome.unwrap_err();
            assert!(
                refusal.starts_with("synthetic refusal (reused refusal:"),
                "a reused refusal is marked as measured elsewhere: {refusal}"
            );
            assert!(!ran.load(Ordering::SeqCst), "the waiter's probe never ran");
        }
        std::fs::remove_dir_all(&directory).ok();
    }

    /// A refusal older than REFUSAL_REUSE is stale: the waiter measures
    /// for itself (and here passes), because a transient refusal must
    /// not keep x86-64-v3 off a host that has recovered.
    #[test]
    fn a_stale_shared_refusal_is_ignored() {
        use std::sync::atomic::AtomicBool;
        let (lock_path, verdict_path, directory) = coordinated_paths("stale-refusal");
        crate::host_qualification::store(
            &verdict_path,
            &crate::host_qualification::HostKey::current(),
            &format!("options={:?}", ProbeOptions::default()),
            &SharedVerdict::Refused {
                reason: "synthetic old refusal".into(),
                at_boottime_secs: boottime_now_secs().saturating_sub(REFUSAL_REUSE.as_secs() + 60),
            },
        );
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let waiter_ran = ran.clone();
        let report = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            move |_| {
                waiter_ran.store(true, Ordering::SeqCst);
                Ok(fake_report(12345))
            },
        )
        .unwrap();
        assert_eq!(report.cpu, 12345, "the stale refusal was not reused");
        assert!(ran.load(Ordering::SeqCst), "the waiter measured for itself");
        std::fs::remove_dir_all(&directory).ok();
    }

    /// A holder whose probe refuses publishes that refusal, stamped
    /// now, so the next process reuses it instead of measuring again.
    #[test]
    fn a_refusing_holder_publishes_its_refusal() {
        let (lock_path, verdict_path, directory) = coordinated_paths("publish-refusal");
        let outcome = qualify_coordinated(
            ProbeOptions::default(),
            &lock_path,
            &verdict_path,
            std::time::Duration::from_secs(30),
            |_| Err("synthetic refusal".to_owned()),
        );
        assert_eq!(outcome.unwrap_err(), "synthetic refusal");
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        if !hypervisor {
            let published: Option<SharedVerdict> = crate::host_qualification::load(
                &verdict_path,
                &crate::host_qualification::HostKey::current(),
                &format!("options={:?}", ProbeOptions::default()),
            );
            match published {
                Some(SharedVerdict::Refused {
                    reason,
                    at_boottime_secs,
                }) => {
                    assert_eq!(reason, "synthetic refusal");
                    assert!(
                        boottime_now_secs().saturating_sub(at_boottime_secs)
                            < REFUSAL_REUSE.as_secs(),
                        "the published refusal is stamped fresh"
                    );
                }
                other => panic!("expected a published refusal, got {other:?}"),
            }
        }
        std::fs::remove_dir_all(&directory).ok();
    }

    /// A zero boottime stamp or reading, and a stamp ahead of the
    /// reader's clock, have no age: with a persistently unreadable
    /// clock a saturating subtraction would reuse the first refusal
    /// until reboot, and a stamp from another time namespace must
    /// not read as fresh either. Known in-range stamps age.
    #[test]
    fn a_zero_boottime_stamp_or_reading_has_no_age() {
        assert_eq!(refusal_age(0, 0), None);
        assert_eq!(refusal_age(0, 5000), None);
        assert_eq!(refusal_age(5000, 0), None);
        assert_eq!(refusal_age(5030, 5000), None, "a future stamp is stale");
        assert_eq!(refusal_age(5000, 5030), Some(30));
        assert_eq!(refusal_age(5000, 5000), Some(0));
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
        assert!(refusal.contains("did not finish"), "{refusal}");
    }

    /// At its predictable shared-directory path the probe lock follows
    /// neither a planted link nor a planted FIFO: both refuse promptly
    /// instead of locking whatever they name or blocking on the FIFO.
    #[test]
    fn the_probe_lock_refuses_a_link_or_fifo_instead_of_a_regular_file() {
        use std::os::unix::ffi::OsStrExt;
        let (lock_path, _verdict_path, directory) = coordinated_paths("hardened");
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
        assert!(pkru_usable(0x2e7, false).unwrap_err().contains("OSPKE"));
        assert!(pkru_usable(0x207, false).is_err());
    }

    /// Clean spins sum their counts, and the outside share is weighted by each
    /// spin's interrupts, not averaged per spin.
    #[test]
    fn calibration_spins_are_summed_with_interrupt_weighted_outside_time() {
        let mut sum = CalibrationSum::default();
        assert_eq!(sum.outside(), 0.0);
        let kernel = |local_timer, total| irq_counter::CpuInterrupts { local_timer, total };
        sum.add(60, kernel(64, 70), 0.1);
        sum.add(130, kernel(132, 140), 0.0);
        assert_eq!(sum.counter, 190);
        assert_eq!(sum.kernel.local_timer, 196);
        assert_eq!(sum.kernel.total, 210);
        // 7 of 210 interrupts fell outside: 1/30, where a per-spin mean would
        // give 1/20.
        assert!(
            (sum.outside() - 7.0 / 210.0).abs() < 1e-12,
            "{}",
            sum.outside()
        );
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
            Err("cannot pin the probe to CPU 7: Invalid argument".into())
        });
        let refusal = await_peer_start(&tid, handle).unwrap_err();
        assert!(refusal.contains("did not start"), "{refusal}");
        assert!(refusal.contains("cannot pin"), "{refusal}");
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
        assert_eq!(choose_probe_cpu(&[1, 2, 40, 41], &before, &after), Some(40));
        // Every CPU at least partly busy: the idlest, the lower on a tie.
        let after = proc_stat(&[(1, 10, 0), (2, 5, 5), (40, 2, 8), (41, 2, 8)]);
        assert_eq!(choose_probe_cpu(&[1, 2, 40, 41], &before, &after), Some(40));
        // Only allowed CPUs are considered.
        assert_eq!(choose_probe_cpu(&[1, 2], &before, &after), Some(2));
        assert_eq!(choose_probe_cpu(&[], &before, &after), None);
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
            assert!(refusal.contains(XCR0_EXTRA_TEST_ENV), "{bad:?}: {refusal}");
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

    fn calibration_sum() -> CalibrationSum {
        CalibrationSum {
            counter: 200,
            kernel: irq_counter::CpuInterrupts {
                local_timer: 200,
                total: 210,
            },
            outside_interrupts: 0.0,
        }
    }

    fn cached_calibration() -> CachedCalibration {
        CachedCalibration {
            counter: 200,
            local_timer: 200,
            total: 210,
            outside_interrupts: 0.0,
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
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Absent
            ))
        );
        assert!(store_calibration_at(
            Some(path.clone()),
            &key,
            CONFIG,
            false,
            false,
            3,
            &calibration_sum(),
        ));
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
            Ok(cached_calibration())
        );
        // A changed key field is refused through the real load path, by name.
        let mut other = key.clone();
        other.boot_id = "boot-b".into();
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &other, CONFIG, false, false),
            Err(CalibrationMiss::KeyField("boot_id"))
        );
        // Wrong inputs and an unreadable key field are each named.
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG + 1, false, false),
            Err(CalibrationMiss::Inputs)
        );
        let mut empty = key.clone();
        empty.online_cpus.clear();
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &empty, CONFIG, false, false),
            Err(CalibrationMiss::EmptyField("online_cpus"))
        );
        // Hypervisor and hybrid consult nothing, even with an entry stored.
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, true, false),
            Err(CalibrationMiss::Hypervisor)
        );
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, true),
            Err(CalibrationMiss::Hybrid)
        );
        // No cache directory is its own named miss.
        assert_eq!(
            consult_calibration_cache_at(None, &key, CONFIG, false, false),
            Err(CalibrationMiss::NoCacheDir)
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
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
            Err(CalibrationMiss::VerdictRefused(_))
        ));
        // Garbage and truncated bytes are Corrupt; a bumped schema is Schema.
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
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
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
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
            consult_calibration_cache_at(Some(path.clone()), &key, CONFIG, false, false),
            Err(CalibrationMiss::Load(
                crate::host_qualification::LoadMiss::Schema
            ))
        );
        // A non-regular file at the path is refused even as root.
        let dirpath = directory.path().join("calibration-dir");
        std::fs::create_dir(&dirpath).unwrap();
        assert_eq!(
            consult_calibration_cache_at(Some(dirpath), &key, CONFIG, false, false),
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
                Some(path.clone()),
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
            || Err(CalibrationMiss::NoCacheDir),
            || Ok(("fresh sums".into(), calibration_sum())),
            |_| stored.set(true),
        )
        .unwrap();
        assert!(stored.get());
        assert!(text.contains("calibration cache refused:"));
        // Refused and CounterLost calibrations store nothing.
        for failure in [
            CalibrationFailure::Refused("no".into()),
            CalibrationFailure::CounterLost(irq_counter::CounterRefusal::Read),
        ] {
            let stored = Cell::new(false);
            let result = calibrate_or_reuse(
                CalibrationSource::Cached,
                || Err(CalibrationMiss::NoCacheDir),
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
