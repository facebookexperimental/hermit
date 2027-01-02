/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Admission for intercepted CPU profiles: v3 binds qualified host XSTATE
//! facts; host-no-rdrand requires CPUID faulting without the v3 qualification.
//!
//! Every class the v3 startup qualification cannot cover is refused by name.
//! Neither nondefault profile, once named, silently falls back to v2 or
//! native CPUID. auto, the default, presents x86-64-v2 where this run or host
//! cannot carry x86-64-v3, and says why ([`choose_auto`]).

use std::path::Path;
use std::path::PathBuf;

use detcore_model::cpu_profile::CpuProfile;
use detcore_model::cpu_profile::HostXstate;
use nix::sched::CpuSet;
use nix::sched::sched_getaffinity;
use nix::sched::sched_setaffinity;
use nix::unistd::Pid;

#[cfg(target_arch = "x86_64")]
use crate::xstate_probe;

/// What a host qualification yields: the XSTATE probe's report and the host
/// facts a v3 run binds.
#[cfg(target_arch = "x86_64")]
pub type Qualification = (xstate_probe::ProbeReport, HostXstate);
/// What a host qualification yields. The XSTATE probe runs x86 instructions,
/// so on other architectures no qualification exists.
#[cfg(not(target_arch = "x86_64"))]
pub type Qualification = (std::convert::Infallible, HostXstate);

/// Why a profile is refused, after `--cpu-profile <profile> refused: `.
pub type AdmissionRefusal = String;

/// A host qualification that did not admit, with what its producer
/// knew about it. `undecided` means no verdict was reached, so auto
/// may retry once; `cached` means a decided refusal replayed from
/// the per-boot cache. Both travel as fields from the probe and the
/// cache, because admission used to recover them by scanning the
/// sentence for "(decided-cached)" and a did-not-finish marker, and
/// rewording either message would have flipped behavior silently.
/// Public entry points still return the sentence alone.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AdmissionFailure {
    why: AdmissionRefusal,
    undecided: bool,
    cached: bool,
}

impl AdmissionFailure {
    fn refused(why: AdmissionRefusal) -> Self {
        AdmissionFailure {
            why,
            undecided: false,
            cached: false,
        }
    }

    fn did_not_finish(why: AdmissionRefusal) -> Self {
        AdmissionFailure {
            why,
            undecided: true,
            cached: false,
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn from_probe(why: xstate_probe::ProbeRefusal, cached: bool) -> Self {
        // Only decided verdicts are stored, and a loaded one is
        // re-validated, so a cached refusal reached a verdict.
        debug_assert!(!cached || !why.is_undecided());
        AdmissionFailure {
            undecided: why.is_undecided(),
            why: why.into_why(),
            cached,
        }
    }
}

/// A qualified host and where its verdict came from: the decided
/// cache (or an admission already pinned in this process, which the
/// manifest counts the same way), rather than a fresh measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QualifiedHost {
    qualification: Qualification,
    cached: bool,
}

/// A probe report with the same provenance, before the host facts
/// are captured around it.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbedReport {
    report: xstate_probe::ProbeReport,
    cached: bool,
}

#[cfg(target_arch = "x86_64")]
impl ProbedReport {
    fn measured(report: xstate_probe::ProbeReport) -> Self {
        ProbedReport {
            report,
            cached: false,
        }
    }
}

/// A refused CPU profile, carried as an error so that it
/// crosses the container boundary as a policy refusal (exit 122).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuProfileRefusal {
    pub profile: CpuProfile,
    pub reason: AdmissionRefusal,
}

impl CpuProfileRefusal {
    pub fn new(profile: CpuProfile, reason: impl Into<String>) -> Self {
        Self {
            profile,
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for CpuProfileRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "--cpu-profile {} refused: {}", self.profile, self.reason)
    }
}

impl std::error::Error for CpuProfileRefusal {}

/// What `hermit run` prints for a refused x86-64-v3: the measured
/// reason line exactly as it always read, plus a remedy on its own
/// line when the reason is the XINUSE instability. Only that reason
/// earns one. A backend, gdbserver or calibration refusal has a
/// different working path, and telling its user to find another
/// host would send them the wrong way.
///
/// `reason` is why the run presents v3. A declared program gets
/// [`detcore_model::cpu_profile::V3_XINUSE_DECLARED_REMEDY`]; anything
/// else gets the shorter named form, which never claims the program
/// needs v3. `libc` keeps its existing suffix on the reason line,
/// because the host-fact classifier accepts that tail by name.
pub fn v3_run_refusal_message(
    refusal: &str,
    reason: Option<ProfileReason>,
    libc: Option<&Path>,
) -> String {
    let first = match libc {
        Some(libc) => format!(
            "--cpu-profile x86-64-v3 refused: {refusal}; auto chose x86-64-v3 \
             because the C library at {} declares that it needs x86-64-v3 or above; \
             pass --cpu-profile=x86-64-v2 if the guest really runs at x86-64-v2",
            libc.display()
        ),
        None => format!("--cpu-profile x86-64-v3 refused: {refusal}"),
    };
    #[cfg(target_arch = "x86_64")]
    let xinuse = xstate_probe::is_xinuse_instability(refusal);
    #[cfg(not(target_arch = "x86_64"))]
    let xinuse = false;
    if !xinuse {
        return first;
    }
    let remedy = if reason == Some(ProfileReason::Declared) {
        detcore_model::cpu_profile::V3_XINUSE_DECLARED_REMEDY
    } else {
        detcore_model::cpu_profile::V3_XINUSE_NAMED_REMEDY
    };
    format!("{first}\n{remedy}")
}

/// The admission request of a recording or replay, which always runs on the
/// ptrace backend with virtual CPUID.
pub fn record_or_replay_request(gdbserver: bool) -> AdmissionRequest<'static> {
    AdmissionRequest {
        backend: "ptrace",
        ptrace: true,
        virtualize_cpuid: true,
        virtualize_time: true,
        strace_only: false,
        gdbserver,
        namespace_only: false,
    }
}

/// The first host fact in which `replay` differs from `recorded`, by name, or
/// `None` when they are equal.
pub fn first_difference(recorded: &HostXstate, replay: &HostXstate) -> Option<&'static str> {
    if recorded.vendor != replay.vendor {
        Some("the CPU vendor")
    } else if recorded.signature != replay.signature {
        Some("the CPU family, model or stepping")
    } else if recorded.xcr0 != replay.xcr0 {
        Some("XCR0")
    } else if recorded.xsave_leaves != replay.xsave_leaves {
        Some("the XSAVE layout (CPUID leaf 0xD)")
    } else if (
        recorded.xcomp_supp,
        recorded.xcomp_perm,
        recorded.xcomp_guest_perm,
    ) != (
        replay.xcomp_supp,
        replay.xcomp_perm,
        replay.xcomp_guest_perm,
    ) {
        Some("the ARCH_GET_XCOMP masks")
    } else if recorded.xfeature_max != replay.xfeature_max {
        Some("XFEATURE_MAX")
    } else if (recorded.probe_cases, recorded.probe_forced_exit)
        != (replay.probe_cases, replay.probe_forced_exit)
    {
        Some("the qualification it passed")
    } else {
        None
    }
}

/// What the run asks for, as far as admission is concerned.
#[derive(Clone, Copy, Debug)]
pub struct AdmissionRequest<'a> {
    /// The backend's command-line name, and whether it is the ptrace backend.
    pub backend: &'a str,
    pub ptrace: bool,
    pub virtualize_cpuid: bool,
    pub virtualize_time: bool,
    pub strace_only: bool,
    pub gdbserver: bool,
    /// `--namespace-only`, which runs the guest with no Detcore at all.
    pub namespace_only: bool,
}

impl AdmissionRequest<'_> {
    /// Whether the guest sees the host's real CPUID, so no virtual
    /// x86-64 level bounds it: SaBRe, which does not trap CPUID, or a
    /// run with nothing answering CPUID (`--namespace-only`,
    /// `--strace-only`, `--no-virtualize-cpuid`). Every other
    /// request presents a virtual CPU: the ptrace v3 table where the
    /// run and host qualify, the x86-64-v2 table on KVM, DBT,
    /// LiteInst and in-guest-trap (each traps CPUID -- the in-guest
    /// runtime arms CPUID faulting before the guest's first
    /// instruction -- but carries no CPU profile but x86-64-v2's)
    /// and on an unqualified or `--gdbserver` ptrace run.
    pub fn guest_sees_host_cpuid(&self) -> bool {
        self.namespace_only || self.strace_only || !self.virtualize_cpuid || self.backend == "sabre"
    }
}

/// The refusals that need no host probe, in the order they are checked.
pub fn check_request(request: &AdmissionRequest<'_>) -> Result<(), AdmissionRefusal> {
    if !request.ptrace {
        let why = match request.backend {
            "kvm" => {
                "the KVM backend switches XCR0 between the guest's and the host's on every VM \
                 exit, a transition the startup qualification does not cover"
            }
            "dbt" => {
                "Detcore answers DBT's CPUID, but the DBT runtime's configuration carries no \
                 CPU profile, so it answers only the x86-64-v2 table"
            }
            "liteinst" | "in-guest-trap" => {
                "the in-guest runtime traps CPUID, but Detcore answers it only with the \
                 x86-64-v2 table: no CPU profile reaches it"
            }
            "sabre" => "this backend does not trap CPUID, so the guest would see the host's",
            _ => "only the ptrace backend is qualified",
        };
        return Err(format!("--backend={}: {why}", request.backend));
    }
    if request.namespace_only {
        return Err(
            "--namespace-only runs the guest without Detcore, so nothing answers its CPUID".into(),
        );
    }
    if !request.virtualize_cpuid || request.strace_only {
        return Err(
            "the profile is a virtual CPUID table, and this run does not virtualize CPUID".into(),
        );
    }
    if request.gdbserver {
        return Err(
            "--gdbserver writes the guest's FP registers, and the kernel's regset write forces \
             XSAVE header bits the qualification binds"
                .into(),
        );
    }
    Ok(())
}

/// The host profile must intercept CPUID and TSC on ptrace. Unlike v3, it
/// retains host XSAVE behavior and does not claim the XSTATE qualification.
pub fn check_host_no_rdrand_request(
    request: &AdmissionRequest<'_>,
) -> Result<(), AdmissionRefusal> {
    if !request.ptrace {
        return Err(format!(
            "--backend={} cannot provide this profile's required CPUID faulting; \
             use --backend=ptrace",
            request.backend
        ));
    }
    if request.namespace_only {
        return Err(
            "--namespace-only runs without CPUID interception; remove --namespace-only".into(),
        );
    }
    if request.strace_only {
        return Err(
            "--strace-only runs without CPUID and TSC interception; remove --strace-only".into(),
        );
    }
    if !request.virtualize_cpuid {
        return Err("CPUID must remain intercepted; remove --no-virtualize-cpuid".into());
    }
    if !request.virtualize_time {
        return Err(
            "the host's RDTSC/RDTSCP features require Hermit's virtual time; \
             remove --no-virtualize-time"
                .into(),
        );
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
const CPUID_FAULTING_REMEDY: &str = "use a CPU and Linux kernel with CPUID faulting support (capable AMD CPUs need \
     Linux 6.17 or its CPUID-faulting backport)";

/// The source-tree script that loads a module turning on CPUID faulting in a
/// KVM guest whose hypervisor offers it but whose pre-6.17 kernel probes it
/// only on Intel vCPU models.
pub const CPUID_FAULTING_VM_SCRIPT: &str = "tools/cpuid-fault-kmod/enable-cpuid-faulting.sh";

/// A pointer to [`CPUID_FAULTING_VM_SCRIPT`] when `host` reports a hypervisor
/// (CPUID leaf 1 ECX bit 31) and `release` is older than Linux 6.17, the only
/// hosts the module can help; `None` otherwise.
pub fn cpuid_faulting_vm_pointer(host: &dyn HostCpuid, release: &str) -> Option<String> {
    let hypervisor = host.cpuid(1, 0)[2] & (1 << 31) != 0;
    let before_6_17 = kernel_version(release).is_some_and(|version| version < (6, 17));
    (hypervisor && before_6_17).then(|| {
        format!(
            "this host is a virtual machine on Linux {release}; if its hypervisor offers CPUID \
             faulting, {CPUID_FAULTING_VM_SCRIPT} in the Hermit source tree can enable it"
        )
    })
}

#[cfg(target_arch = "x86_64")]
fn native_cpuid_faulting_vm_pointer() -> Option<String> {
    let uname = nix::sys::utsname::uname().ok()?;
    cpuid_faulting_vm_pointer(&NativeCpuid, &uname.release().to_string_lossy())
}

/// The note to print after an error whose chain reports missing CPUID
/// faulting, on a host where the script may help, unless a message already
/// carries the pointer.
pub fn missing_cpuid_faulting_note(messages: &[String]) -> Option<String> {
    let missing = messages.iter().any(|message| {
        message.contains("ptrace-cpuid-faulting-unavailable")
            || message.contains("CPUID faulting is unavailable")
    });
    let pointed = messages
        .iter()
        .any(|message| message.contains(CPUID_FAULTING_VM_SCRIPT));
    if missing && !pointed {
        native_cpuid_faulting_vm_pointer()
    } else {
        None
    }
}

#[cfg(target_arch = "x86_64")]
fn check_host_no_rdrand_cpuid(host: &dyn HostCpuid) -> Result<(), AdmissionRefusal> {
    let intel_hybrid = host.cpuid(0, 0)[0] >= 7 && host.cpuid(7, 0)[3] & (1 << 15) != 0;
    // AMD advertises heterogeneous cores independently of Intel's hybrid bit:
    // Linux identifies X86_FEATURE_AMD_HTR_CORES through this extended leaf.
    let amd_heterogeneous = host.cpuid(0x8000_0000, 0)[0] >= 0x8000_0026
        && host.cpuid(0x8000_0026, 0)[0] & (1 << 30) != 0;
    if intel_hybrid || amd_heterogeneous {
        return Err(
            "this is a hybrid CPU whose CPUID features can change between core types; \
             use a homogeneous CPU host for --cpu-profile=host-no-rdrand"
                .into(),
        );
    }
    Ok(())
}

/// Probe the Linux CPUID-faulting API in a child. Disabling CPUID in the
/// tracer would also fault Rust's and libc's own feature detection, so only
/// the forked child changes its state. After fork the child uses only libc
/// syscalls and `_exit`, without allocation, locks or unwinding.
#[cfg(target_arch = "x86_64")]
pub fn qualify_host_no_rdrand() -> Result<(), AdmissionRefusal> {
    const ARCH_GET_CPUID: libc::c_int = 0x1011;
    const ARCH_SET_CPUID: libc::c_int = 0x1012;
    // SAFETY: the child calls only async-signal-safe operations below.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!(
            "cannot probe CPUID faulting: fork failed ({}); resolve the process-resource \
             failure and retry",
            std::io::Error::last_os_error()
        ));
    }
    if child == 0 {
        // SAFETY: these arch_prctl operations take integer arguments only.
        unsafe {
            let initial = libc::syscall(libc::SYS_arch_prctl, ARCH_GET_CPUID, 0);
            if initial != 0 && initial != 1 {
                libc::_exit(1);
            }
            if libc::syscall(libc::SYS_arch_prctl, ARCH_SET_CPUID, 0) != 0 {
                libc::_exit(2);
            }
            if libc::syscall(libc::SYS_arch_prctl, ARCH_GET_CPUID, 0) != 0 {
                libc::_exit(3);
            }
            libc::_exit(0);
        }
    }
    let mut status = 0;
    loop {
        // SAFETY: child is our live child PID and status points to one int.
        let waited = unsafe { libc::waitpid(child, &mut status, 0) };
        if waited == child {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(format!(
                "cannot probe CPUID faulting: waitpid failed ({error}); resolve the child \
                 process failure and retry"
            ));
        }
    }
    let failure = if libc::WIFEXITED(status) {
        match libc::WEXITSTATUS(status) {
            0 => return check_host_no_rdrand_cpuid(&NativeCpuid),
            1 => "ARCH_GET_CPUID did not return a valid initial state",
            2 => "ARCH_SET_CPUID(0) failed",
            3 => "ARCH_GET_CPUID did not confirm that CPUID was disabled",
            _ => "the CPUID-faulting probe exited unexpectedly",
        }
    } else {
        "the CPUID-faulting probe did not exit normally"
    };
    let vm_pointer = native_cpuid_faulting_vm_pointer()
        .map(|pointer| format!("; {pointer}"))
        .unwrap_or_default();
    Err(format!(
        "CPUID faulting is unavailable: {failure}; {CPUID_FAULTING_REMEDY}{vm_pointer}"
    ))
}

// Each bit records a source CPU whose faulting and host-profile checks passed.
// Atomics survive the CLI's fork without a possibly held mutex. A Config also
// carries its chosen CPU, so concurrent library admissions cannot overwrite
// another run's source or authorize an unpinned tracer.
static HOST_NO_RDRAND_CPUS: [std::sync::atomic::AtomicBool; libc::CPU_SETSIZE as usize] =
    [const { std::sync::atomic::AtomicBool::new(false) }; libc::CPU_SETSIZE as usize];

fn affinity_cpus(affinity: &CpuSet) -> Vec<usize> {
    (0..CpuSet::count())
        .filter(|cpu| affinity.is_set(*cpu).unwrap_or(false))
        .collect()
}

fn host_profile_affinity() -> Result<CpuSet, AdmissionRefusal> {
    sched_getaffinity(Pid::from_raw(0))
        .map_err(|error| format!("cannot read the CPUID source thread's CPU affinity: {error}"))
}

/// The actual tracer is pinned before it constructs the guest, including a
/// library's cached tracer worker. Guest/worker threads inherit this singleton.
/// Every leaf and arbitrarily high subleaf therefore has one native source.
fn pin_host_cpuid_source(cpu: usize) -> Result<(), AdmissionRefusal> {
    let mut selected = CpuSet::new();
    selected.set(cpu).map_err(|error| error.to_string())?;
    sched_setaffinity(Pid::from_raw(0), &selected)
        .map_err(|error| format!("cannot pin the CPUID source thread to CPU {cpu}: {error}"))?;
    check_host_cpuid_source(cpu)
}

fn check_host_cpuid_source(cpu: usize) -> Result<(), AdmissionRefusal> {
    if affinity_cpus(&host_profile_affinity()?) != [cpu] {
        return Err(format!(
            "the tracer's CPU affinity changed after host CPUID admission; \
             keep the tracer pinned to its admitted CPUID source CPU {cpu}"
        ));
    }
    Ok(())
}

/// Select the lowest allowed CPU before the CLI's container can randomly
/// narrow affinity. Probe that CPU, restore the caller's mask, and return the
/// source to carry in Config::cpu_profile_source. The launch guard pins the
/// actual tracer thread; this also works with a pre-existing library worker.
/// Repeat runs require the same allowed CPU set and host configuration.
pub fn admit_host_no_rdrand(request: &AdmissionRequest<'_>) -> Result<usize, AdmissionRefusal> {
    admit_host_no_rdrand_with(request, qualify_host_no_rdrand)
}

fn admit_host_no_rdrand_with(
    request: &AdmissionRequest<'_>,
    probe: impl FnOnce() -> Result<(), AdmissionRefusal>,
) -> Result<usize, AdmissionRefusal> {
    check_host_no_rdrand_request(request)?;
    let original = host_profile_affinity()?;
    let cpu = affinity_cpus(&original)
        .first()
        .copied()
        .ok_or("the CPUID source thread has no allowed CPU")?;
    let admission = pin_host_cpuid_source(cpu).and_then(|()| probe());
    // Restore on success as well as refusal: a library caller's other work
    // must not inherit a placement constraint intended for its tracer.
    sched_setaffinity(Pid::from_raw(0), &original).map_err(|error| {
        format!("cannot restore the caller's CPU affinity after CPUID admission: {error}; probe result: {admission:?}")
    })?;
    admission?;
    HOST_NO_RDRAND_CPUS[cpu].store(true, std::sync::atomic::Ordering::Release);
    Ok(cpu)
}

/// Recording (not replay) refuses the legacy v2 table: it exists
/// so recordings and documents from before the psABI split keep
/// the CPU they saved, and a new recording on it would silently
/// extend the leaky table's life
/// (facebookexperimental/hermit#124). Everything
/// [`check_record_or_replay`] refuses is refused here too.
pub fn check_record(profile: CpuProfile) -> Result<(), CpuProfileRefusal> {
    if profile == CpuProfile::X86_64V2LegacyBroadwell {
        return Err(CpuProfileRefusal::new(
            profile,
            "the legacy x86-64-v2 table cannot be recorded; record with \
             --cpu-profile=x86-64-v2 (the psABI table) or x86-64-v3",
        ));
    }
    check_record_or_replay(profile)
}

/// A recording currently binds only the v3 host facts, not a complete native
/// CPUID snapshot. Refuse host mode before writing metadata or launching a
/// guest rather than accidentally treating it as v3.
pub fn check_record_or_replay(profile: CpuProfile) -> Result<(), CpuProfileRefusal> {
    if profile == CpuProfile::Auto {
        // `record start` resolves auto before this check, so a recording
        // holds the profile that ran; one claiming auto was never written by
        // Hermit, and replaying it would derive the profile again.
        return Err(CpuProfileRefusal::new(
            profile,
            "a recording holds the named profile auto resolved to, never auto itself",
        ));
    }
    if profile == CpuProfile::HostNoRdrand {
        return Err(CpuProfileRefusal::new(
            profile,
            "record/replay is not supported because recording metadata does not bind \
             the host CPUID state; use `hermit run --cpu-profile=host-no-rdrand --verify` \
             for repeated runs, or record with --cpu-profile=x86-64-v2 or x86-64-v3",
        ));
    }
    Ok(())
}

/// How many script interpreters `--cpu-profile auto` follows before it
/// refuses a chain as too long: the kernel bounds nested script
/// interpretation too (`bprm` recursion in fs/exec.c), and an automatic
/// consumer must not chase an unbounded chain either.
const MAX_SCRIPT_HOPS: usize = 4;

/// The named profile `--cpu-profile auto` resolves to for a guest program
/// at host path `program`, with why ([`detcore::exec_record::auto_profile`]):
/// from the declarations of the image it execs first and of that image's
/// program interpreter, where `to_host` gives the host path of a path as
/// the guest names it, or `None` where a mount with no source hides it in
/// the launch view: a hidden interpreter refuses, rather than reading the
/// host file its mount target shadows. `program` is the program in the
/// launch's completed view (its mounts, binds and image rootfs already
/// applied by the caller), and every script hop is mapped through
/// `to_host` the same way. A script's interpreter is followed as the
/// kernel follows it
/// (Detcore's `script_interpreter`, the `load_script` rules: the line
/// and the path end where the kernel ends them, at a newline and at a
/// space, tab or NUL), through a bounded chain of scripts to the image
/// the kernel would exec. Evidence is read strictly: a declaration
/// beside a scan state that could not be decided refuses, rather than
/// selecting from a lower bound. This chooses the profile before
/// launch; Detcore's check of each executed image and interpreter
/// (`Detcore::isa_refusal`) is still what refuses a run whose actual
/// objects need more, so a pathname read here can never admit one.
///
/// On a host that is not x86-64 no CPU profile is presented: an ELF64 image
/// built for the host's own machine declares no x86-64 ISA level, so auto
/// names the default profile, which there serves nothing
/// (`isa_needs_on`). Every other read and refusal is the same as on an
/// x86-64 host.
pub fn resolve_auto(
    program: &Path,
    to_host: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<(CpuProfile, String), String> {
    resolve_auto_on(host_machine(), program, to_host)
}

/// `EM_X86_64`.
const EM_X86_64: u16 = 62;
/// `EM_AARCH64`.
const EM_AARCH64: u16 = 183;

/// This host's ELF machine (`e_machine`), or 0 for one auto does not know.
fn host_machine() -> u16 {
    match std::env::consts::ARCH {
        "x86_64" => EM_X86_64,
        "aarch64" => EM_AARCH64,
        _ => 0,
    }
}

/// The `e_machine` of the little-endian ELF64 image at `path`, or `None`
/// for a file that is unreadable or not one.
fn elf64_machine(path: &Path) -> Option<u16> {
    use std::io::Read as _;
    let mut header = [0_u8; 20];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    // ELFMAG, ELFCLASS64, ELFDATA2LSB.
    (header[..4] == *b"\x7fELF" && header[4] == 2 && header[5] == 1)
        .then(|| u16::from_le_bytes([header[18], header[19]]))
}

/// What the image at `path` declares for auto on a host of ELF machine
/// `host`: its x86-64 ISA declaration, read strictly; and on a host that is
/// not x86-64, where no CPU profile is presented, nothing (`Unmarked`) for
/// an ELF64 image built for the host's own machine, which no x86-64 level
/// applies to. Anything else unreadable or not x86-64 stays `None`, which
/// auto refuses.
fn isa_needs_on(host: u16, path: &Path) -> Option<detcore::exec_record::IsaNeeds> {
    let needs = detcore::exec_record::IsaNeeds::read_path_strict(path);
    if needs.is_none() && host != EM_X86_64 && host != 0 && elf64_machine(path) == Some(host) {
        return Some(detcore::exec_record::IsaNeeds::Unmarked);
    }
    needs
}

/// Require the complete ELF64 header before the non-x86 interpreter fallback,
/// just as the executable's `program_interpreter_of` read does. The existing
/// ISA reader still owns all machine and ISA admission decisions.
fn interpreter_isa_needs_on(host: u16, path: &Path) -> Option<detcore::exec_record::IsaNeeds> {
    if host != EM_X86_64 && host != 0 {
        use std::io::Read as _;
        let mut header = [0_u8; 64];
        std::fs::File::open(path)
            .ok()?
            .read_exact(&mut header)
            .ok()?;
    }
    isa_needs_on(host, path)
}

/// [`resolve_auto`] on a host of ELF machine `host`.
fn resolve_auto_on(
    host: u16,
    program: &Path,
    to_host: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<(CpuProfile, String), String> {
    use detcore::exec_record::IsaNeeds;
    let image = exec_image(program, &to_host)?;
    let needs = isa_needs_on(host, &image);
    let mut objects = vec![(format!("the executable {}", image.display()), needs)];
    if matches!(needs, None | Some(IsaNeeds::Malformed(_))) {
        // Refused as unreadable or malformed, before its interpreter.
        return auto_profile_on(host, &objects);
    }
    // An image built for this host's own machine, on a host that is not
    // x86-64, names its interpreter in the same `PT_INTERP`.
    let machine = elf64_machine(&image)
        .filter(|&machine| host != EM_X86_64 && machine == host)
        .unwrap_or(EM_X86_64);
    match detcore::exec_record::program_interpreter_of(&image, machine) {
        Ok(None) => {}
        Ok(Some(interpreter)) => {
            let Some(interpreter_on_host) = to_host(&interpreter) else {
                return Err(format!(
                    "its program interpreter {} is hidden by a mount",
                    interpreter.display()
                ));
            };
            objects.push((
                format!("its program interpreter {}", interpreter.display()),
                interpreter_isa_needs_on(host, &interpreter_on_host),
            ));
        }
        Err(why) => return Err(format!("{} cannot be read: {why}", image.display())),
    }
    auto_profile_on(host, &objects)
}

/// The image the kernel would exec for `program`, a host path in the
/// launch's completed view: `program` itself, or the interpreter of each
/// script in turn, as the kernel follows it (Detcore's `script_interpreter`),
/// each mapped through `to_host`, through at most [`MAX_SCRIPT_HOPS`]
/// scripts. A script whose interpreter a mount hides, one the kernel would
/// not run, an unreadable one and a longer chain refuse, by name.
fn exec_image(
    program: &Path,
    to_host: &impl Fn(&Path) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    use detcore::exec_record::Script;
    let mut image = program.to_path_buf();
    for _ in 0..=MAX_SCRIPT_HOPS {
        match detcore::exec_record::script_interpreter(&image) {
            Script::Not => break,
            Script::Interpreter(interpreter) => {
                image = to_host(&interpreter)
                    .ok_or_else(|| format!("{} is hidden by a mount", interpreter.display()))?;
            }
            Script::Declined => {
                return Err(format!(
                    "{} names no interpreter the kernel would run",
                    image.display()
                ));
            }
            Script::Unread => {
                return Err(format!("{} is unreadable", image.display()));
            }
        }
    }
    if matches!(
        detcore::exec_record::script_interpreter(&image),
        Script::Interpreter(_)
    ) {
        return Err(format!(
            "{} is a script chain longer than {MAX_SCRIPT_HOPS} interpreters",
            program.display()
        ));
    }
    Ok(image)
}

/// The file name of glibc's x86-64 program interpreter.
const GLIBC_X86_64_INTERPRETER: &str = "ld-linux-x86-64.so.2";

/// The file name of glibc's C library, which [`libc_needs_v3`] reads beside
/// glibc's program interpreter. The loader does not search its own
/// directory; that file is read because the loader and its C library come
/// from one glibc build.
const GLIBC_C_LIBRARY: &str = "libc.so.6";

/// How many symlinks of one file's own name [`libc_needs_v3`] follows (the
/// interpreter's, then the C library's), as many as the kernel follows in one
/// path walk (`MAXSYMLINKS`).
const MAX_FOLLOWED_LINKS: usize = 40;

/// What a choice made for the program's C library declares x86-64-v3
/// says (`detail`), in a manifest, a resolution line and a refusal.
pub const LIBC_V3_DETAIL: &str =
    "the C library beside the program interpreter declares that it needs x86-64-v3 or above";

/// Whether the C library of the image `program` execs first declares that it
/// needs x86-64-v3 or above, where its own and its interpreter's
/// declarations do not need to say so ([`resolve_auto`]). This is the `libc.so.6` in the
/// directory of that image's glibc program interpreter, after the symlinks
/// of the interpreter's own name, and then after the symlinks of its own.
///
/// glibc's loader and its C library come from one build (they share
/// `GLIBC_PRIVATE`), so that file declares what the C library the loader
/// maps declares, and auto does not repeat the loader's search. CentOS 10's
/// glibc declares x86-64-v3 in `libc.so.6` alone; its loader declares no
/// need.
///
/// Paths are read in the launch's view, as [`resolve_auto`] reads them:
/// `program` is a host path, a script's interpreter and an absolute symlink
/// target are guest paths mapped through `to_host`, and a relative target
/// stays in its link's directory (`followed_in_view`). The C library is
/// opened without blocking and without following a final link, and only a
/// regular file is read, so a FIFO or a device there never makes auto wait.
/// Nothing here refuses. A library that is absent, hidden, unreadable, not
/// a regular file, unmarked or declaring another level gives `false` (a
/// declaration that was found counts, as the loader counts it); glibc's
/// own check is the last line for a needed library this read cannot find
/// beside the interpreter.
pub fn libc_needs_v3(program: &Path, to_host: impl Fn(&Path) -> Option<PathBuf>) -> bool {
    if host_machine() != EM_X86_64 {
        return false;
    }
    v3_libc_path(program, to_host).is_some()
}

/// The C library beside the glibc program interpreter of the image
/// `program` execs first, where it declares that it needs x86-64-v3
/// ([`libc_needs_v3`]): its host path in the launch's view, so a
/// refusal can name the file that decided it.
pub fn v3_libc_path(program: &Path, to_host: impl Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
    use detcore::exec_record::IsaNeeds;
    if host_machine() != EM_X86_64 {
        return None;
    }
    let image = exec_image(program, &to_host).ok()?;
    let interpreter = detcore::exec_record::program_interpreter_of(&image, EM_X86_64).ok()??;
    let (library, needs) = libc_beside(&interpreter, &to_host(&interpreter)?, &to_host)?;
    // A declaration above x86-64-v3 counts as x86-64-v3's need here:
    // no profile presents more, so the guest then runs under
    // x86-64-v3 or is refused with it named, and the loader's own
    // refusal is the last line for the level above -- as for any
    // other needed library auto does not read. An executable or
    // interpreter declaring that level refuses by name before any
    // guest runs; this beside-library is a heuristic read (auto
    // does not repeat the loader's search), so it never refuses on
    // its own evidence alone.
    matches!(needs, IsaNeeds::Level(level) if level >= 3).then_some(library)
}

/// The C library beside the glibc program interpreter `interpreter` (a
/// guest path at host path `interpreter_on_host`), and the x86-64 ISA
/// level it declares, read as the loader reads it (a declaration that
/// was found counts, beside trailing state the reader cannot decide:
/// glibc enforces the found declaration): the `libc.so.6` in the directory of
/// the interpreter after the symlinks of its own name, then after the
/// symlinks of its own, in the launch's view through `to_host`, opened
/// without blocking and without following a final link, and read only as
/// a regular file. `None` where the interpreter is not glibc's loader or
/// that file is absent, hidden, unreadable or no regular file, or its
/// declaration cannot be decided: that file is read for the declaration
/// it makes, never as a refusal of its own.
fn libc_beside(
    interpreter: &Path,
    interpreter_on_host: &Path,
    to_host: &impl Fn(&Path) -> Option<PathBuf>,
) -> Option<(PathBuf, detcore::exec_record::IsaNeeds)> {
    use detcore::exec_record::IsaNeeds;
    if interpreter.file_name()? != std::ffi::OsStr::new(GLIBC_X86_64_INTERPRETER) {
        return None;
    }
    let loader = followed_in_view(interpreter_on_host.to_path_buf(), to_host)?;
    let library = followed_in_view(loader.parent()?.join(GLIBC_C_LIBRARY), to_host)?;
    let file = detcore::util::RawFd::open(
        &library,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW,
    )
    .ok()?;
    if file.stat().ok()?.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    Some((library, IsaNeeds::read_file(&file)?))
}

/// The host path `path` leads to after the symlinks of its own name, as the
/// kernel follows them in the launch's view: an absolute target is a guest
/// path mapped through `to_host`, and a relative one stays in its link's
/// directory. `None` for a path that is absent or hidden, and past
/// [`MAX_FOLLOWED_LINKS`] links, as for a loop.
fn followed_in_view(
    mut path: PathBuf,
    to_host: &impl Fn(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    for _ in 0..=MAX_FOLLOWED_LINKS {
        if !std::fs::symlink_metadata(&path)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return Some(path);
        }
        let target = std::fs::read_link(&path).ok()?;
        path = if target.is_absolute() {
            to_host(&target)?
        } else {
            path.parent()?.join(target)
        };
    }
    None
}

/// [`detcore::exec_record::auto_profile`] of `objects` on a host of ELF
/// machine `host`, whose refusal of an object it could not read names what
/// that host runs: on a host that is not x86-64, an image of the host's own
/// machine or an x86-64 image, not an x86-64 image alone.
fn auto_profile_on(
    host: u16,
    objects: &[(String, Option<detcore::exec_record::IsaNeeds>)],
) -> Result<(CpuProfile, String), String> {
    use detcore::exec_record::IsaNeeds;
    if host != EM_X86_64 && host != 0 {
        // The first object auto would refuse, in the order it refuses them.
        let first = objects
            .iter()
            .find(|(_, needs)| matches!(needs, None | Some(IsaNeeds::Malformed(_))));
        if let Some((what, None)) = first {
            return Err(format!(
                "{what} is unreadable, or neither a little-endian ELF64 image for this \
                 {} host nor an x86-64 one",
                if host == EM_AARCH64 {
                    "aarch64"
                } else {
                    "non-x86-64"
                }
            ));
        }
    }
    detcore::exec_record::auto_profile(objects)
}

/// Resolve a configuration's auto profile for a library launch of `command`
/// ([`resolve_auto`] of the program it names, found as the launch finds it),
/// before [`refuse_unadmitted_launch`]. `hermit run`, `hermit record
/// start`, and the trials of `hermit analyze` and `hermit bisect`
/// resolve it earlier, before qualification; a configuration naming a
/// profile is left as it is. A resolved x86-64-v3 is then admitted only as
/// an explicit one is, so a library launch that never qualified the host
/// refuses it by name.
pub fn resolve_launch_auto(
    command: &crate::Command,
    config: &mut detcore::Config,
) -> Result<(), CpuProfileRefusal> {
    if config.cpu_profile != CpuProfile::Auto {
        return Ok(());
    }
    let refuse = |why: String| CpuProfileRefusal::new(CpuProfile::Auto, why);
    let Ok(program) = command.find_program() else {
        // No program to read, so none for this launch to exec: its own
        // error (or its backend's refusal) is the one to report, in its
        // place. x86-64-v2 is named only so that nothing unresolved reaches
        // the backend; should an exec succeed after all, Detcore's check of
        // the executed objects still refuses one that needs more.
        config.cpu_profile = CpuProfile::X86_64V2;
        return Ok(());
    };
    // The pinned Reverie `Command` exposes no mounts or chroot to read
    // back, so this library boundary cannot yet map the completed launch
    // view: paths resolve as host paths. Detcore's per-exec ISA check of
    // the objects actually executed still refuses one that needs more
    // than the profile chosen here; resolving the mounted/chrooted view
    // here waits on Reverie accessors for a command's mounts and chroot
    // (revcodex on PR 4709).
    let (profile, why) = resolve_auto(&program, |path| Some(path.to_path_buf())).map_err(refuse)?;
    tracing::debug!("--cpu-profile auto resolved to {profile}: {why}");
    config.cpu_profile = profile;
    Ok(())
}

/// Why a run presents the CPU profile it does. A run's manifest records it
/// beside the profile ([`ProfileChoice`]).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize
)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileReason {
    /// `--cpu-profile`, `HERMIT_CPU_PROFILE`, a run config or a manifest
    /// named the profile.
    Explicit,
    /// auto, from what the program, its interpreter or (beside a glibc
    /// interpreter, for a run presenting a virtual CPU) its C library
    /// declares: x86-64-v3 where one declares it, admitted afterwards
    /// as an explicit x86-64-v3 is. A need only the C library declares
    /// carries [`LIBC_V3_DETAIL`] as its `detail`. For
    /// `hermit record start` this is auto's whole answer
    /// ([`choose_record_auto`]).
    Declared,
    /// auto: this run's x86-64-v3 admission passed.
    Admitted,
    /// auto: under a hypervisor, x86-64-v2 without qualifying the host (the
    /// probe is never cached there, so it would run again on every run).
    Hypervisor,
    /// auto: the host failed the x86-64-v3 qualification.
    QualificationRefused,
    /// auto: the qualification reached no verdict (did not finish)
    /// within the budget, after the one retry whatever budget
    /// remained allowed, so this run presents x86-64-v2 by a
    /// named, counted fallback - never silently.
    QualificationUndecided,
    /// auto: this run's backend or options cannot carry x86-64-v3, whatever
    /// the host.
    RequestNotAdmissible,
}

impl ProfileReason {
    /// The reason's name, as a manifest writes it.
    pub fn name(self) -> &'static str {
        match self {
            ProfileReason::Explicit => "explicit",
            ProfileReason::Declared => "declared",
            ProfileReason::Admitted => "admitted",
            ProfileReason::Hypervisor => "hypervisor",
            ProfileReason::QualificationRefused => "qualification-refused",
            ProfileReason::QualificationUndecided => "qualification-undecided",
            ProfileReason::RequestNotAdmissible => "request-not-admissible",
        }
    }

    /// Whether the profile chosen for this reason depends on the host, so
    /// that the same command on another host can present another CPU.
    pub fn host_dependent(self) -> bool {
        matches!(
            self,
            ProfileReason::Admitted
                | ProfileReason::Hypervisor
                | ProfileReason::QualificationRefused
                | ProfileReason::QualificationUndecided
        )
    }
}

/// The profile a run presents and why: the `cpu_profile` of its manifest.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileChoice {
    pub profile: CpuProfile,
    pub reason: ProfileReason,
    /// For `qualification-refused` and `request-not-admissible`, the
    /// refusal's own words (with [`LIBC_V3_DETAIL`] first where only
    /// the C library declared x86-64-v3 and the guest sees the host's
    /// CPU); for a `declared` choice only the C library made,
    /// [`LIBC_V3_DETAIL`]; for an `admitted` choice, the cache
    /// provenance: "measured" or "decided-cached".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ProfileChoice {
    /// What the debug resolution line says of this choice after the profile.
    pub fn because(&self) -> String {
        let detail = self.detail.as_deref().unwrap_or_default();
        match self.reason {
            ProfileReason::Explicit => "named".to_owned(),
            ProfileReason::Declared if self.detail.is_some() => detail.to_owned(),
            ProfileReason::Declared => "from the program's declarations".to_owned(),
            ProfileReason::Admitted => "this run and host qualify for x86-64-v3".to_owned(),
            ProfileReason::Hypervisor => {
                "under a hypervisor, auto does not qualify the host for x86-64-v3".to_owned()
            }
            ProfileReason::QualificationRefused => {
                format!("the host does not qualify for x86-64-v3: {detail}")
            }
            ProfileReason::QualificationUndecided => {
                format!("the host's x86-64-v3 qualification was undecided: {detail}")
            }
            ProfileReason::RequestNotAdmissible => {
                format!("this run cannot carry x86-64-v3: {detail}")
            }
        }
    }
}

/// What auto chose for a `hermit run`: the choice, and what to say of it in the
/// run's log, never on stderr, which a default run leaves to its guest: the
/// qualification's announcement when this process qualified the host, and a
/// line saying so when a check that can change from one run to the next (the
/// XINUSE probe, its counters, its deadline), not a fixed fact of the host,
/// took x86-64-v3 away. The run's manifest records the choice itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoChoice {
    pub choice: ProfileChoice,
    pub log: Vec<String>,
}

/// The host's answer for auto, decided once per process ([`AUTO_HOST`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum AutoHost {
    /// `cached`: the verdict came from the decided-only cache
    /// rather than a fresh measurement (or an admission already
    /// pinned in this process, which counts as decided-cached in
    /// the manifest record).
    Admitted {
        cached: bool,
    },
    Hypervisor,
    /// `dynamic`: the fixed checks (kernel, CPUID bits, AMX) passed and the
    /// probe or the facts after it refused. `undecided` is the
    /// producer's own field, which the one retry reads; a refusal
    /// that is still undecided after it becomes Undecided below.
    Refused {
        why: AdmissionRefusal,
        dynamic: bool,
        undecided: bool,
    },
    /// The calibration reached no verdict (did not finish) even
    /// after one retry. This process keeps that answer, and its
    /// fallback is named and recorded, never silent; it isn't a
    /// host fact and never enters the decided cache.
    Undecided {
        why: AdmissionRefusal,
    },
}

/// This process's [`AutoHost`], pinned at first use, undecided
/// included, so every program in this process sees the same
/// profile even if a cached decision arrives later. The pin
/// never outlives the process; across processes only a decided
/// verdict is shared per boot through the decided cache, keyed
/// on every verdict input. Split verification carries its own
/// pair decision for the undecided case.
static AUTO_HOST: std::sync::OnceLock<AutoHost> = std::sync::OnceLock::new();

/// The process's auto answer through `cell`: a pinned answer
/// stands without measuring; otherwise measure and pin it.
/// Racing callers may both measure, but both receive the one
/// answer that won the cell. This is choose_auto's production path.
fn pinned_auto_host(
    cell: &std::sync::OnceLock<AutoHost>,
    measure: impl FnOnce() -> AutoHost,
) -> AutoHost {
    if let Some(host) = cell.get() {
        return host.clone();
    }
    pin_auto_host(cell, measure())
}

/// `host` pinned in `cell`, or the answer already there.
fn pin_auto_host(cell: &std::sync::OnceLock<AutoHost>, host: AutoHost) -> AutoHost {
    cell.get_or_init(|| host).clone()
}

/// A test-only variable that forces the host's answer for auto, so that the
/// x86-64-v2 paths can be tested on a host that qualifies:
/// `hypervisor` (the hypervisor bit, through the same branch as a reported
/// one), `qualification-refused` or `qualification-refused-dynamic` (each a
/// refusal that stands whether or not the host reports a hypervisor), or
/// `qualification-undecided` (a did-not-finish with no verdict).
/// It can only take x86-64-v3 away from a program that needs no more than
/// x86-64-v2; a program that declares x86-64-v3 is admitted, or refused, as
/// an explicit x86-64-v3 is. Unset in every real run.
pub const AUTO_HOST_TEST_ENV: &str = "HERMIT_TEST_CPU_PROFILE_AUTO_HOST";

/// The profile `hermit run` presents under auto for a program whose
/// executable and interpreter ask for `needs` ([`resolve_auto`]) and
/// whose C library beside a glibc interpreter does or does not
/// declare x86-64-v3 (`libc_v3`, [`libc_needs_v3`]), for `request`:
/// - x86-64-v3 for a program that declares it (`declared`), admitted
///   afterwards as an explicit x86-64-v3 is, so a run that cannot carry it
///   is refused;
/// - where only the C library declares x86-64-v3, the same `declared`
///   x86-64-v3 (its `detail` naming the C library) where this run
///   presents a virtual CPU, so a backend or host that cannot carry
///   x86-64-v3 refuses it by name instead of glibc refusing inside
///   the guest; where the guest sees the host's real CPU
///   ([`AdmissionRequest::guest_sees_host_cpuid`]) the declaration
///   does not decide, exactly as before it was read, and is recorded
///   in the choice's `detail`;
/// - x86-64-v2 where `request` cannot carry x86-64-v3 ([`check_request`]);
/// - otherwise the host's answer, once per process: x86-64-v3 where
///   [`admit`] passes, x86-64-v2 under a hypervisor without qualifying the
///   host, and x86-64-v2 where the qualification refuses.
///
/// An `Err` is a malformed [`AUTO_HOST_TEST_ENV`].
pub fn choose_auto(
    needs: CpuProfile,
    libc_v3: bool,
    request: &AdmissionRequest<'_>,
) -> Result<AutoChoice, String> {
    let mut announced = Vec::new();
    let mut auto = choose_auto_with(needs, libc_v3, request, || {
        if let Some(host) = AUTO_HOST.get() {
            return Ok(host.clone());
        }
        let forced = forced_auto_host()?;
        Ok(pinned_auto_host(&AUTO_HOST, || {
            measure_auto_host(request, forced, &mut |line: &str| {
                announced.push(announcement_for_log(line))
            })
        }))
    })?;
    auto.log.splice(0..0, announced);
    Ok(auto)
}

/// [`choose_auto`] shared by the processes of one split verification.
///
/// The first process to publish `path` decides for the pair. Later processes
/// adopt that exact choice and log, even if the host's decided cache has since
/// gained a different answer; racing publishers likewise adopt the winner.
/// This doesn't admit x86-64-v3: every process that presents it still runs
/// [`admit`] for itself, so the file can't stand in for host qualification.
/// It also doesn't make an undecided answer a host fact. The pair owns the
/// file, and a new pair gets a new path.
pub fn choose_auto_shared(
    path: &std::path::Path,
    needs: CpuProfile,
    libc_v3: bool,
    request: &AdmissionRequest<'_>,
) -> Result<AutoChoice, String> {
    choose_auto_shared_with(path, needs, libc_v3, request, || {
        choose_auto(needs, libc_v3, request)
    })
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedAutoChoice {
    schema: u32,
    needs: CpuProfile,
    libc_v3: bool,
    backend: String,
    ptrace: bool,
    virtualize_cpuid: bool,
    virtualize_time: bool,
    strace_only: bool,
    gdbserver: bool,
    namespace_only: bool,
    choice: ProfileChoice,
    log: Vec<String>,
}

fn choose_auto_shared_with(
    path: &std::path::Path,
    needs: CpuProfile,
    libc_v3: bool,
    request: &AdmissionRequest<'_>,
    choose: impl FnOnce() -> Result<AutoChoice, String>,
) -> Result<AutoChoice, String> {
    let read = |path: &std::path::Path| -> Result<Option<AutoChoice>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "cannot read the verification pair's CPU profile decision {}: {error}",
                    path.display()
                ));
            }
        };
        let shared: SharedAutoChoice = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "the verification pair's CPU profile decision {} is malformed: {error}",
                path.display()
            )
        })?;
        let expected = SharedAutoChoice {
            schema: 1,
            needs,
            libc_v3,
            backend: request.backend.to_owned(),
            ptrace: request.ptrace,
            virtualize_cpuid: request.virtualize_cpuid,
            virtualize_time: request.virtualize_time,
            strace_only: request.strace_only,
            gdbserver: request.gdbserver,
            namespace_only: request.namespace_only,
            choice: shared.choice.clone(),
            log: shared.log.clone(),
        };
        if shared != expected {
            return Err(format!(
                "the verification pair's CPU profile decision {} was made for another program or request",
                path.display()
            ));
        }
        let plausible = match (shared.choice.profile, shared.choice.reason) {
            (CpuProfile::X86_64V3, ProfileReason::Declared | ProfileReason::Admitted) => true,
            (
                CpuProfile::X86_64V2,
                ProfileReason::Declared
                | ProfileReason::Hypervisor
                | ProfileReason::QualificationRefused
                | ProfileReason::QualificationUndecided
                | ProfileReason::RequestNotAdmissible,
            ) => needs != CpuProfile::X86_64V3,
            _ => false,
        };
        if !plausible {
            return Err(format!(
                "the verification pair's CPU profile decision {} doesn't hold a choice auto can make",
                path.display()
            ));
        }
        Ok(Some(AutoChoice {
            choice: shared.choice,
            log: shared.log,
        }))
    };
    if let Some(choice) = read(path)? {
        return Ok(choice);
    }
    let auto = choose()?;
    let shared = SharedAutoChoice {
        schema: 1,
        needs,
        libc_v3,
        backend: request.backend.to_owned(),
        ptrace: request.ptrace,
        virtualize_cpuid: request.virtualize_cpuid,
        virtualize_time: request.virtualize_time,
        strace_only: request.strace_only,
        gdbserver: request.gdbserver,
        namespace_only: request.namespace_only,
        choice: auto.choice,
        log: auto.log,
    };
    let bytes = serde_json::to_vec(&shared).expect("a shared CPU profile decision serializes");
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let publish = (|| -> std::io::Result<bool> {
        std::fs::write(&temporary, bytes)?;
        match std::fs::hard_link(&temporary, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    })();
    let _ = std::fs::remove_file(&temporary);
    match publish {
        Ok(_) => read(path)?.ok_or_else(|| {
            format!(
                "the verification pair's CPU profile decision {} vanished as it was published",
                path.display()
            )
        }),
        Err(error) => Err(format!(
            "cannot publish the verification pair's CPU profile decision {}: {error}",
            path.display()
        )),
    }
}

/// A line of the qualification's announcement as auto keeps it in the run's
/// log. The announcement is the line an explicit x86-64-v3 prints on stderr;
/// in the log its level says what "WARNING: " says there.
fn announcement_for_log(line: &str) -> String {
    let line = line.trim_end();
    line.strip_prefix("WARNING: ").unwrap_or(line).to_owned()
}

/// [`choose_auto`] with the host's answer as a parameter, for the tests. It
/// is asked only when `needs` is below x86-64-v3 and the request could carry
/// x86-64-v3.
fn choose_auto_with(
    needs: CpuProfile,
    libc_v3: bool,
    request: &AdmissionRequest<'_>,
    host: impl FnOnce() -> Result<AutoHost, String>,
) -> Result<AutoChoice, String> {
    let chose = |profile, reason, detail| ProfileChoice {
        profile,
        reason,
        detail,
    };
    if needs == CpuProfile::X86_64V3 {
        return Ok(AutoChoice {
            choice: chose(CpuProfile::X86_64V3, ProfileReason::Declared, None),
            log: Vec::new(),
        });
    }
    if libc_v3 && !request.guest_sees_host_cpuid() {
        return Ok(AutoChoice {
            choice: chose(
                CpuProfile::X86_64V3,
                ProfileReason::Declared,
                Some(LIBC_V3_DETAIL.to_owned()),
            ),
            log: Vec::new(),
        });
    }
    if let Err(why) = check_request(request) {
        let detail = if libc_v3 {
            format!("{LIBC_V3_DETAIL}; {why}")
        } else {
            why
        };
        return Ok(AutoChoice {
            choice: chose(
                CpuProfile::X86_64V2,
                ProfileReason::RequestNotAdmissible,
                Some(detail),
            ),
            log: Vec::new(),
        });
    }
    Ok(match host()? {
        AutoHost::Admitted { cached } => AutoChoice {
            choice: chose(
                CpuProfile::X86_64V3,
                ProfileReason::Admitted,
                Some(if cached { "decided-cached" } else { "measured" }.to_owned()),
            ),
            log: Vec::new(),
        },
        AutoHost::Hypervisor => AutoChoice {
            choice: chose(CpuProfile::X86_64V2, ProfileReason::Hypervisor, None),
            log: Vec::new(),
        },
        AutoHost::Refused { why, dynamic, .. } => AutoChoice {
            log: dynamic
                .then(|| {
                    format!(
                        "x86-64-v3 is unavailable for this run ({why}); running x86-64-v2. \
                         Name --cpu-profile to choose the profile."
                    )
                })
                .into_iter()
                .collect(),
            choice: chose(
                CpuProfile::X86_64V2,
                ProfileReason::QualificationRefused,
                Some(why),
            ),
        },
        AutoHost::Undecided { why } => AutoChoice {
            log: vec![format!(
                "x86-64-v3 undecided for this run ({why}); running x86-64-v2. \
                 Name --cpu-profile to choose the profile."
            )],
            choice: chose(
                CpuProfile::X86_64V2,
                ProfileReason::QualificationUndecided,
                Some(why),
            ),
        },
    })
}

/// The profile `hermit record start` records under `--cpu-profile auto`,
/// for a program whose declarations ask for `needs` ([`resolve_auto`])
/// and whose C library does or does not declare x86-64-v3 (`libc_v3`,
/// [`libc_needs_v3`]): always `declared`, so the recording does not
/// depend on the host -- `needs` itself, or x86-64-v3 with
/// [`LIBC_V3_DETAIL`] where only the C library declares it (a
/// recording always presents a virtual CPU,
/// [`record_or_replay_request`]). A declared x86-64-v3 is admitted
/// afterwards as an explicit one is, so a host that cannot carry it
/// refuses the recording by name instead of recording a guest its
/// own glibc refuses.
pub fn choose_record_auto(needs: CpuProfile, libc_v3: bool) -> AutoChoice {
    let (profile, detail) = if needs == CpuProfile::X86_64V3 {
        (needs, None)
    } else if libc_v3 {
        (CpuProfile::X86_64V3, Some(LIBC_V3_DETAIL.to_owned()))
    } else {
        (needs, None)
    };
    AutoChoice {
        choice: ProfileChoice {
            profile,
            reason: ProfileReason::Declared,
            detail,
        },
        log: Vec::new(),
    }
}

/// What [`AUTO_HOST_TEST_ENV`] forces: the hypervisor bit, or a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ForcedHost {
    Hypervisor,
    Refused {
        why: AdmissionRefusal,
        dynamic: bool,
    },
    Undecided {
        why: AdmissionRefusal,
    },
}

/// The host's answer for auto, measured: a forced refusal, whatever the host
/// reports; x86-64-v3 already admitted in this process; a hypervisor
/// (reported, or `forced`), without probing; a fixed check's refusal; or what
/// [`admit`] says, with the qualification's announcement sent to `announce`
/// rather than stderr.
fn measure_auto_host(
    request: &AdmissionRequest<'_>,
    forced: Option<ForcedHost>,
    announce: &mut dyn FnMut(&str),
) -> AutoHost {
    measure_auto_host_with(
        forced,
        || ADMITTED.get().is_some(),
        under_hypervisor,
        default_qualify_budget(),
        |started, remaining| {
            if let Err(why) = fixed_host_checks() {
                return AutoHost::Refused {
                    why,
                    dynamic: false,
                    undecided: false,
                };
            }
            match admit_announcing_to_within(request, announce, started, remaining) {
                Ok(qualified) => AutoHost::Admitted {
                    cached: qualified.cached,
                },
                Err(failure) => AutoHost::Refused {
                    why: failure.why,
                    dynamic: true,
                    undecided: failure.undecided,
                },
            }
        },
    )
}

/// [`measure_auto_host`] with this process's admission, the reported
/// hypervisor bit and the qualification as parameters, for the tests. A
/// forced refusal comes first, so that it stands on a host that reports a
/// hypervisor as well: it can only take x86-64-v3 away. A forced hypervisor
/// takes the same branch as a reported one, before the host is qualified.
fn measure_auto_host_with(
    forced: Option<ForcedHost>,
    admitted: impl FnOnce() -> bool,
    reported_hypervisor: impl FnOnce() -> bool,
    budget: std::time::Duration,
    mut qualify: impl FnMut(std::time::Instant, std::time::Duration) -> AutoHost,
) -> AutoHost {
    let forced_hypervisor = match forced {
        Some(ForcedHost::Refused { why, dynamic }) => {
            return AutoHost::Refused {
                why,
                dynamic,
                undecided: false,
            };
        }
        Some(ForcedHost::Undecided { why }) => return AutoHost::Undecided { why },
        Some(ForcedHost::Hypervisor) => true,
        None => false,
    };
    if admitted() {
        return AutoHost::Admitted { cached: true };
    }
    if forced_hypervisor || reported_hypervisor() {
        return AutoHost::Hypervisor;
    }
    // One bounded retry on an undecided (did-not-finish) outcome:
    // load may have passed. Still undecided becomes Undecided,
    // never a decided refusal and never pinned. ONE clock covers
    // both attempts: the retry gets only what remains of the
    // budget from the first attempt's start, and with nothing
    // remaining the first undecided answer stands.
    let started = std::time::Instant::now();
    let first = qualify(started, budget);
    let AutoHost::Refused { undecided, .. } = &first else {
        return first;
    };
    if !undecided {
        return first;
    }
    if started.elapsed() >= budget {
        let AutoHost::Refused { why, .. } = first else {
            unreachable!()
        };
        return AutoHost::Undecided { why };
    }
    match qualify(started, budget) {
        AutoHost::Refused {
            why,
            undecided: true,
            ..
        } => AutoHost::Undecided { why },
        other => other,
    }
}

/// What [`AUTO_HOST_TEST_ENV`] forces, if it is set. A forced hypervisor
/// takes the same branch as a reported one ([`measure_auto_host`]).
fn forced_auto_host() -> Result<Option<ForcedHost>, String> {
    forced_from(std::env::var_os(AUTO_HOST_TEST_ENV).as_deref())
}

/// What a value of [`AUTO_HOST_TEST_ENV`] forces.
fn forced_from(value: Option<&std::ffi::OsStr>) -> Result<Option<ForcedHost>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let refused = |dynamic| ForcedHost::Refused {
        why: format!("{AUTO_HOST_TEST_ENV}={} forced it", value.to_string_lossy()),
        dynamic,
    };
    match value.to_str() {
        Some("hypervisor") => Ok(Some(ForcedHost::Hypervisor)),
        Some("qualification-refused") => Ok(Some(refused(false))),
        Some("qualification-refused-dynamic") => Ok(Some(refused(true))),
        Some("qualification-undecided") => Ok(Some(ForcedHost::Undecided {
            why: format!(
                "{AUTO_HOST_TEST_ENV}=qualification-undecided forced it; \
                 the qualification did not finish"
            ),
        })),
        _ => Err(format!(
            "{AUTO_HOST_TEST_ENV}={value:?} is not hypervisor, qualification-refused, \
             qualification-refused-dynamic or qualification-undecided"
        )),
    }
}

/// Whether this host reports a hypervisor (CPUID leaf 1, ECX bit 31), where
/// auto presents x86-64-v2 without qualifying the host.
#[cfg(target_arch = "x86_64")]
pub fn under_hypervisor() -> bool {
    std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0
}

/// No x86 hypervisor bit exists on another architecture.
#[cfg(not(target_arch = "x86_64"))]
pub fn under_hypervisor() -> bool {
    false
}

/// Linux's version as (major, minor), from a `uname -r` release string.
pub fn kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Linux 5.16 is the first with the `ARCH_*_XCOMP_*` queries the profile
/// answers from the host; before it they return EINVAL.
pub fn check_kernel(release: &str) -> Result<(), AdmissionRefusal> {
    match kernel_version(release) {
        Some(version) if version >= (5, 16) => Ok(()),
        Some((major, minor)) => Err(format!(
            "Linux {major}.{minor} predates the 5.16 xstate queries the profile answers from"
        )),
        None => Err(format!("cannot read the kernel version from {release:?}")),
    }
}

/// A host CPUID reader, so tests can supply a host.
pub trait HostCpuid {
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4];
}

/// The CPUID instruction of the host this process runs on.
pub struct NativeCpuid;

#[cfg(target_arch = "x86_64")]
impl HostCpuid for NativeCpuid {
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let r = std::arch::x86_64::__cpuid_count(leaf, subleaf);
        [r.eax, r.ebx, r.ecx, r.edx]
    }
}

const REGISTER_NAMES: [&str; 4] = ["EAX", "EBX", "ECX", "EDX"];

/// The host checks that need only CPUID, in the order they are checked:
/// every advertised v3 feature bit natively, OSXSAVE, not a hybrid part, and
/// not an AMD part without XSAVEERPTR (where Linux runs `fnclex; emms; fildl`
/// before every FPU restore, a path no host here can exercise).
pub fn check_host_cpuid(
    host: &dyn HostCpuid,
    advertised: &[(u32, u32, usize, u32)],
) -> Result<(), AdmissionRefusal> {
    let max_basic = host.cpuid(0, 0)[0];
    let max_extended = host.cpuid(0x8000_0000, 0)[0];
    let mut missing = Vec::new();
    for &(leaf, subleaf, register, bits) in advertised {
        let supported = if leaf >= 0x8000_0000 {
            leaf <= max_extended
        } else {
            leaf <= max_basic
        };
        let native = if supported {
            host.cpuid(leaf, subleaf)[register]
        } else {
            0
        };
        let absent = bits & !native;
        for bit in 0..32 {
            if absent & (1 << bit) != 0 {
                missing.push(format!(
                    "leaf {leaf:#x}.{subleaf} {} bit {bit}",
                    REGISTER_NAMES[register]
                ));
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "the host lacks feature bits the profile advertises: {}",
            missing.join(", ")
        ));
    }
    if host.cpuid(1, 0)[2] & (1 << 27) == 0 {
        return Err("the host kernel has not enabled XSAVE (OSXSAVE is clear)".into());
    }
    if max_basic >= 7 && host.cpuid(7, 0)[3] & (1 << 15) != 0 {
        return Err(
            "this is a hybrid part (leaf 7 EDX bit 15), whose core types the qualification \
             would each have to sample"
                .into(),
        );
    }
    let vendor = host.cpuid(0, 0);
    let amd = vendor[1] == 0x6874_7541;
    let xsaveerptr = max_extended >= 0x8000_0008 && host.cpuid(0x8000_0008, 0)[1] & (1 << 2) != 0;
    if amd && !xsaveerptr {
        return Err(
            "this AMD part lacks XSAVEERPTR, so Linux runs `fnclex; emms; fildl` before every \
             FPU restore, which the qualification cannot exercise"
                .into(),
        );
    }
    Ok(())
}

/// The user-dynamic xstate component (AMX TILEDATA): Linux enables it in XCR0
/// while withholding process permission, so a permission request changes
/// process state and the three XCOMP answers differ.
#[cfg(target_arch = "x86_64")]
const XFEATURE_TILEDATA: u64 = 1 << 18;

#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_SUPP: libc::c_int = 0x1021;
#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_PERM: libc::c_int = 0x1022;
#[cfg(target_arch = "x86_64")]
const ARCH_REQ_XCOMP_PERM: libc::c_int = 0x1023;
#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_GUEST_PERM: libc::c_int = 0x1024;

#[cfg(target_arch = "x86_64")]
fn arch_prctl_mask(cmd: libc::c_int) -> Result<u64, AdmissionRefusal> {
    let mut mask = 0u64;
    // SAFETY: the GET commands write one u64 through the pointer.
    let rc = unsafe { libc::syscall(libc::SYS_arch_prctl, cmd, &mut mask as *mut u64) };
    if rc != 0 {
        return Err(format!(
            "arch_prctl({cmd:#x}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(mask)
}

/// Linux's XFEATURE_MAX as ARCH_REQ_XCOMP_PERM shows it: the first component
/// index it answers EINVAL for. Every index below must answer EOPNOTSUPP; an
/// index that is granted would mean a dynamic feature, which is refused
/// before this runs.
#[cfg(target_arch = "x86_64")]
fn xfeature_max() -> Result<u32, AdmissionRefusal> {
    for index in 0..64u64 {
        // SAFETY: the request takes the component index by value.
        let rc = unsafe { libc::syscall(libc::SYS_arch_prctl, ARCH_REQ_XCOMP_PERM, index) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        match (rc, errno) {
            (-1, Some(libc::EINVAL)) => return Ok(index as u32),
            (-1, Some(libc::EOPNOTSUPP)) => {}
            _ => {
                return Err(format!(
                    "ARCH_REQ_XCOMP_PERM for component {index} answered {rc} ({errno:?}), \
                     not EOPNOTSUPP or EINVAL"
                ));
            }
        }
    }
    Err("ARCH_REQ_XCOMP_PERM never answered EINVAL for indices 0-63".into())
}

/// The host facts a qualified v3 run binds.
#[cfg(target_arch = "x86_64")]
fn capture(probe: &xstate_probe::ProbeReport) -> Result<HostXstate, AdmissionRefusal> {
    let host = host_facts(probe.cases as u32, probe.forced_exit)?;
    if host.xcr0 != probe.xcr0 {
        return Err(format!(
            "XCR0 changed during admission ({:#x}, then {:#x})",
            probe.xcr0, host.xcr0
        ));
    }
    Ok(host)
}

/// This host's facts, with the qualification fields given rather than probed.
/// The caller has checked OSXSAVE.
#[cfg(target_arch = "x86_64")]
fn host_facts(probe_cases: u32, probe_forced_exit: bool) -> Result<HostXstate, AdmissionRefusal> {
    let host = NativeCpuid;
    let leaf0 = host.cpuid(0, 0);
    // SAFETY: XGETBV with ECX 0 is available because OSXSAVE was checked.
    let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
    let mut xsave_leaves = Vec::new();
    for subleaf in std::iter::once(0).chain(2..64) {
        if subleaf == 0 || xcr0 & (1 << subleaf) != 0 {
            let [eax, ebx, ecx, edx] = host.cpuid(0xd, subleaf);
            xsave_leaves.push([subleaf, eax, ebx, ecx, edx]);
        }
    }
    let xcomp_supp = arch_prctl_mask(ARCH_GET_XCOMP_SUPP)?;
    refuse_dynamic_features(xcr0, xcomp_supp)?;
    Ok(HostXstate {
        vendor: [leaf0[1], leaf0[3], leaf0[2]],
        signature: host.cpuid(1, 0)[0],
        xcr0,
        xsave_leaves,
        xcomp_supp,
        xcomp_perm: arch_prctl_mask(ARCH_GET_XCOMP_PERM)?,
        xcomp_guest_perm: arch_prctl_mask(ARCH_GET_XCOMP_GUEST_PERM)?,
        xfeature_max: xfeature_max()?,
        probe_cases,
        probe_forced_exit,
    })
}

/// A recording on the psABI x86-64-v2 table binds that table's digest;
/// replay refuses a recording whose digest is absent or not the one
/// this replayer computes, so a future table change cannot silently
/// replay it against a different CPU (the hole the legacy split
/// closes going forward). Legacy-table recordings carry no digest
/// and are not checked here.
pub fn check_recorded_table_digest(
    profile: CpuProfile,
    recorded_digest: Option<&str>,
) -> Result<(), CpuProfileRefusal> {
    let refuse = |why: String| CpuProfileRefusal::new(profile, why);
    let recorded_digest = recorded_digest.ok_or_else(|| {
        refuse("the recording names x86-64-v2 (psABI) but carries no CPUID table digest".into())
    })?;
    let config = detcore::Config {
        cpu_profile: profile,
        ..Default::default()
    };
    let digest = crate::record::hex_digest(&detcore::virtual_cpuid_digest(&config));
    if recorded_digest != digest.as_str() {
        return Err(refuse(format!(
            "the recording's CPUID table digest {recorded_digest:?} is not this replayer's \
             {digest}"
        )));
    }
    Ok(())
}

/// Refuses a v3 replay before the qualification probe runs when the recording
/// carries no host facts, when this host differs in one of the facts it bound
/// (the qualification itself aside), or when its CPUID table digest is not the
/// one this replayer computes from them. The probe costs seconds of CPU, and a
/// replay on a different CPU, or of an altered recording, needs none of it to
/// be refused. Returns the recorded facts.
#[cfg(target_arch = "x86_64")]
pub fn precheck_replay(
    profile: CpuProfile,
    recorded: Option<&HostXstate>,
    recorded_digest: Option<&str>,
) -> Result<HostXstate, CpuProfileRefusal> {
    check_record_or_replay(profile)?;
    let refuse = |why: String| CpuProfileRefusal::new(profile, why);
    let recorded = recorded.cloned().ok_or_else(|| {
        refuse("the recording names the profile but carries no host facts".into())
    })?;
    check_host_cpuid(&NativeCpuid, &detcore::v3_feature_words()).map_err(refuse)?;
    let xcr0 = fixed_host_checks().map_err(refuse)?;
    let host = host_facts(
        xstate_probe::expected_case_count(xcr0) as u32,
        under_hypervisor(),
    )
    .map_err(refuse)?;
    if let Some(fact) = first_difference(&recorded, &host) {
        return Err(refuse(format!(
            "this host differs from the recording's in {fact}, so the guest would see a \
             different CPU"
        )));
    }
    let config = detcore::Config {
        cpu_profile: profile,
        cpu_profile_host: Some(recorded.clone()),
        ..Default::default()
    };
    let digest = crate::record::hex_digest(&detcore::virtual_cpuid_digest(&config));
    if recorded_digest != Some(digest.as_str()) {
        return Err(refuse(format!(
            "the recording's CPUID table digest {recorded_digest:?} is not this replayer's \
             {digest}"
        )));
    }
    Ok(recorded)
}

/// This process's successful qualification. A run or recording qualifies
/// in the CLI process, before its container child is forked, so the child
/// reuses this result instead of probing again from inside the container,
/// whose CPU affinity can be one busy CPU. This is the one attempt
/// boundary for calibration reuse: one Hermit process, one
/// launch. Within one process it is pinned; across processes
/// only a decided verdict is shared per boot through the
/// decided cache, and the launch
/// guard still compares the stored host facts against the
/// configuration it admits, so a changed request refuses by name.
/// The facts it carries (XCR0, the CPUID bits, the kernel floor)
/// cannot change under a running process, which is why keeping
/// them for this process's life is safe.
static ADMITTED: std::sync::OnceLock<Qualification> = std::sync::OnceLock::new();

/// Host facts this process admitted from a recording. The recording's
/// process measured the XINUSE probe; replay rechecks every fixed host
/// fact and the recorded table, but load can't make it measure again.
static REPLAY_ADMITTED: std::sync::OnceLock<HostXstate> = std::sync::OnceLock::new();

/// Admit a v3 replay whose recorded facts [`precheck_replay`] has already
/// matched against this host. This runs the fixed kernel and CPUID checks
/// and sets the ptrace floating-point write ban, without running the probe
/// that the recording already passed.
/// Precheck and admit a recorded v3 run or replay.
pub fn admit_recorded_replay(
    request: &AdmissionRequest<'_>,
    profile: CpuProfile,
    recorded: Option<&HostXstate>,
    digest: Option<&str>,
) -> Result<HostXstate, CpuProfileRefusal> {
    let recorded = precheck_replay(profile, recorded, digest)?;
    admit_recorded(request, &recorded).map_err(|why| CpuProfileRefusal::new(profile, why))?;
    Ok(recorded)
}

pub fn cpu_table_digest(config: &detcore::Config) -> String {
    crate::record::hex_digest(&detcore::virtual_cpuid_digest(config))
}

pub(crate) fn admit_recorded(
    request: &AdmissionRequest<'_>,
    recorded: &HostXstate,
) -> Result<(), AdmissionRefusal> {
    admit_recorded_with(
        &REPLAY_ADMITTED,
        request,
        recorded,
        fixed_host_checks,
        safeptrace::forbid_fpu_register_writes,
    )
}

fn admit_recorded_with(
    cell: &std::sync::OnceLock<HostXstate>,
    request: &AdmissionRequest<'_>,
    recorded: &HostXstate,
    fixed_checks: impl FnOnce() -> Result<u64, AdmissionRefusal>,
    forbid_fpu_writes: impl FnOnce(),
) -> Result<(), AdmissionRefusal> {
    check_request(request)?;
    let xcr0 = fixed_checks()?;
    if xcr0 != recorded.xcr0 {
        return Err(format!(
            "this host differs from the recording's in XCR0 ({xcr0:#x}, recorded {:#x}), so the guest would see a different CPU",
            recorded.xcr0
        ));
    }
    forbid_fpu_writes();
    if cell.get_or_init(|| recorded.clone()) != recorded {
        return Err(
            "this process already admitted a recording with different host facts".to_owned(),
        );
    }
    Ok(())
}

/// Admits a v3 run on this host, or names why not. On success the probe report
/// and the host facts to bind are returned, and this process's ptrace
/// floating-point register writes are refused from then on. The request's own
/// refusals are checked every time; the host qualification runs once per
/// process.
pub fn admit(request: &AdmissionRequest<'_>) -> Result<Qualification, AdmissionRefusal> {
    admit_with(request, || {
        qualify_host_announcing(&mut |line: &str| eprint!("{line}"))
    })
    .map(|qualified| qualified.qualification)
    .map_err(|failure| failure.why)
}

/// [`admit`] with the qualification's announcement (that it takes
/// seconds; a decided verdict is then cached per boot) sent to `announce`
/// instead of stderr: auto, the default, leaves a run's stderr to
/// its guest and logs it.
pub fn admit_announcing_to(
    request: &AdmissionRequest<'_>,
    announce: &mut dyn FnMut(&str),
) -> Result<Qualification, AdmissionRefusal> {
    admit_announcing_to_within(
        request,
        announce,
        std::time::Instant::now(),
        default_qualify_budget(),
    )
    .map(|qualified| qualified.qualification)
    .map_err(|failure| failure.why)
}

/// The total lock-wait-plus-calibration budget one qualification
/// (retry included on the auto path) runs within.
#[cfg(target_arch = "x86_64")]
fn default_qualify_budget() -> std::time::Duration {
    xstate_probe::CALIBRATION_BUDGET
}

/// No qualification exists off x86-64, so no budget is spent.
#[cfg(not(target_arch = "x86_64"))]
fn default_qualify_budget() -> std::time::Duration {
    std::time::Duration::ZERO
}

/// [`admit_announcing_to`] within a total lock-wait-plus-
/// calibration budget, for the auto path's one-clock retry.
fn admit_announcing_to_within(
    request: &AdmissionRequest<'_>,
    announce: &mut dyn FnMut(&str),
    started: std::time::Instant,
    budget: std::time::Duration,
) -> Result<QualifiedHost, AdmissionFailure> {
    admit_with(request, || {
        qualify_host_announcing_within(announce, started, budget)
    })
}

/// [`admit`] for an x86-64-v3 that `--cpu-profile auto` resolved because the
/// program declares it: the qualification's announcement goes to `log`, as
/// auto keeps it ([`choose_auto`]), and never to stderr - a default
/// run's stderr is its guest's. Every run announces - its
/// measurement, or its decided-cache hit; a named x86-64-v3
/// still announces it on stderr ([`admit`]).
pub fn admit_into_log(
    request: &AdmissionRequest<'_>,
    log: &mut Vec<String>,
) -> Result<Qualification, AdmissionRefusal> {
    admit_announcing_to(request, &mut |line: &str| {
        log.push(announcement_for_log(line))
    })
}

/// [`admit`] with its host qualification as a parameter, so that a test can
/// admit without probing.
fn admit_with(
    request: &AdmissionRequest<'_>,
    qualify: impl FnOnce() -> Result<QualifiedHost, AdmissionFailure>,
) -> Result<QualifiedHost, AdmissionFailure> {
    check_request(request).map_err(AdmissionFailure::refused)?;
    if let Some(admitted) = ADMITTED.get() {
        // An admission already pinned in this process counts as
        // decided-cached in the manifest, as it always has.
        return Ok(QualifiedHost {
            qualification: admitted.clone(),
            cached: true,
        });
    }
    let qualified = qualify()?;
    // The qualification covers the XSTATE_BV a guest's own instructions
    // produce. A tracer write of its floating-point registers (PTRACE_SETFPREGS
    // or PTRACE_SETREGSET NT_X86_XSTATE) sets that header from the tracer's
    // buffer instead, which nothing checked, so it fails with EPERM. The flag
    // is process-wide and set before the container child is forked, so the
    // tracer inherits it. It is set before the admission becomes visible in
    // [`ADMITTED`], so an admitted launch always runs with it.
    safeptrace::forbid_fpu_register_writes();
    let mut pinned_here = false;
    let qualification = ADMITTED
        .get_or_init(|| {
            pinned_here = true;
            qualified.qualification
        })
        .clone();
    Ok(QualifiedHost {
        qualification,
        // Another thread's pin is a pinned admission like any other;
        // only the qualification this call pinned keeps its own
        // provenance.
        cached: if pinned_here { qualified.cached } else { true },
    })
}

fn facts_admitted(
    facts: &HostXstate,
    admitted: Option<&HostXstate>,
    replay: Option<&HostXstate>,
) -> bool {
    admitted == Some(facts) || replay == Some(facts)
}

/// Refuses a nondefault profile launch that this process did not admit.
/// Hermit's library launch functions call this before any backend starts.
/// Host mode requires its faulting proof and interception options; v3 also
/// requires exactly the host facts [`admit`] bound after qualification and
/// its floating-point register write ban.
pub fn refuse_unadmitted_launch(
    config: &detcore::Config,
    ptrace: bool,
) -> Result<(), CpuProfileRefusal> {
    if config.cpu_profile.is_default() {
        return Ok(());
    }
    let refuse = |why: &str| Err(CpuProfileRefusal::new(config.cpu_profile, why));
    if config.cpu_profile == CpuProfile::Auto {
        return refuse(
            "auto was not resolved to a named profile before launch (resolve_launch_auto)",
        );
    }
    if config.cpu_profile == CpuProfile::HostNoRdrand {
        // Library callers can configure the network engine directly, without
        // passing through RunOpts or its early artifact-creation guard.
        if config.network_trace.mode != detcore_model::network_trace::NetworkTraceMode::Off {
            check_record_or_replay(config.cpu_profile)?;
        }
        let request = AdmissionRequest {
            backend: if ptrace { "ptrace" } else { "non-ptrace" },
            ptrace,
            virtualize_cpuid: config.virtualize_cpuid,
            virtualize_time: config.virtualize_time,
            strace_only: false,
            gdbserver: config.gdbserver,
            namespace_only: false,
        };
        check_host_no_rdrand_request(&request)
            .map_err(|why| CpuProfileRefusal::new(config.cpu_profile, why))?;
        let cpu = config.cpu_profile_source.filter(|cpu| {
            HOST_NO_RDRAND_CPUS
                .get(*cpu)
                .is_some_and(|admitted| admitted.load(std::sync::atomic::Ordering::Acquire))
        });
        let Some(cpu) = cpu else {
            return refuse(
                "this process did not verify CPUID faulting on the configuration's source CPU; \
                 call admit_host_no_rdrand and retain its source in cpu_profile_source",
            );
        };
        return pin_host_cpuid_source(cpu)
            .map_err(|reason| CpuProfileRefusal::new(config.cpu_profile, reason));
    }
    if !ptrace {
        return refuse("only the ptrace backend is qualified");
    }
    if !config.virtualize_cpuid || config.gdbserver {
        return refuse("the launch does not virtualize CPUID, or serves a gdbserver");
    }
    let Some(facts) = &config.cpu_profile_host else {
        return refuse("the configuration carries no qualified host facts");
    };
    if ADMITTED.get().is_none() && REPLAY_ADMITTED.get().is_none() {
        return refuse("this process did not qualify the host");
    }
    if !facts_admitted(
        facts,
        ADMITTED.get().map(|(_, host)| host),
        REPLAY_ADMITTED.get(),
    ) {
        return refuse("the configuration's host facts are not the ones this process qualified");
    }
    if !safeptrace::fpu_register_writes_forbidden() {
        return refuse("ptrace floating-point register writes are not forbidden");
    }
    Ok(())
}

/// The host half of [`admit`], run once per process: the kernel, the
/// every-bit CPUID check, the dynamic-feature refusal, the probe and the host
/// facts. `hermit host-capabilities --cpu-profile x86-64-v3` runs it alone.
/// It measures for itself and neither reads nor writes the
/// decided cache or the calibration cache: the diagnostic command
/// always probes and calibrates fresh.
#[cfg(target_arch = "x86_64")]
pub fn qualify_host() -> Result<Qualification, AdmissionRefusal> {
    qualify_host_with(&crate::host_qualification::HostKey::current(), None, |_| {
        xstate_probe::qualify_fresh(xstate_probe::ProbeOptions::default())
            .map(ProbedReport::measured)
            .map_err(|why| AdmissionFailure::from_probe(why, false))
    })
    .map(|qualified| qualified.qualification)
    .map_err(|failure| failure.why)
}

/// [`admit`]'s host half: the same qualification, through the
/// decided-only cache ([`decided_probe`]), its announcement
/// sent to `announce`.
#[cfg(target_arch = "x86_64")]
fn qualify_host_announcing(
    announce: &mut dyn FnMut(&str),
) -> Result<QualifiedHost, AdmissionFailure> {
    qualify_host_announcing_within(
        announce,
        std::time::Instant::now(),
        default_qualify_budget(),
    )
}

/// [`qualify_host_announcing`] within a total budget, through
/// the decided-only cache ([`decided_probe`]).
#[cfg(target_arch = "x86_64")]
fn qualify_host_announcing_within(
    announce: &mut dyn FnMut(&str),
    started: std::time::Instant,
    budget: std::time::Duration,
) -> Result<QualifiedHost, AdmissionFailure> {
    let host = crate::host_qualification::HostKey::current();
    qualify_host_with(&host, Some((started, budget)), |xcr0| {
        decided_probe(&host, xcr0, announce, started, budget)
    })
}

/// [`admit`]'s host half on a non-x86-64 host: the x86-64-v3 profile
/// qualifies an x86 XSTATE probe, so no qualification exists here and
/// admission refuses by name (issue 5131).
#[cfg(not(target_arch = "x86_64"))]
fn qualify_host_announcing(
    announce: &mut dyn FnMut(&str),
) -> Result<QualifiedHost, AdmissionFailure> {
    qualify_host_announcing_within(
        announce,
        std::time::Instant::now(),
        default_qualify_budget(),
    )
}

#[cfg(not(target_arch = "x86_64"))]
fn qualify_host_announcing_within(
    _announce: &mut dyn FnMut(&str),
    _started: std::time::Instant,
    _budget: std::time::Duration,
) -> Result<QualifiedHost, AdmissionFailure> {
    Err(AdmissionFailure::refused(
        "host qualification for the x86-64-v3 CPU profile is not available \
         on this architecture (aarch64 has no x86 XSTATE probe)"
            .into(),
    ))
}

/// An FPU-reload instability refusal ([`xstate_probe::FPU_RELOAD_INSTABILITY`])
/// with the host's CPU signature and cpu0's microcode
/// revision named, as `host` read them. Which hosts show this instability is
/// a per-host fact that the CPU model and the kernel alone do not decide, so
/// the refusal names what it was measured on. A value the key could not read
/// is named "unknown". Every other refusal is returned unchanged.
#[cfg(target_arch = "x86_64")]
fn name_reload_refusal(
    reason: AdmissionRefusal,
    host: &crate::host_qualification::HostKey,
) -> AdmissionRefusal {
    if !reason.starts_with(xstate_probe::FPU_RELOAD_INSTABILITY) {
        return reason;
    }
    let known = |value: &str| match value {
        "" => "unknown".to_owned(),
        value => value.to_owned(),
    };
    format!(
        "{reason} (host CPU {}, microcode {} on cpu0)",
        known(&host.cpu),
        known(&host.microcode)
    )
}

/// [`qualify_host_with`]'s probe step: `probe`'s verdict for `xcr0`, its
/// refusal returned through [`name_reload_refusal`]. This is the one place
/// a refusal is named, for [`admit`]'s probe and the one of
/// `hermit host-capabilities` alike.
#[cfg(target_arch = "x86_64")]
fn probe_naming_host(
    host: &crate::host_qualification::HostKey,
    xcr0: u64,
    probe: impl FnOnce(u64) -> Result<ProbedReport, AdmissionFailure>,
) -> Result<ProbedReport, AdmissionFailure> {
    probe(xcr0).map_err(|failure| AdmissionFailure {
        why: name_reload_refusal(failure.why, host),
        ..failure
    })
}

/// The name of the KVM fixed-guest qualification's file in the host
/// qualification cache.
#[cfg(target_arch = "x86_64")]
const KVM_FIXED_CACHE_NAME: &str = "cpu-profile-x86-64-v3-kvm-fixed-xstate";

#[cfg(target_arch = "x86_64")]
fn kvm_fixed_cache_path() -> Option<std::path::PathBuf> {
    crate::host_qualification::default_path(KVM_FIXED_CACHE_NAME)
}

/// The KVM fixed-guest qualification's cache inputs besides the host key
/// (which binds kernel, boot, CPU, microcode and the Hermit binary): the
/// fixed guest layout the probe certifies. The IA32_XSS outcome is part of
/// the cached report itself and is host-derived, so the host key binds it.
#[cfg(target_arch = "x86_64")]
fn kvm_fixed_cache_inputs() -> String {
    format!(
        "fixed-guest xcr0={:#x} xsave_size={} xfeature_max={}",
        detcore_model::cpu_profile::FIXED_GUEST_XCR0,
        detcore_model::cpu_profile::FIXED_GUEST_XSAVE_SIZE,
        detcore_model::cpu_profile::FIXED_GUEST_XFEATURE_MAX,
    )
}

/// Whether a fixed-guest xstate measurement qualifies: the guest ran with
/// exactly the fixed XCR0 and every before/after comparison across the
/// probe's VM exits agreed. Anything else is a miss, never a pass.
#[cfg(target_arch = "x86_64")]
fn kvm_fixed_qualification_matches(
    report: &reverie_kvm::guest_probe::FixedXstateQualification,
) -> bool {
    report.guest_xcr0 == detcore_model::cpu_profile::FIXED_GUEST_XCR0
        && report.comparisons > 0
        && report.unstable == 0
}

/// Turns a completed fixed-guest xstate measurement into the admission
/// verdict its consumer sees: a stable report passes through, and any
/// other report is a named refusal, never a pass.
#[cfg(target_arch = "x86_64")]
fn ensure_kvm_fixed_qualification(
    report: reverie_kvm::guest_probe::FixedXstateQualification,
) -> Result<reverie_kvm::guest_probe::FixedXstateQualification, AdmissionRefusal> {
    if kvm_fixed_qualification_matches(&report) {
        Ok(report)
    } else {
        Err(format!(
            "the guest's XSAVE answers changed across a VM exit \
             ({} of {} comparisons unstable, guest XCR0 {:#x})",
            report.unstable, report.comparisons, report.guest_xcr0,
        ))
    }
}

/// Qualify the fixed KVM guest machine's xstate behavior on this host,
/// through the per-host cache: Reverie-KVM's in-guest probe records
/// XGETBV/XSAVE before and after forced VM exits (one trial reinstalling
/// the image through the signal-frame codec at the exit) and this returns
/// its measurement when every comparison is stable. This is evidence for
/// admission to consume; it admits nothing by itself, and
/// [`check_request`] still refuses x86-64-v3 on the KVM backend until the
/// admission slice lands.
#[cfg(target_arch = "x86_64")]
pub fn qualify_kvm_fixed_guest()
-> Result<reverie_kvm::guest_probe::FixedXstateQualification, AdmissionRefusal> {
    let path = if under_hypervisor() {
        None
    } else {
        kvm_fixed_cache_path()
    };
    kvm_fixed_probe_at(
        path.as_deref(),
        &crate::host_qualification::HostKey::current(),
        || {
            let report = reverie_kvm::guest_probe::qualify_fixed_guest_xstate()
                .map_err(|error| format!("the KVM fixed-guest xstate probe failed: {error}"))?;
            ensure_kvm_fixed_qualification(report)
        },
    )
}

/// [`qualify_kvm_fixed_guest`] with its cache path, host key and probe as
/// parameters, for the tests. Only a stable report is stored.
#[cfg(target_arch = "x86_64")]
fn kvm_fixed_probe_at(
    path: Option<&std::path::Path>,
    host: &crate::host_qualification::HostKey,
    probe: impl FnOnce() -> Result<reverie_kvm::guest_probe::FixedXstateQualification, AdmissionRefusal>,
) -> Result<reverie_kvm::guest_probe::FixedXstateQualification, AdmissionRefusal> {
    let Some(path) = path else {
        return probe();
    };
    let inputs = kvm_fixed_cache_inputs();
    let cached = || {
        crate::host_qualification::load::<reverie_kvm::guest_probe::FixedXstateQualification>(
            path, host, &inputs,
        )
        .filter(kvm_fixed_qualification_matches)
    };
    if let Some(report) = cached() {
        return Ok(report);
    }
    crate::host_qualification::locked(path, || {
        if let Some(report) = cached() {
            return Ok(report);
        }
        let report = probe()?;
        crate::host_qualification::store(path, host, &inputs, &report);
        Ok(report)
    })
}

/// The warning every fresh qualification measurement carries,
/// verbatim, shared by the production path and its test copy
/// so the two cannot drift.
#[cfg(target_arch = "x86_64")]
const QUALIFY_WARNING: &str = "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes seconds; \
     a decided verdict is cached for this boot and host, an undecided one is \
     measured again on every run.\n";

/// The warning when this host caches no decided verdict at
/// all (a hypervisor, an incomplete host identity, or no
/// cache location): the measurement repeats on every run,
/// and the text never claims a cache that does not exist.
#[cfg(target_arch = "x86_64")]
const QUALIFY_WARNING_NOT_CACHED: &str = "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes seconds; \
     no decided verdict is cached on this host, so it is \
     measured again on every run.\n";

/// The warning when this run's decided verdict could not be
/// stored at the cache path, so the next run measures again.
#[cfg(target_arch = "x86_64")]
fn qualify_warning_unwritable(path: &std::path::Path) -> String {
    format!(
        "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes seconds; \
         {} cannot be written, so it is measured again on every run.\n",
        path.display()
    )
}

/// Which warning a fresh measurement on the attempt with this
/// cache path carries: no path, an unwritable path, or the
/// cached-verdict text. Pure, so each case is pinned by test.
#[cfg(target_arch = "x86_64")]
fn qualify_warning(path: Option<&std::path::Path>) -> String {
    match path {
        None => QUALIFY_WARNING_NOT_CACHED.to_owned(),
        Some(path) if crate::host_qualification::writable(path) => QUALIFY_WARNING.to_owned(),
        Some(path) => qualify_warning_unwritable(path),
    }
}

/// The decided-only calibration verdict's file, beside the
/// probe lock in the coordination (runtime) directory: a
/// DELIBERATE, NAMED exemption from per-test cache isolation.
/// The lock is already host-level state shared by every test
/// process (that is why they queue); a decided verdict is
/// the same kind of state - one verdict per host per boot, the
/// same for every test - and sharing it is what collapses the
/// queue in the harness. The runtime directory is cleared at
/// reboot, so the file is per-boot by nature on top of the
/// boot id in its key. Tests of the cache's own behaviour set
/// their own private runtime directory.
#[cfg(target_arch = "x86_64")]
const DECIDED_CACHE_NAME: &str = "xinuse-probe-decided";

/// Process counts of decided-cache outcomes, so a miss is
/// counted, not only logged. Tests read the deltas.
#[cfg(target_arch = "x86_64")]
static DECIDED_CACHE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(target_arch = "x86_64")]
static DECIDED_CACHE_MISSES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(target_arch = "x86_64")]
static DECIDED_CACHE_STORE_FAILURES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// This process's decided-cache counts so far:
/// (hits, misses, store failures).
#[cfg(target_arch = "x86_64")]
pub(crate) fn decided_cache_counts() -> (usize, usize, usize) {
    (
        DECIDED_CACHE_HITS.load(std::sync::atomic::Ordering::SeqCst),
        DECIDED_CACHE_MISSES.load(std::sync::atomic::Ordering::SeqCst),
        DECIDED_CACHE_STORE_FAILURES.load(std::sync::atomic::Ordering::SeqCst),
    )
}

/// The CPU a stored verdict was measured on, re-read and
/// compared after load: a hit whose CPU is no longer allowed,
/// is tickless, or reads a different topology or microcode
/// identity is a named miss, never a reuse.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct MeasuredCpu {
    cpu: usize,
    identity: String,
}

/// The wall-age cap on a cached decided verdict: a verdict is
/// reused for at most this long after it was stored, on top of
/// the per-boot runtime directory and the boot id in the key.
/// One hour bounds within-boot staleness (a microcode reload or
/// live patch also changes key inputs, which are re-read live;
/// the cap covers anything the key cannot see). The store is
/// an atomic rename at decision time, so the file's mtime is
/// the decision time. A future mtime fails closed: it cannot
/// be a decision this boot made.
#[cfg(target_arch = "x86_64")]
const DECIDED_CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

#[cfg(target_arch = "x86_64")]
fn decided_age_expired(modified: std::time::SystemTime, now: std::time::SystemTime) -> bool {
    now.duration_since(modified)
        .map_or(true, |age| age > DECIDED_CACHE_MAX_AGE)
}

/// A calibration verdict stable enough to cache per boot: a
/// qualified report, or a decided refusal (a decided counter
/// disagreement, replayed as a named failure, or the
/// FPU-reload instability), each
/// with the CPU it was measured on. An undecided outcome is
/// never a DecidedVerdict.
///
/// Why a Qualified verdict may be cached (K3): the criterion
/// is the fixed checks pass, every matrix pair certifies, and
/// calibration decides only in near-exclusive windows against
/// the CPU's whole interrupt total - a stable XINUSE across
/// FPU reloads is a property of the hardware and kernel the
/// key binds, and the sampled windows only certify that the
/// measurement was valid. Empirical bound on a false pass:
/// tonight's refusing host refused 78 of 78 probes (0 false
/// passes, about 3.8% at 95% by the rule of three).
/// A dedicated measurement of the rate is still owed. The stored report
/// records its window evidence (calibration text, certified
/// pairs, counter reopens) for later audit.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
enum DecidedVerdict {
    Qualified(xstate_probe::ProbeReport, MeasuredCpu),
    Refused(String, MeasuredCpu),
}

#[cfg(target_arch = "x86_64")]
impl DecidedVerdict {
    fn measured_cpu(&self) -> &MeasuredCpu {
        match self {
            DecidedVerdict::Qualified(_, cpu) | DecidedVerdict::Refused(_, cpu) => cpu,
        }
    }

    /// This verdict as the probe result it stands in for. A
    /// reused refusal is MARKED as cached - never byte-identical
    /// to a fresh one - with the decided-cached marker the test
    /// harness accepts deliberately (a load-dependent reuse
    /// marker stays rejected there). The marker is for readers and
    /// the harness; admission's own provenance is the typed field
    /// its caller sets, never this suffix.
    fn into_result(
        self,
        boot_id: &str,
    ) -> Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal> {
        match self {
            DecidedVerdict::Qualified(mut report, _) => {
                report.calibration.push_str(" (decided-cached)");
                Ok(report)
            }
            DecidedVerdict::Refused(why, _) => Err(xstate_probe::ProbeRefusal::refused(format!(
                "{why} (decided-cached: boot {boot_id})"
            ))),
        }
    }
}

/// Whether a probe outcome may be stored, and as what: only a
/// decided refusal (a decided counter disagreement, replayed
/// as a named failure, or the FPU-reload instability) - and
/// never an undecided outcome, as its producer typed it.
/// `measured` names the
/// CPU the verdict was measured on.
#[cfg(target_arch = "x86_64")]
fn decided_verdict_of(
    result: &Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
    measured: MeasuredCpu,
) -> Option<DecidedVerdict> {
    match result {
        Ok(report) => Some(DecidedVerdict::Qualified(report.clone(), measured)),
        Err(why)
            if !why.is_undecided()
                && (xstate_probe::is_decided_calibration_refusal(why.why())
                    || why.why().starts_with(xstate_probe::FPU_RELOAD_INSTABILITY)) =>
        {
            Some(DecidedVerdict::Refused(why.why().to_owned(), measured))
        }
        Err(_) => None,
    }
}

/// A loaded verdict re-checked against the current facts: the
/// measured CPU is still usable and reads the same identity,
/// and a qualified report still describes this XCR0, these
/// options and this host. Any mismatch is a named miss string,
/// never a reuse.
#[cfg(target_arch = "x86_64")]
fn validate_decided_hit(
    verdict: &DecidedVerdict,
    xcr0: u64,
    options: &xstate_probe::ProbeOptions,
) -> Result<(), &'static str> {
    let measured = verdict.measured_cpu();
    if !xstate_probe::cpu_usable(measured.cpu) {
        return Err("measured cpu unusable");
    }
    if xstate_probe::cpu_identity(measured.cpu).as_deref() != Some(measured.identity.as_str()) {
        return Err("measured cpu identity changed");
    }
    // A loaded refusal is re-classified from its text, which is
    // all the stored form carries in this binary too: only a
    // still-decided text may stand in for measuring, so a decided
    // lead that gained the did-not-finish marker misses rather than
    // replaying.
    if let DecidedVerdict::Refused(why, _) = verdict
        && (xstate_probe::is_did_not_finish_refusal(why)
            || !(xstate_probe::is_decided_calibration_refusal(why)
                || why.starts_with(xstate_probe::FPU_RELOAD_INSTABILITY)))
    {
        return Err("loaded refusal is not decided");
    }
    if let DecidedVerdict::Qualified(report, measured) = verdict {
        if report.cpu != measured.cpu {
            return Err("report cpu disagrees with measured cpu");
        }
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let expected_pairs = (report.cells as u64)
            .checked_mul(u64::from(report.repetitions))
            .ok_or("report pair count overflows")?;
        if report.cells == 0
            || report.certified_pairs == 0
            || report.cells != xstate_probe::expected_cell_count(xcr0, report.cases)
            || report.certified_pairs != expected_pairs
        {
            return Err("report cell count is not the complete matrix");
        }
        if report.xcr0 != xcr0
            || report.repetitions != options.repetitions
            || report.forced_exit != options.forced_exit.unwrap_or(hypervisor)
            || report.cases != xstate_probe::expected_case_count(xcr0)
        {
            return Err("report does not describe this host");
        }
    }
    Ok(())
}

/// The decided cache's path for `host`, beside the probe lock
/// in the coordination directory, or `None` where reuse must
/// refuse: a missing boot id, microcode or CPU signature is no
/// identity to bind a verdict to, a hypervisor's snapshot or
/// migration can change the measured facts under one boot id,
/// and a forced or planted answer (the auto-host test seam)
/// neither reads nor writes the cache.
#[cfg(target_arch = "x86_64")]
fn decided_cache_eligible(
    host: &crate::host_qualification::HostKey,
    hypervisor: bool,
    forced: bool,
) -> bool {
    host_key_complete(host) && !hypervisor && !forced
}

#[cfg(target_arch = "x86_64")]
fn decided_cache_path(host: &crate::host_qualification::HostKey) -> Option<std::path::PathBuf> {
    decided_cache_path_reading(host, &|name| std::env::var_os(name))
}

/// The production wrapper with its environment reader injected,
/// so a test drives the wrapper itself - the very line the
/// seam regression rewired - without writing the process
/// environment.
#[cfg(target_arch = "x86_64")]
fn decided_cache_path_reading(
    host: &crate::host_qualification::HostKey,
    read: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    decided_cache_path_with(host, forced_answer_set(read))
}

/// Whether a forced answer is set, through an injected reader
/// so tests exercise the wiring without setting any
/// process-global environment (a set_var racing other tests'
/// env reads is undefined behaviour). The seam that counts is
/// the auto-host seam: any set value, malformed or empty,
/// means a forced answer is in play.
#[cfg(target_arch = "x86_64")]
fn forced_answer_set(read: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    read(AUTO_HOST_TEST_ENV).is_some()
}

/// [`decided_cache_path`] with the forced answer injected, so
/// tests exercise the forced answer without setting any
/// process-global environment (a set_var racing other tests'
/// env reads is undefined behaviour).
#[cfg(target_arch = "x86_64")]
fn decided_cache_path_with(
    host: &crate::host_qualification::HostKey,
    forced: bool,
) -> Option<std::path::PathBuf> {
    if !decided_cache_eligible(host, under_hypervisor(), forced) {
        return None;
    }
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    // Beside the probe lock in the coordination (runtime)
    // directory: the deliberate, named exemption from per-test
    // cache isolation. The lock is already host-level state
    // shared by every test process; a decided verdict is the
    // same kind of state, and sharing it is what collapses the
    // probe queue in the harness. The runtime directory is
    // cleared at reboot, per-boot by nature on top of the boot
    // id in the key.
    Some(
        crate::host_qualification::coordination_dir().join(decided_cache_file_name(
            uid,
            xstate_probe::calibration_digest::calibration_code_digest_prefix(),
        )),
    )
}

/// The decided verdict's file name for user `uid` and the probe
/// whose code digest starts with `probe`. It names the probe, not
/// the binary, as the calibration's does: the verdict is a host
/// property, and two builds of one probe must not each measure
/// it. They can decide differently on one boot, and then the same
/// case fails for calibration under one build and is skipped for
/// XINUSE under the other. A changed probe gets a new name, so it
/// never reads what an older probe decided.
#[cfg(target_arch = "x86_64")]
fn decided_cache_file_name(uid: u32, probe: &str) -> String {
    format!("hermit-{DECIDED_CACHE_NAME}-{uid}-{probe}.json")
}

/// The XINUSE probe for [`admit`], through the decided-only
/// per-boot cache: a decided verdict under a key binding every
/// verdict input is reused after re-validation; an undecided
/// outcome is measured on every attempt and never stored. The
/// cache is read before the probe lock and again under it
/// ([`xstate_probe::qualify_cached`]), so a queue collapses as
/// soon as the first holder decides. A miss of any kind probes
/// fresh, named in the log; only the calibration measurement
/// is reused - the fixed host checks in [`qualify_host_with`]
/// reran before this point.
#[cfg(target_arch = "x86_64")]
fn decided_probe(
    host: &crate::host_qualification::HostKey,
    xcr0: u64,
    announce: &mut dyn FnMut(&str),
    started: std::time::Instant,
    budget: std::time::Duration,
) -> Result<ProbedReport, AdmissionFailure> {
    let path = decided_cache_path(host);
    let announce_cell = std::cell::RefCell::new(announce);
    decided_probe_at(
        path.as_deref(),
        &DecidedSources {
            host: &crate::host_qualification::HostKey::current,
            facts: &|| {
                // SAFETY: XGETBV with ECX 0, as in `Layout::host`.
                let live_xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
                xstate_probe::decided_key_facts(live_xcr0, &xstate_probe::ProbeOptions::default())
            },
            facts_on: &|cpu| {
                xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
            },
        },
        xcr0,
        started,
        budget,
        &|line| {
            if let Ok(mut announce) = announce_cell.try_borrow_mut() {
                announce(line);
            }
        },
        |recheck, store, measure_announce| {
            xstate_probe::qualify_cached(
                xstate_probe::ProbeOptions {
                    started: Some(started),
                    ..xstate_probe::ProbeOptions::default()
                },
                budget,
                &xstate_probe::DecidedHooks {
                    recheck: &|| recheck(),
                    store,
                    announce: measure_announce,
                },
            )
        },
    )
}

/// The live host and key-facts readers a decided-cache lookup
/// and store re-read on every call, plantable in tests so a
/// changed component provably misses for the right reason.
#[cfg(target_arch = "x86_64")]
struct DecidedSources<'a> {
    host: &'a dyn Fn() -> crate::host_qualification::HostKey,
    facts: &'a dyn Fn() -> xstate_probe::DecidedKeyFacts,
    facts_on: &'a dyn Fn(usize) -> xstate_probe::DecidedKeyFacts,
}

/// Whether a stored refusal measured on one CPU may answer
/// for this attempt: the refusal text names no CPU, so reuse
/// is proven only where every allowed CPU is known and shares
/// the measured CPU's identity. Unknown or empty identity
/// sets never prove it.
#[cfg(target_arch = "x86_64")]
fn refusal_equivalence_proven(identity: &str, allowed: Option<&[String]>) -> bool {
    allowed.is_some_and(|identities| {
        !identities.is_empty() && identities.iter().all(|id| id == identity)
    })
}

#[cfg(target_arch = "x86_64")]
fn host_key_complete(host: &crate::host_qualification::HostKey) -> bool {
    !host.kernel_release.is_empty()
        && !host.boot_id.is_empty()
        && !host.cpu.is_empty()
        && !host.microcode.is_empty()
}

/// [`decided_probe`] with its cache path, host and facts
/// providers, and measurement as parameters, for the tests.
/// Every load and the store call the providers again, so a
/// hit after the lock wait is validated against the facts as
/// they stand then, and a stored entry is keyed by the facts
/// at store time - never a pre-wait snapshot. The one deadline
/// (`started` + `budget`) is checked before accepting a hit
/// and before returning any result. `measure` receives the
/// recheck and publication hooks a double-checked measurement
/// takes under its lock, and the announce to call only when
/// it will really measure.
#[cfg(target_arch = "x86_64")]
fn decided_probe_at(
    path: Option<&std::path::Path>,
    sources: &DecidedSources<'_>,
    xcr0: u64,
    started: std::time::Instant,
    budget: std::time::Duration,
    announce: &dyn Fn(&str),
    measure: impl FnOnce(
        &dyn Fn() -> Option<Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>>,
        &dyn Fn(
            Option<&xstate_probe::MeasuredFacts>,
            &Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
        ),
        &dyn Fn(),
    ) -> xstate_probe::CachedProbe,
) -> Result<ProbedReport, AdmissionFailure> {
    if let Some(forced) = xstate_probe::forced_probe_refusal() {
        return Err(AdmissionFailure::from_probe(forced, false));
    }
    let deadline_failure = || {
        AdmissionFailure::did_not_finish(format!(
            "the qualification {}: the budget is spent",
            xstate_probe::DID_NOT_FINISH_MARKER
        ))
    };
    let options = xstate_probe::ProbeOptions::default();
    let expired = |started: std::time::Instant| started.elapsed() > budget;
    if expired(started) {
        return Err(deadline_failure());
    }
    // The decided key: the live host with its binary identity
    // replaced by the explicit algorithm version constant, so
    // a binary without a GNU build id caches under the same
    // key and no fallback file identity is ever compared.
    let key_for = |host: &crate::host_qualification::HostKey| {
        let mut normalized = host.clone();
        normalized.hermit_binary = xstate_probe::DECIDED_CACHE_ALGORITHM_VERSION.to_owned();
        normalized
    };
    // The HostKey snapshot for this attempt. The probe itself
    // captures DecidedKeyFacts coherently on its measured CPU;
    // publication below compares both snapshots before storing.
    let snapshot_host = key_for(&(sources.host)());
    // The load outcome is named per call so tests can assert a
    // miss case without another test's increments satisfying it.
    let load = |path: &std::path::Path| -> Result<DecidedVerdict, &'static str> {
        if expired(started) {
            DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err("deadline expired");
        }
        let host = key_for(&(sources.host)());
        if !host_key_complete(&host) {
            DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err("host identity unreadable");
        }
        let facts = (sources.facts)();
        if !facts.usable() {
            DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err("key facts unreadable");
        }
        if let Ok(metadata) = std::fs::metadata(path)
            && let Ok(modified) = metadata.modified()
            && decided_age_expired(modified, std::time::SystemTime::now())
        {
            DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err("decided verdict older than wall-age cap");
        }
        let inputs = xstate_probe::decided_cache_inputs_from(&facts);
        match crate::host_qualification::load_checked::<DecidedVerdict>(path, &host, &inputs) {
            Ok(verdict) => {
                let measured_facts = (sources.facts_on)(verdict.measured_cpu().cpu);
                let coherent = if !measured_facts.usable() {
                    Err("measured cpu facts unreadable")
                } else if measured_facts.xcr0 != xcr0 {
                    Err("measured cpu xcr0 moved")
                } else if xstate_probe::decided_cache_inputs_from(&measured_facts) != inputs {
                    Err("measured cpu facts moved")
                } else if let DecidedVerdict::Refused(_, measured) = &verdict
                    && !refusal_equivalence_proven(
                        &measured.identity,
                        xstate_probe::allowed_cpu_identities().as_deref(),
                    )
                {
                    Err("refusal cpu equivalence unproven")
                } else {
                    validate_decided_hit(&verdict, measured_facts.xcr0, &options)
                };
                match coherent {
                    Ok(()) => {
                        if expired(started) {
                            DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            return Err("deadline expired");
                        }
                        DECIDED_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(verdict)
                    }
                    Err(why) => {
                        DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Err(why)
                    }
                }
            }
            Err(miss) => {
                DECIDED_CACHE_MISSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(miss.name())
            }
        }
    };
    if let Some(path) = path {
        let loaded = load(path);
        if let Err(why) = &loaded {
            tracing::info!("xinuse probe: decided cache miss ({why})");
            announce(&format!(
                "x86-64-v3 qualification: decided cache miss ({why})\n"
            ));
        }
        if let Ok(verdict) = loaded {
            if expired(started) {
                return Err(deadline_failure());
            }
            announce("x86-64-v3 qualification: decided-cached\n");
            return verdict
                .into_result(&key_for(&(sources.host)()).boot_id)
                .map(|report| ProbedReport {
                    report,
                    cached: true,
                })
                .map_err(|why| AdmissionFailure::from_probe(why, true));
        }
    } else {
        tracing::info!("xinuse probe: decided cache miss (no identity)");
    }
    // Publication, called under the probe lock by production.
    // The probe captured its key facts coherently on the CPU it
    // measured; publication re-reads that CPU and the HostKey
    // and stores only if neither moved.
    let store_failed = std::cell::Cell::new(false);
    let store_skipped = std::cell::Cell::new(false);
    let store: xstate_probe::DecidedStore<'_> = &|measured, result| {
        // No publication after the deadline: a result this
        // caller will report as undecided is never stored for
        // later runs either.
        if expired(started) {
            return;
        }
        // Filter first: an outcome that will not store does no
        // identity work under the lock.
        if decided_verdict_of(
            result,
            MeasuredCpu {
                cpu: 0,
                identity: String::new(),
            },
        )
        .is_none()
        {
            return;
        }
        let Some(path) = path else { return };
        let Some(measured) = measured else { return };
        if !measured.facts.usable() || measured.facts.xcr0 != xcr0 {
            store_skipped.set(true);
            return;
        }
        if let Ok(report) = result
            && report.cpu != measured.cpu
        {
            store_skipped.set(true);
            return;
        }
        let host = key_for(&(sources.host)());
        if !host_key_complete(&host) || host != snapshot_host {
            tracing::info!("xinuse probe: decided cache store skipped (facts moved)");
            store_skipped.set(true);
            return;
        }
        let current_facts = (sources.facts_on)(measured.cpu);
        let measured_inputs = xstate_probe::decided_cache_inputs_from(&measured.facts);
        if !current_facts.usable()
            || xstate_probe::decided_cache_inputs_from(&current_facts) != measured_inputs
        {
            tracing::info!("xinuse probe: decided cache store skipped (facts moved)");
            store_skipped.set(true);
            return;
        }
        // The identity captured at measurement time, not a
        // fresh read at publication: a change since the
        // measurement is a moved-facts skip.
        let Some(identity) = measured.identity.clone() else {
            store_skipped.set(true);
            return;
        };
        if xstate_probe::cpu_identity(measured.cpu).as_deref() != Some(identity.as_str()) {
            tracing::info!("xinuse probe: decided cache store skipped (facts moved)");
            store_skipped.set(true);
            return;
        }
        if result.is_err()
            && !refusal_equivalence_proven(
                &identity,
                xstate_probe::allowed_cpu_identities().as_deref(),
            )
        {
            store_skipped.set(true);
            return;
        }
        let verdict = decided_verdict_of(
            result,
            MeasuredCpu {
                cpu: measured.cpu,
                identity,
            },
        );
        if expired(started) {
            return;
        }
        if let Some(verdict) = verdict
            && !crate::host_qualification::store(path, &host, &measured_inputs, &verdict)
        {
            tracing::info!("xinuse probe: decided cache store failed");
            DECIDED_CACHE_STORE_FAILURES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store_failed.set(true);
        }
    };
    // The warning may only promise caching when a store can
    // plausibly happen: a path, a complete host key and usable
    // key facts, checked with the same tests the load uses.
    let store_plausible =
        path.is_some() && host_key_complete(&snapshot_host) && (sources.facts)().usable();
    let measured = measure(
        &|| match path.map(load) {
            Some(Ok(verdict)) => Some(verdict.into_result(&key_for(&(sources.host)()).boot_id)),
            Some(Err(why)) => {
                tracing::info!("xinuse probe: decided cache miss ({why})");
                None
            }
            None => None,
        },
        store,
        &|| {
            if store_plausible {
                announce(&qualify_warning(path))
            } else {
                announce(QUALIFY_WARNING_NOT_CACHED)
            }
        },
    );
    if store_failed.get()
        && let Some(path) = path
    {
        announce(&qualify_warning_unwritable(path));
    }
    if store_skipped.get() {
        announce("x86-64-v3 qualification: decided verdict not cached (store skipped)\n");
    }
    let (hits, misses, store_failures) = decided_cache_counts();
    tracing::debug!(
        "xinuse probe: decided cache counts hits={hits} misses={misses} store_failures={store_failures}"
    );
    if expired(started) {
        return Err(deadline_failure());
    }
    // The under-lock recheck may have supplied this verdict; the
    // probe says so as a field, where this used to read a suffix
    // off the calibration sentence.
    if measured.cached && measured.result.is_ok() {
        announce("x86-64-v3 qualification: decided-cached\n");
    }
    measured
        .result
        .map(|report| ProbedReport {
            report,
            cached: measured.cached,
        })
        .map_err(|why| AdmissionFailure::from_probe(why, measured.cached))
}

/// The fresh-measurement step with its probe as a parameter, for the tests.
/// A refusal is the probe's own text; [`probe_naming_host`] names
/// the host on it.
#[cfg(all(target_arch = "x86_64", test))]
fn fresh_probe_with(
    warn: &mut dyn FnMut(&str),
    probe: impl FnOnce() -> Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
) -> Result<ProbedReport, AdmissionFailure> {
    // The refuse-only probe test seam answers first, so nothing
    // measured-or-forced is ever mistaken for this attempt's verdict.
    if let Some(forced) = xstate_probe::forced_probe_refusal() {
        return Err(AdmissionFailure::from_probe(forced, false));
    }
    warn(QUALIFY_WARNING);
    probe()
        .map(ProbedReport::measured)
        .map_err(|why| AdmissionFailure::from_probe(why, false))
}

/// [`qualify_host`] with this host's key and the XINUSE probe as parameters,
/// given XCR0: the kernel, the every-bit CPUID check and the dynamic-feature
/// refusal run every time, the probe's refusal names `host`
/// ([`probe_naming_host`]), and the host facts are captured from this host
/// every time.
#[cfg(target_arch = "x86_64")]
fn qualify_host_with(
    host: &crate::host_qualification::HostKey,
    deadline: Option<(std::time::Instant, std::time::Duration)>,
    probe: impl FnOnce(u64) -> Result<ProbedReport, AdmissionFailure>,
) -> Result<QualifiedHost, AdmissionFailure> {
    let deadline_refusal = || {
        AdmissionFailure::did_not_finish(format!(
            "the qualification {}: the budget is spent",
            xstate_probe::DID_NOT_FINISH_MARKER
        ))
    };
    let past_deadline = |deadline: Option<(std::time::Instant, std::time::Duration)>| {
        deadline.is_some_and(|(started, budget)| started.elapsed() > budget)
    };
    if past_deadline(deadline) {
        return Err(deadline_refusal());
    }
    let xcr0 = match fixed_host_checks() {
        Ok(xcr0) => xcr0,
        Err(why) if past_deadline(deadline) => {
            tracing::debug!("late fixed-check error past deadline: {why}");
            return Err(deadline_refusal());
        }
        Err(why) => return Err(AdmissionFailure::refused(why)),
    };
    // The refuse-only XCR0 test seam, before any cached probe report can
    // stand in for measuring (see `xstate_probe::XCR0_EXTRA_TEST_ENV`).
    if let Err(why) = xstate_probe::check_forced_extra_bits(xcr0) {
        if past_deadline(deadline) {
            return Err(deadline_refusal());
        }
        return Err(AdmissionFailure::from_probe(why, false));
    }
    let probe = match probe_naming_host(host, xcr0, probe) {
        Ok(probe) => probe,
        Err(why) if past_deadline(deadline) => {
            tracing::debug!("late probe error past deadline: {}", why.why);
            return Err(deadline_refusal());
        }
        Err(why) => return Err(why),
    };
    let facts = match capture(&probe.report) {
        Ok(facts) => facts,
        Err(why) if past_deadline(deadline) => {
            tracing::debug!("late capture error past deadline: {why}");
            return Err(deadline_refusal());
        }
        Err(why) => return Err(AdmissionFailure::refused(why)),
    };
    if past_deadline(deadline) {
        return Err(deadline_refusal());
    }
    Ok(QualifiedHost {
        qualification: (probe.report, facts),
        cached: probe.cached,
    })
}

/// The qualification's checks of fixed host facts, which give the same answer
/// on every run of one boot: the kernel, the every-bit CPUID check and the
/// dynamic-feature refusal. Returns XCR0.
#[cfg(target_arch = "x86_64")]
fn fixed_host_checks() -> Result<u64, AdmissionRefusal> {
    let release = nix::sys::utsname::uname()
        .map_err(|e| format!("uname failed: {e}"))?
        .release()
        .to_string_lossy()
        .into_owned();
    check_kernel(&release)?;
    check_host_cpuid(&NativeCpuid, &detcore::v3_feature_words())?;
    // SAFETY: OSXSAVE was checked above.
    let xcr0 = unsafe { std::arch::x86_64::_xgetbv(0) };
    refuse_dynamic_features(xcr0, 0)?;
    Ok(xcr0)
}

/// No x86-64 qualification exists on another architecture
/// ([`qualify_host_announcing`]).
#[cfg(not(target_arch = "x86_64"))]
fn fixed_host_checks() -> Result<u64, AdmissionRefusal> {
    qualify_host_announcing(&mut |_| {})
        .map(|_| 0)
        .map_err(|failure| failure.why)
}

/// Refuses a host with a user-dynamic xstate feature (AMX TILEDATA, bit 18) in
/// XCR0 or in ARCH_GET_XCOMP_SUPP: a guest's permission request for it changes
/// process state, which the profile cannot bind.
#[cfg(target_arch = "x86_64")]
fn refuse_dynamic_features(xcr0: u64, xcomp_supp: u64) -> Result<(), AdmissionRefusal> {
    if (xcr0 | xcomp_supp) & XFEATURE_TILEDATA != 0 {
        return Err(
            "the host has a user-dynamic xstate feature (AMX TILEDATA), whose permission \
             requests change process state"
                .into(),
        );
    }
    Ok(())
}

/// CPUID faulting is an x86 feature, so other architectures refuse the host
/// profile.
#[cfg(not(target_arch = "x86_64"))]
pub fn qualify_host_no_rdrand() -> Result<(), AdmissionRefusal> {
    Err(non_x86_refusal())
}

#[cfg(not(target_arch = "x86_64"))]
fn native_cpuid_faulting_vm_pointer() -> Option<String> {
    None
}

/// The v3 profile binds x86 XSTATE facts, so other architectures refuse it.
#[cfg(not(target_arch = "x86_64"))]
pub fn precheck_replay(
    profile: CpuProfile,
    _recorded: Option<&HostXstate>,
    _recorded_digest: Option<&str>,
) -> Result<HostXstate, CpuProfileRefusal> {
    check_record_or_replay(profile)?;
    Err(CpuProfileRefusal::new(profile, non_x86_refusal()))
}

/// The v3 profile binds x86 XSTATE facts, so other architectures refuse it.
#[cfg(not(target_arch = "x86_64"))]
pub fn qualify_host() -> Result<Qualification, AdmissionRefusal> {
    Err(non_x86_refusal())
}

/// Why a nondefault profile is refused off x86: both describe x86 CPUs.
#[cfg(not(target_arch = "x86_64"))]
fn non_x86_refusal() -> AdmissionRefusal {
    format!(
        "the nondefault CPU profiles describe x86-64 CPUs, and this host is {}",
        std::env::consts::ARCH
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    #[test]
    fn the_fixed_kvm_machine_agrees_across_crates() {
        // The fixed guest machine is necessarily spelled in several
        // crates (Detcore's presented facts, the KVM vCPU's installed
        // XCR0, and the signal frames the backend builds). This is the
        // one test that links all of them, so none can drift alone.
        assert_eq!(
            detcore_model::cpu_profile::FIXED_GUEST_XCR0,
            reverie_kvm::FIXED_GUEST_XCR0
        );
        assert_eq!(
            detcore_model::cpu_profile::FIXED_GUEST_XCR0,
            reverie_kvm::FIXED_XFEATURES
        );
        assert_eq!(
            detcore_model::cpu_profile::FIXED_GUEST_XSAVE_SIZE as usize,
            reverie_kvm::XSAVE_SIZE
        );
    }

    /// Serializes every test that drives the decided cache, so
    /// process-global counter deltas are read under one lock and
    /// cannot be satisfied by another test's increments.
    fn decided_cache_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// This host's live XCR0, as the probe's layout reads it:
    /// cache tests that re-read key facts on a pinned CPU must
    /// use the live value, not a planted one.
    fn live_xcr0() -> u64 {
        xstate_probe::Layout::host().unwrap().xcr0
    }

    /// A report the default probe could produce for `xcr0`.
    fn probe_report(xcr0: u64) -> xstate_probe::ProbeReport {
        let cases = xstate_probe::expected_case_count(xcr0);
        let repetitions = xstate_probe::ProbeOptions::default().repetitions;
        xstate_probe::ProbeReport {
            cpu: 3,
            xcr0,
            cases,
            cells: cases * 12,
            repetitions,
            certified_pairs: (cases * 12) as u64 * u64::from(repetitions),
            forced_exit: false,
            reload_bound: 0,
            cpuid_min_cycles: 0,
            calibration: "cached".into(),
            retried_references: 0,
            retried_reloads: 0,
            retried_exits: 0,
            counter_reopens: 0,
        }
    }

    fn cache_host() -> crate::host_qualification::HostKey {
        crate::host_qualification::HostKey {
            kernel_release: "7.1.3".into(),
            boot_id: "boot-a".into(),
            cpu: "AuthenticAMD family 0x1a model 0x11 stepping 0x0".into(),
            microcode: "0xb101054".into(),
            hermit_binary: "64768:123:456:789.0".into(),
        }
    }

    /// An FPU-reload instability refusal names the host's
    /// CPU signature and cpu0's microcode, as literal text; an unread value
    /// is "unknown"; every other refusal family comes back unchanged.
    #[test]
    fn an_fpu_reload_refusal_names_the_host_cpu_and_microcode() {
        const RELOAD: &str =
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7";
        // cache_host(): AuthenticAMD family 0x1a model 0x11 stepping 0x0, microcode 0xb101054.
        const NAMED: &str = " (host CPU AuthenticAMD family 0x1a model 0x11 stepping 0x0, \
                             microcode 0xb101054 on cpu0)";
        let detailed = format!("{RELOAD}, first difference at save-area byte 512");
        for (reason, want) in [
            (RELOAD.to_owned(), format!("{RELOAD}{NAMED}")),
            (detailed.clone(), format!("{detailed}{NAMED}")),
        ] {
            assert_eq!(
                name_reload_refusal(reason.clone(), &cache_host()),
                want,
                "{reason}"
            );
        }

        let mut unread = cache_host();
        unread.cpu = String::new();
        unread.microcode = String::new();
        assert_eq!(
            name_reload_refusal(RELOAD.into(), &unread),
            format!("{RELOAD} (host CPU unknown, microcode unknown on cpu0)"),
            "an unread value is named unknown, never left out"
        );

        for other in [
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7)",
            "XINUSE is not stable across repetitions: the reference image changed",
            "XINUSE is not stable across a hypervisor exit: XSTATE_BV 0x2e5 against 0x2e7",
            "the interrupt-counter calibration on CPU 3 did not finish",
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7) \
             (planted suffix)",
        ] {
            assert_eq!(
                name_reload_refusal(other.into(), &cache_host()),
                other,
                "{other} is returned unchanged"
            );
        }
    }

    /// Admission names the host on an FPU-reload refusal exactly once;
    /// this probe-step test measures through its own planted probe
    /// each time (the decided cache sits in the production caller).
    #[test]
    fn the_probe_step_names_the_host_on_every_measurement() {
        const RELOAD: &str =
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7";
        // cache_host()'s CPU signature and microcode, as the naming writes them.
        let named = format!(
            "{RELOAD} (host CPU AuthenticAMD family 0x1a model 0x11 stepping 0x0, \
             microcode 0xb101054 on cpu0)"
        );
        let through_fresh =
            |answer: Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>| {
                let mut ran = false;
                let result = probe_naming_host(&cache_host(), 0x2e7, |_xcr0| {
                    fresh_probe_with(&mut |_| {}, || {
                        ran = true;
                        answer
                    })
                });
                (result, ran)
            };
        let (result, ran) = through_fresh(Err(xstate_probe::ProbeRefusal::refused(RELOAD)));
        assert_eq!(
            result,
            Err(AdmissionFailure::refused(named.clone())),
            "a measured refusal is named once"
        );
        assert!(ran, "the first admission measures");
        let (result, ran) = through_fresh(Ok(probe_report(0x2e7)));
        assert_eq!(
            result,
            Ok(ProbedReport::measured(probe_report(0x2e7))),
            "the second admission measures again and can pass"
        );
        assert!(ran, "no verdict may stand in for measuring");

        let fresh = probe_naming_host(&cache_host(), 0x2e7, |_| {
            Err(AdmissionFailure::refused(RELOAD.to_owned()))
        });
        assert_eq!(
            fresh,
            Err(AdmissionFailure::refused(named)),
            "the uncached probe is named the same way"
        );
        assert_eq!(
            probe_naming_host(&cache_host(), 0x2e7, |xcr0| {
                Ok(ProbedReport::measured(probe_report(xcr0)))
            }),
            Ok(ProbedReport::measured(probe_report(0x2e7))),
            "a pass is returned as is"
        );
    }

    /// The qualification warning names this host's cache by
    /// case: no cache path, an unwritable path, or the
    /// cached-verdict text. The production probe announces
    /// the case matching its attempt's path, and a store
    /// failure after the measurement announces the
    /// unwritable case as a second line.
    #[test]
    fn the_qualification_warning_names_this_hosts_cache() {
        assert_eq!(qualify_warning(None), QUALIFY_WARNING_NOT_CACHED);
        let dir = tempfile::TempDir::new().expect("dir");
        let wanted = dir.path().join("v.json");
        assert_eq!(qualify_warning(Some(&wanted)), QUALIFY_WARNING);
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").expect("file");
        let blocked = file.join("v.json");
        let unwritable = qualify_warning(Some(&blocked));
        assert!(
            unwritable.contains("measured again on every run")
                && unwritable.contains(&blocked.display().to_string()),
            "{unwritable:?}"
        );
        // Production: an attempt with no cache path announces
        // the not-cached text, verbatim, through the probe.
        let host = cache_host();
        let xcr0 = live_xcr0();
        let warnings = std::cell::RefCell::new(Vec::new());
        let decided = decided_probe_at(
            None,
            &DecidedSources {
                host: &|| host.clone(),
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|text| warnings.borrow_mut().push(text.to_owned()),
            |_, _, measure_announce| {
                measure_announce();
                xstate_probe::CachedProbe::measured(Err(xstate_probe::ProbeRefusal::refused(
                    "counter unstable",
                )))
            },
        );
        assert!(decided.is_err());
        assert_eq!(
            warnings.borrow().as_slice(),
            [QUALIFY_WARNING_NOT_CACHED.to_owned()]
        );
    }

    /// Without a cache directory every admission measures, and
    /// says so. No verdict from the first admission may stand in
    /// for the second, even though both pass.
    #[test]
    fn without_a_cache_directory_every_admission_measures() {
        let host = cache_host();
        let xcr0 = live_xcr0();
        let measures = std::cell::Cell::new(0usize);
        for _ in 0..2 {
            let warnings = std::cell::RefCell::new(Vec::new());
            let decided = decided_probe_at(
                None,
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| {
                        xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                std::time::Duration::from_secs(30),
                &|text| warnings.borrow_mut().push(text.to_owned()),
                |_, _, measure_announce| {
                    measure_announce();
                    measures.set(measures.get() + 1);
                    xstate_probe::CachedProbe::measured(Ok(probe_report(xcr0)))
                },
            );
            assert_eq!(decided, Ok(ProbedReport::measured(probe_report(xcr0))));
            assert_eq!(
                warnings.borrow().as_slice(),
                [QUALIFY_WARNING_NOT_CACHED.to_owned()],
                "each admission says it measures again"
            );
        }
        assert_eq!(measures.get(), 2, "every admission measures");
    }

    /// The auto answer is pinned at first use for the process -
    /// a decided dynamic refusal included - through the production
    /// pin path: a second answer never replaces it. An undecided
    /// answer through the same path also stands, even when the
    /// next measure would find a cached admission.
    #[test]
    fn a_dynamic_auto_refusal_is_pinned_for_the_process() {
        let cell = std::sync::OnceLock::new();
        let measures = std::cell::Cell::new(0usize);
        let dynamic = AutoHost::Refused {
            why: "planted dynamic refusal".to_owned(),
            dynamic: true,
            undecided: false,
        };
        let first = pinned_auto_host(&cell, || {
            measures.set(measures.get() + 1);
            dynamic.clone()
        });
        let second = pinned_auto_host(&cell, || {
            measures.set(measures.get() + 1);
            AutoHost::Admitted { cached: false }
        });
        assert_eq!(first, dynamic);
        assert_eq!(second, dynamic, "the pinned answer stands");
        assert_eq!(measures.get(), 1, "measured once per process");
        assert_eq!(cell.get(), Some(&dynamic));

        let cell = std::sync::OnceLock::new();
        let measures = std::cell::Cell::new(0usize);
        let undecided = AutoHost::Undecided {
            why: "planted undecided".to_owned(),
        };
        assert_eq!(
            pinned_auto_host(&cell, || {
                measures.set(measures.get() + 1);
                undecided.clone()
            }),
            undecided
        );
        assert_eq!(
            pinned_auto_host(&cell, || {
                measures.set(measures.get() + 1);
                AutoHost::Admitted { cached: true }
            }),
            undecided,
            "a cached admission arriving later can't change this process"
        );
        assert_eq!(measures.get(), 1, "undecided is measured once");
        assert_eq!(cell.get(), Some(&undecided));
    }

    /// An undecided (did-not-finish) qualification retries once:
    /// admit on the retry, a decided refusal on the retry stands,
    /// and still-undecided becomes Undecided - never a refusal.
    #[test]
    fn an_undecided_qualification_retries_once_then_stays_undecided() {
        // Deliberately reworded: no did-not-finish marker anywhere,
        // so only the producer's field can make this retry.
        let dnf = || AutoHost::Refused {
            why: "the interrupt-counter calibration on CPU 2 reached \
                  no verdict in 20 windows"
                .into(),
            dynamic: true,
            undecided: true,
        };
        let calls = std::cell::Cell::new(0usize);
        let budgets = std::cell::RefCell::new(Vec::new());
        let sequence = |answers: Vec<AutoHost>| {
            calls.set(0);
            budgets.borrow_mut().clear();
            let answers = std::cell::RefCell::new(answers.into_iter());
            measure_auto_host_with(
                None,
                || false,
                || false,
                default_qualify_budget(),
                |started, budget| {
                    budgets.borrow_mut().push((started, budget));
                    calls.set(calls.get() + 1);
                    answers.borrow_mut().next().expect("qualified too often")
                },
            )
        };
        assert_eq!(
            sequence(vec![dnf(), AutoHost::Admitted { cached: false }]),
            AutoHost::Admitted { cached: false },
            "the retry can admit"
        );
        // A decided refusal is never retried: one answer suffices,
        // and a second qualification would panic the sequence.
        assert_eq!(
            sequence(vec![AutoHost::Refused {
                why: "decided".into(),
                dynamic: true,
                undecided: false,
            }]),
            AutoHost::Refused {
                why: "decided".into(),
                dynamic: true,
                undecided: false,
            },
            "a decided refusal stands without a retry"
        );
        assert_eq!(
            sequence(vec![
                dnf(),
                AutoHost::Refused {
                    why: "decided".into(),
                    dynamic: true,
                    undecided: false,
                },
            ]),
            AutoHost::Refused {
                why: "decided".into(),
                dynamic: true,
                undecided: false,
            },
            "a decided retry answer stands"
        );
        match sequence(vec![dnf(), dnf()]) {
            AutoHost::Undecided { why } => {
                assert!(why.contains("no verdict"), "{why}");
            }
            other => panic!("still undecided must not decide: {other:?}"),
        }
        assert_eq!(calls.get(), 2, "exactly two qualification calls");
        // The converse: marker words in a decided refusal do not
        // buy it a retry either.
        assert_eq!(
            sequence(vec![AutoHost::Refused {
                why: "the probe did not finish deciding".into(),
                dynamic: true,
                undecided: false,
            }]),
            AutoHost::Refused {
                why: "the probe did not finish deciding".into(),
                dynamic: true,
                undecided: false,
            },
            "rewording a decided refusal must not retry it"
        );
        assert_eq!(calls.get(), 1, "exactly one qualification call");
        // Restore the two-call record the budget check reads.
        let _ = sequence(vec![dnf(), dnf()]);
        {
            let recorded = budgets.borrow();
            assert_eq!(recorded.len(), 2);
            assert_eq!(
                recorded[0], recorded[1],
                "the retry keeps the first attempt's one clock and total budget"
            );
        }
        // The lock-wait timeout's real producer, end to end: its
        // typed field retries and stays Undecided, never a decided
        // refusal.
        let from_probe = |refusal: xstate_probe::ProbeRefusal| AutoHost::Refused {
            undecided: refusal.is_undecided(),
            why: refusal.into_why(),
            dynamic: true,
        };
        let lock_dnf = || {
            from_probe(xstate_probe::lock_wait_refusal(
                std::path::Path::new("/run/user/probe.lock"),
                std::time::Duration::from_millis(180_000),
            ))
        };
        match sequence(vec![lock_dnf(), lock_dnf()]) {
            AutoHost::Undecided { why } => {
                assert!(why.contains("still held after"), "{why}");
            }
            other => panic!("a lock-wait timeout must be undecided: {other:?}"),
        }
        assert_eq!(calls.get(), 2, "exactly two qualification calls");
        // Each load-dependent producer, end to end through the
        // retry: inconclusive trials and exhausted counter
        // reopenings stay Undecided, never decided refusals. Their
        // sentences are replaced wholesale first, so the retry can
        // only be reading the field.
        for refusal in [
            xstate_probe::inconclusive_refusal(xstate_probe::asm::Mode::Reload, 200),
            xstate_probe::unreliable_refusal("the counter lost coverage", 5),
        ] {
            let refusal = refusal.map_why(|_| "no verdict this time".to_owned());
            let load_dnf = || from_probe(refusal.clone());
            match sequence(vec![load_dnf(), load_dnf()]) {
                AutoHost::Undecided { why } => {
                    assert_eq!(why, "no verdict this time");
                }
                other => panic!("a load-dependent producer must be undecided: {other:?}"),
            }
            assert_eq!(calls.get(), 2, "exactly two qualification calls");
        }
        assert_eq!(
            sequence(vec![lock_dnf(), AutoHost::Admitted { cached: false }]),
            AutoHost::Admitted { cached: false },
            "a lock-wait timeout then admitted stands"
        );
        assert_eq!(calls.get(), 2, "exactly two qualification calls");
    }

    /// Racing callers receive the first answer that won the cell,
    /// including when that answer was undecided and the loser found
    /// a cached admission.
    #[test]
    fn an_undecided_outcome_is_pinned_for_the_process() {
        let cell = std::sync::OnceLock::new();
        let undecided = AutoHost::Undecided {
            why: "planted undecided".to_owned(),
        };
        assert_eq!(pin_auto_host(&cell, undecided.clone()), undecided);
        assert_eq!(
            pin_auto_host(&cell, AutoHost::Admitted { cached: true }),
            undecided
        );
        assert_eq!(cell.get(), Some(&undecided));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn only_decided_host_fact_refusals_are_stored() {
        let measured = MeasuredCpu {
            cpu: 3,
            identity: "planted".into(),
        };
        let fpu = format!(
            "{} XSTATE_BV 0x2fd against 0x2ff",
            xstate_probe::FPU_RELOAD_INSTABILITY
        );
        assert!(matches!(
            decided_verdict_of(
                &Err(xstate_probe::ProbeRefusal::refused(fpu)),
                measured.clone()
            ),
            Some(DecidedVerdict::Refused(_, _))
        ));
        let decided = "the interrupts-taken counter failed calibration: \
                       counter disagreement: the counter saw 312 interrupts"
            .to_owned();
        assert!(matches!(
            decided_verdict_of(
                &Err(xstate_probe::ProbeRefusal::refused(decided)),
                measured.clone()
            ),
            Some(DecidedVerdict::Refused(_, _))
        ));
        for refusal in [
            xstate_probe::ProbeRefusal::refused("a probe arm failed"),
            xstate_probe::ProbeRefusal::refused(
                "the interrupts-taken counter failed calibration: the counter saw 232",
            ),
            xstate_probe::ProbeRefusal::refused(
                "XINUSE is not stable across a hypervisor exit: XSTATE_BV 0x2fd",
            ),
            xstate_probe::ProbeRefusal::refused(
                "wrapper quoting counter disagreement: the counter saw 312 interrupts",
            ),
            xstate_probe::inconclusive_refusal(xstate_probe::asm::Mode::Reload, 200),
            // Decided-looking words, undecided producer: the field wins.
            xstate_probe::ProbeRefusal::did_not_finish(format!(
                "{} XSTATE_BV 0x2fd against 0x2ff; no verdict",
                xstate_probe::FPU_RELOAD_INSTABILITY
            )),
        ] {
            assert!(
                decided_verdict_of(&Err(refusal.clone()), measured.clone()).is_none(),
                "stored a non-decided refusal: {refusal}"
            );
        }
    }

    /// The decided-only cache: a qualified verdict is stored
    /// and reused without measuring again; an undecided outcome
    /// is never stored; a decided refusal is stored and replays
    /// with the decided-cached marker; a corrupt file probes.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn decided_verdicts_are_cached_and_undecided_never_are() {
        let _cache_guard = decided_cache_test_lock();
        let counts_before = decided_cache_counts();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let budget = std::time::Duration::from_secs(30);
        let hypervisor = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let mut report = probe_report(xcr0);
        report.forced_exit = hypervisor;
        // The measured CPU is this host's candidate, never a
        // planted number this process could not measure.
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let measures = std::cell::Cell::new(0usize);
        let announcements = std::cell::RefCell::new(Vec::<String>::new());
        let run = |result: Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>| {
            decided_probe_at(
                Some(&path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| {
                        xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                budget,
                &|line| announcements.borrow_mut().push(line.to_owned()),
                |_, store, measure_announce| {
                    measure_announce();
                    measures.set(measures.get() + 1);
                    let result = result.clone();
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        ),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            )
        };
        // Undecided first: measured, never stored.
        // Reworded on purpose: storage follows the field, not words.
        let dnf = xstate_probe::ProbeRefusal::did_not_finish("no verdict in 30 seconds");
        let failure = run(Err(dnf)).unwrap_err();
        assert!(failure.undecided && !failure.cached, "{failure:?}");
        assert!(!path.exists(), "an undecided outcome was stored");
        // Qualified: stored, then reused without measuring.
        assert!(run(Ok(report.clone())).is_ok());
        assert!(path.exists());
        let before = measures.get();
        let hit = run(Ok(report.clone())).unwrap();
        assert_eq!(measures.get(), before, "a cache hit measured again");
        assert!(hit.cached, "a hit says so as a field");
        // The harness marker stays in the text; admission no longer
        // reads it, which the reworded cases above and below prove.
        assert!(
            hit.report.calibration.ends_with("(decided-cached)"),
            "{}",
            hit.report.calibration
        );
        assert_eq!(
            announcements.borrow().as_slice(),
            [
                "x86-64-v3 qualification: decided cache miss (missing)\n".to_owned(),
                QUALIFY_WARNING.to_owned(),
                "x86-64-v3 qualification: decided cache miss (missing)\n".to_owned(),
                QUALIFY_WARNING.to_owned(),
                "x86-64-v3 qualification: decided-cached\n".to_owned()
            ],
            "a hit announces provenance and no measurement warning; \
             each measuring run first announces its visible miss (M3)"
        );
        // A corrupt entry probes fresh instead of reusing.
        std::fs::write(&path, b"not json").unwrap();
        assert!(run(Ok(report.clone())).is_ok());
        assert_eq!(measures.get(), before + 1, "a corrupt entry was trusted");
        // A decided refusal: stored, replayed marked as cached.
        std::fs::remove_file(&path).unwrap();
        let decided = xstate_probe::ProbeRefusal::refused(
            "the interrupts-taken counter failed calibration: \
             counter disagreement: the counter saw 312 interrupts",
        );
        assert!(run(Err(decided.clone())).is_err());
        let before = measures.get();
        let replayed = run(Err(decided)).unwrap_err();
        assert_eq!(measures.get(), before, "a cached refusal measured again");
        assert!(replayed.cached && !replayed.undecided, "{replayed:?}");
        assert!(
            replayed.why.contains("(decided-cached: boot boot-a)"),
            "{}",
            replayed.why
        );
        // Misses and hits are counted, not only logged. Both
        // snapshots are taken under decided_cache_test_lock, so
        // these deltas are this test's own.
        let (hits, misses, store_failures) = decided_cache_counts();
        // Exact deltas for this test's own runs under the lock:
        // misses on the undecided, qualified, corrupt and
        // decided-refusal loads; hits on the qualified replay
        // and the decided-refusal replay.
        assert_eq!(
            hits,
            counts_before.0 + 2,
            "hits {hits} vs {counts_before:?}"
        );
        assert_eq!(
            misses,
            counts_before.1 + 4,
            "misses {misses} vs {counts_before:?}"
        );
        assert_eq!(
            store_failures, counts_before.2,
            "no store failure is expected in this run"
        );
    }

    /// Every HostKey component change misses; an unreadable
    /// entry misses; concurrent writers never tear a verdict.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn decided_cache_misses_per_key_component_and_survives_writers() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let budget = std::time::Duration::from_secs(30);
        let mut report = probe_report(xcr0);
        report.forced_exit = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let measures = std::cell::Cell::new(0usize);
        let run_with = |host: &crate::host_qualification::HostKey, xcr0: u64| {
            decided_probe_at(
                Some(&path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| {
                        xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                budget,
                &|_| {},
                |_, store, _| {
                    measures.set(measures.get() + 1);
                    let result = Ok(report.clone());
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        ),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            )
        };
        assert!(run_with(&host, xcr0).is_ok());
        assert_eq!(measures.get(), 1);
        // One changed component at a time: each misses and re-measures.
        let variants: Vec<crate::host_qualification::HostKey> = vec![
            crate::host_qualification::HostKey {
                kernel_release: "other".into(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                boot_id: "boot-b".into(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                cpu: "other cpu".into(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                microcode: "0x0".into(),
                ..host.clone()
            },
        ];
        // A changed binary identity still HITS: the key
        // compares the algorithm version constant, never the
        // binary, so a binary without a GNU build id caches
        // exactly like one with it (lead's H5).
        let other_binary = crate::host_qualification::HostKey {
            hermit_binary: "other".into(),
            ..host.clone()
        };
        let before = measures.get();
        assert!(run_with(&other_binary, xcr0).is_ok());
        assert_eq!(
            measures.get(),
            before,
            "a changed binary identity re-measured"
        );
        for variant in &variants {
            let before = measures.get();
            assert!(run_with(variant, xcr0).is_ok());
            assert_eq!(measures.get(), before + 1, "a changed key component hit");
            // Restore the base host's entry for the next variant.
            std::fs::remove_file(&path).unwrap();
            assert!(run_with(&host, xcr0).is_ok());
        }
        // Changed CPUID facts and changed options miss through
        // the load itself: the same entry under mutated key
        // facts is no hit.
        {
            let mut normalized = host.clone();
            normalized.hermit_binary = xstate_probe::DECIDED_CACHE_ALGORITHM_VERSION.to_owned();
            let mut changed_cpuid =
                xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default());
            changed_cpuid.cpuid_facts.push_str(" changed");
            assert!(
                matches!(
                    crate::host_qualification::load_checked::<DecidedVerdict>(
                        &path,
                        &normalized,
                        &xstate_probe::decided_cache_inputs_from(&changed_cpuid),
                    ),
                    Err(crate::host_qualification::LoadMiss::OtherKey)
                ),
                "changed cpuid facts hit"
            );
            let changed_options = xstate_probe::decided_key_facts(
                xcr0,
                &xstate_probe::ProbeOptions {
                    repetitions: xstate_probe::ProbeOptions::default().repetitions + 1,
                    ..xstate_probe::ProbeOptions::default()
                },
            );
            assert!(
                matches!(
                    crate::host_qualification::load_checked::<DecidedVerdict>(
                        &path,
                        &normalized,
                        &xstate_probe::decided_cache_inputs_from(&changed_options),
                    ),
                    Err(crate::host_qualification::LoadMiss::OtherKey)
                ),
                "changed options hit"
            );
        }
        // A changed XCR0 (an inputs component) misses too. The
        // fake report still carries the old xcr0, so the run
        // measures and then fails capture validation inside the
        // probe result check - the measure count is the point.
        let before = measures.get();
        let _ = run_with(&host, xcr0 ^ (1 << 3));
        assert_eq!(measures.get(), before + 1, "a changed xcr0 hit");
        // An unreadable entry (a directory in its place) misses.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let before = measures.get();
        assert!(run_with(&host, xcr0).is_ok());
        assert_eq!(
            measures.get(),
            before + 1,
            "an unreadable entry was trusted"
        );
        std::fs::remove_dir(&path).unwrap();
        // Concurrent writers: every load is a complete verdict
        // or a miss, never torn.
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let _ = decided_probe_at(
                            Some(&path),
                            &DecidedSources {
                                host: &|| host.clone(),
                                facts: &|| {
                                    xstate_probe::decided_key_facts(
                                        xcr0,
                                        &xstate_probe::ProbeOptions::default(),
                                    )
                                },
                                facts_on: &|cpu| {
                                    xstate_probe::decided_key_facts_on(
                                        cpu,
                                        &xstate_probe::ProbeOptions::default(),
                                    )
                                },
                            },
                            xcr0,
                            std::time::Instant::now(),
                            budget,
                            &|_| {},
                            |_, store, _| {
                                let result = Ok(report.clone());
                                let measured = xstate_probe::MeasuredFacts {
                                    cpu: report.cpu,
                                    identity: xstate_probe::cpu_identity(report.cpu),
                                    facts: xstate_probe::decided_key_facts(
                                        xcr0,
                                        &xstate_probe::ProbeOptions::default(),
                                    ),
                                };
                                store(Some(&measured), &result);
                                xstate_probe::CachedProbe::measured(result)
                            },
                        );
                    }
                });
            }
        });
        let hit = run_with(&host, xcr0).unwrap();
        assert_eq!(hit.report.xcr0, xcr0);
        assert!(hit.cached);
    }

    /// Hit validation re-reads live: an unusable or changed
    /// measured CPU, a report that no longer describes this
    /// host, and a loaded refusal that is not decided each miss.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_loaded_verdict_is_revalidated_against_current_facts() {
        let xcr0 = 0x2ff;
        let options = xstate_probe::ProbeOptions::default();
        let mut report = probe_report(xcr0);
        report.forced_exit = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        // The measured CPU is this host's candidate, never a
        // planted number this process could not measure.
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let measured = MeasuredCpu {
            cpu: report.cpu,
            identity: xstate_probe::cpu_identity(report.cpu).unwrap(),
        };
        let good = DecidedVerdict::Qualified(report.clone(), measured.clone());
        assert!(validate_decided_hit(&good, xcr0, &options).is_ok());
        // Identity changed since the measurement.
        let changed = DecidedVerdict::Qualified(
            report.clone(),
            MeasuredCpu {
                identity: "pkg=9 core=9 microcode=0x0".into(),
                ..measured.clone()
            },
        );
        assert!(validate_decided_hit(&changed, xcr0, &options).is_err());
        // A CPU no probe in this process could measure now.
        let unusable = DecidedVerdict::Qualified(
            report.clone(),
            MeasuredCpu {
                cpu: usize::MAX,
                identity: measured.identity.clone(),
            },
        );
        assert!(validate_decided_hit(&unusable, xcr0, &options).is_err());
        // Report and metadata disagree about the CPU: the
        // report's CPU is the planted one, so no second usable
        // CPU on this host is needed to plant the disagreement.
        let mismatched = DecidedVerdict::Qualified(
            {
                let mut report = report.clone();
                report.cpu = measured.cpu + 1;
                report
            },
            measured.clone(),
        );
        assert!(validate_decided_hit(&mismatched, xcr0, &options).is_err());
        // The report no longer describes this host's XCR0.
        assert!(validate_decided_hit(&good, 0x2e7, &options).is_err());
        // Semantic corruption is a miss, never a qualified hit:
        // zero or wrong cells, zero or mismatched pairs, and an
        // extreme cell count whose pair multiplication overflows.
        for corrupt in [
            {
                let mut report = report.clone();
                report.cells = 0;
                report
            },
            {
                let mut report = report.clone();
                report.cells += 1;
                report.certified_pairs = (report.cells as u64) * u64::from(report.repetitions);
                report
            },
            {
                let mut report = report.clone();
                report.certified_pairs = 0;
                report
            },
            {
                let mut report = report.clone();
                report.certified_pairs += 1;
                report
            },
            {
                let mut report = report.clone();
                report.cells = usize::MAX;
                report.certified_pairs = u64::MAX;
                report
            },
            {
                // Report-only XCR0 corruption: the cell count
                // still matches this host's XCR0, so only the
                // report-vs-host XCR0 check can catch it.
                let mut report = report.clone();
                report.xcr0 = 0x2e7;
                report
            },
        ] {
            let verdict = DecidedVerdict::Qualified(corrupt, measured.clone());
            assert!(validate_decided_hit(&verdict, xcr0, &options).is_err());
        }
        // A loaded refusal that is not decided never validates.
        let undecided = DecidedVerdict::Refused(
            "the probe did not finish within 30 seconds".into(),
            measured.clone(),
        );
        assert!(validate_decided_hit(&undecided, xcr0, &options).is_err());
        // A decided lead doesn't rescue stored text carrying the
        // marker, in either cacheable form: the fail-closed
        // direction is that such an entry misses forever rather
        // than replaying as a decided refusal.
        for text in [
            format!(
                "the interrupts-taken counter failed calibration: \
                 counter disagreement: the counter saw 312 interrupts; \
                 the probe {} within 30 seconds",
                xstate_probe::DID_NOT_FINISH_MARKER
            ),
            format!(
                "{} XSTATE_BV 0x2fd against 0x2ff; the probe {} \
                 within 30 seconds",
                xstate_probe::FPU_RELOAD_INSTABILITY,
                xstate_probe::DID_NOT_FINISH_MARKER
            ),
        ] {
            let refused = DecidedVerdict::Refused(text.clone(), measured.clone());
            assert!(
                validate_decided_hit(&refused, xcr0, &options).is_err(),
                "{text}"
            );
        }
    }

    /// No identity, no cache: each empty HostKey field refuses
    /// the cache path, so an entry can neither be read nor
    /// written under a key that does not bind the host.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_empty_identity_refuses_the_decided_cache() {
        let host = cache_host();
        for empty in [
            crate::host_qualification::HostKey {
                boot_id: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                microcode: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                cpu: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                kernel_release: String::new(),
                ..host.clone()
            },
        ] {
            assert!(decided_cache_path(&empty).is_none());
        }
        // The binary identity is not a gate: the key compares
        // the algorithm version constant instead, so a binary
        // with no GNU build id - fallback form included, the
        // form cache_host carries - still caches, exactly off
        // a hypervisor.
        assert_eq!(
            decided_cache_path(&host).is_some(),
            !under_hypervisor(),
            "a fallback-form binary identity still caches"
        );
        let hex_host = crate::host_qualification::HostKey {
            hermit_binary: "80c24dcca7a4129ba9086695b0ce0e19fee3674b".into(),
            ..host.clone()
        };
        assert_eq!(
            decided_cache_path(&hex_host).is_some(),
            !under_hypervisor(),
            "a build-id identity caches exactly off a hypervisor"
        );
    }

    /// Production names the decided verdict's file for the probe's
    /// code, never for the binary.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_decided_cache_is_named_for_the_probe_not_the_binary() {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let Some(path) = decided_cache_path_with(&cache_host(), false) else {
            assert!(under_hypervisor(), "a complete host key has a cache path");
            return;
        };
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let probe = xstate_probe::calibration_digest::calibration_code_digest_prefix();
        assert_eq!(
            name,
            format!("hermit-xinuse-probe-decided-{uid}-{probe}.json")
        );
        assert!(
            !name.contains(crate::host_qualification::binary_suffix()),
            "{name} names the binary, so each build measures for itself"
        );
    }

    /// Two builds of one probe report one reason for one host: the
    /// calibration refusal the first build decided is what the
    /// second reports, still as a refusal, although the second
    /// would have measured an FPU-reload instability. A changed
    /// probe ignores that decision and measures for itself, and
    /// leaves the older probe's decision as it was.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn builds_of_one_probe_agree_and_a_new_probe_ignores_the_old_verdict() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let xcr0 = live_xcr0();
        let cpu = xstate_probe::candidate_cpu().unwrap_or(0);
        let facts =
            || xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default());
        let measures = std::cell::Cell::new(0usize);
        let run = |probe: &str, binary: &str, why: &str| {
            let path = directory.path().join(decided_cache_file_name(0, probe));
            let host = crate::host_qualification::HostKey {
                hermit_binary: binary.into(),
                ..cache_host()
            };
            decided_probe_at(
                Some(&path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &facts,
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                std::time::Duration::from_secs(30),
                &|_| {},
                |_, store, _| {
                    measures.set(measures.get() + 1);
                    let result = Err(xstate_probe::ProbeRefusal::refused(why.to_owned()));
                    let measured = xstate_probe::MeasuredFacts {
                        cpu,
                        identity: xstate_probe::cpu_identity(cpu),
                        facts: facts(),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            )
            .unwrap_err()
        };
        let calibration = "the interrupts-taken counter failed calibration: \
             counter disagreement: the counter saw 265 interrupts on \
             near-exclusive windows but the CPU took only 245 in all";
        let instability = format!(
            "{} XSTATE_BV 0x2fd against 0x2ff",
            xstate_probe::FPU_RELOAD_INSTABILITY
        );
        let first = run("probe-1", "build-a", calibration);
        assert!(!first.cached, "{first:?}");
        assert!(first.why.starts_with(calibration), "{}", first.why);
        let second = run("probe-1", "build-b", &instability);
        assert_eq!(measures.get(), 1, "the second build measured for itself");
        assert!(second.cached && !second.undecided, "{second:?}");
        assert!(second.why.starts_with(calibration), "{}", second.why);
        // The same build with a changed probe measures, and so
        // reports the other reason: the split the shared name closes.
        let changed = run("probe-2", "build-b", &instability);
        assert_eq!(measures.get(), 2, "a new probe reused an old verdict");
        assert!(!changed.cached, "{changed:?}");
        assert!(changed.why.starts_with(&instability), "{}", changed.why);
        let again = run("probe-1", "build-a", &instability);
        assert_eq!(measures.get(), 2, "the new probe displaced the old verdict");
        assert!(again.why.starts_with(calibration), "{}", again.why);
    }

    /// A forced answer neither reads nor writes the cache: the
    /// cache path itself refuses while the seam is set.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_forced_answer_never_touches_the_decided_cache() {
        // The wiring, through an injected reader: no test here
        // touches process-global environment, so nothing races
        // concurrent env reads in other tests. Every set value
        // of the auto-host seam - the four documented ones, a
        // malformed one and empty - counts as a forced answer
        // and gets no cache path.
        for value in [
            "hypervisor",
            "qualification-refused",
            "qualification-refused-dynamic",
            "qualification-undecided",
            "not-a-value",
            "",
        ] {
            let read =
                |name: &str| (name == AUTO_HOST_TEST_ENV).then(|| std::ffi::OsString::from(value));
            assert!(forced_answer_set(&read), "{value}");
            assert!(
                decided_cache_path_with(&cache_host(), forced_answer_set(&read)).is_none(),
                "{value}: a forced answer got a cache path"
            );
        }
        // Unset: a path exactly off a hypervisor.
        let unset = |_: &str| None;
        assert!(!forced_answer_set(&unset));
        assert_eq!(
            decided_cache_path_with(&cache_host(), forced_answer_set(&unset)).is_some(),
            !under_hypervisor()
        );
        // The probe-refusal seam alone is not a forced answer:
        // it does not exclude the cache.
        let probe_only = |name: &str| {
            (name == xstate_probe::PROBE_REFUSAL_TEST_ENV)
                .then(|| std::ffi::OsString::from("calibration"))
        };
        assert!(!forced_answer_set(&probe_only));
        // The production wrapper itself, through the injected
        // reader: a set auto-host seam yields no cache path,
        // and unset yields one exactly off a hypervisor. A
        // wrapper rewired to the probe-refusal seam fails the
        // first of these by name.
        let read = |name: &str| {
            (name == AUTO_HOST_TEST_ENV).then(|| std::ffi::OsString::from("hypervisor"))
        };
        assert!(
            decided_cache_path_reading(&cache_host(), &read).is_none(),
            "a set auto-host seam got a cache path through the wrapper"
        );
        let unset = |_: &str| None;
        assert_eq!(
            decided_cache_path_reading(&cache_host(), &unset).is_some(),
            !under_hypervisor()
        );
    }

    /// With no budget remaining the retry never runs: the first
    /// undecided answer stands after exactly one qualification.
    #[test]
    fn a_spent_budget_skips_the_retry() {
        let calls = std::cell::Cell::new(0usize);
        let host = measure_auto_host_with(
            None,
            || false,
            || false,
            std::time::Duration::ZERO,
            |_, _| {
                calls.set(calls.get() + 1);
                AutoHost::Refused {
                    why: "the probe reached no verdict within 30 seconds".into(),
                    dynamic: true,
                    undecided: true,
                }
            },
        );
        assert!(matches!(host, AutoHost::Undecided { .. }), "{host:?}");
        assert_eq!(calls.get(), 1, "the retry ran with no budget left");
    }

    /// A probe error that arrives only after the deadline is
    /// normalized to the named deadline refusal by
    /// qualify_host_with, never propagated as its own text:
    /// a late error must not escape the one-clock budget as a
    /// decided-looking refusal.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_late_probe_error_is_normalized_to_the_deadline_refusal() {
        let host = crate::host_qualification::HostKey::current();
        let outcome = qualify_host_with(
            &host,
            Some((
                std::time::Instant::now(),
                std::time::Duration::from_millis(1),
            )),
            |_| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                Err(AdmissionFailure::refused("planted late refusal".to_owned()))
            },
        );
        let why = outcome.unwrap_err();
        assert!(why.undecided && !why.cached, "{why:?}");
        assert!(why.why.contains("the budget is spent"), "{}", why.why);
        assert!(!why.why.contains("planted late refusal"), "{}", why.why);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn no_cache_under_a_hypervisor_or_with_an_empty_identity() {
        let host = cache_host();
        assert!(decided_cache_eligible(&host, false, false));
        assert!(!decided_cache_eligible(&host, true, false));
        assert!(!decided_cache_eligible(&host, false, true));
        let mut empty = host.clone();
        empty.boot_id.clear();
        assert!(!decided_cache_eligible(&empty, false, false));
        let mut empty = host.clone();
        empty.microcode.clear();
        assert!(!decided_cache_eligible(&empty, false, false));
    }

    /// Through the whole decided_probe: an FPU-reload refusal
    /// is stored and replays from cache; a non-host-fact
    /// refusal is never stored.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn fpu_refusals_are_stored_and_other_refusals_are_not() {
        let _cache_guard = decided_cache_test_lock();
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let run = |path: &std::path::Path,
                   result: Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
                   measures: &std::cell::Cell<usize>| {
            decided_probe_at(
                Some(path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| {
                        xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                std::time::Duration::from_secs(30),
                &|_| {},
                |_, store, _| {
                    measures.set(measures.get() + 1);
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        ),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            )
        };
        // As production stores it: named once at measurement by
        // probe_naming_host (cache_host()'s signature).
        let fpu = format!(
            "{} XSTATE_BV 0x2fd against 0x2ff (host CPU AuthenticAMD \
             family 0x1a model 0x11 stepping 0x0, microcode 0xb101054 on cpu0)",
            xstate_probe::FPU_RELOAD_INSTABILITY
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let measures = std::cell::Cell::new(0usize);
        let first = run(
            &path,
            Err(xstate_probe::ProbeRefusal::refused(fpu)),
            &measures,
        );
        assert!(path.exists(), "an FPU-reload refusal was not stored");
        let second = run(&path, Ok(report.clone()), &measures);
        assert_eq!(measures.get(), 1, "the stored FPU refusal did not hit");
        let replayed = second.unwrap_err();
        assert!(replayed.cached && !replayed.undecided, "{replayed:?}");
        let why = replayed.why;
        assert!(why.contains("(decided-cached: boot "), "{why}");
        assert_eq!(
            why.matches("(host CPU ").count(),
            1,
            "the cached replay names the host exactly once: {why}"
        );
        assert_eq!(first.unwrap_err().why, {
            let mut plain = why.clone();
            plain.truncate(plain.find(" (decided-cached:").unwrap());
            plain
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let measures = std::cell::Cell::new(0usize);
        let _ = run(
            &path,
            Err(xstate_probe::ProbeRefusal::refused("a probe arm failed")),
            &measures,
        );
        assert!(!path.exists(), "a non-host-fact refusal was stored");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_identity_that_moved_since_measurement_prevents_publication() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let outcome = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &|| host.clone(),
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: Some("sig=moved microcode=0x0".to_owned()),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok());
        assert!(
            !path.exists(),
            "a verdict was stored under a moved identity"
        );
    }

    /// An entry stored under an older algorithm version
    /// misses: bumping DECIDED_CACHE_ALGORITHM_VERSION with a
    /// calibration semantics change discards every older entry.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_older_algorithm_versions_entry_misses() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = crate::host_qualification::HostKey::current();
        let xcr0 = live_xcr0();
        let options = xstate_probe::ProbeOptions::default();
        let facts = xstate_probe::decided_key_facts(xcr0, &options);
        let inputs = xstate_probe::decided_cache_inputs_from(&facts);
        let old_inputs = inputs.replacen(
            xstate_probe::DECIDED_CACHE_ALGORITHM_VERSION,
            "xinuse-v0",
            1,
        );
        let mut report = probe_report(xcr0);
        report.forced_exit = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let verdict = DecidedVerdict::Qualified(
            report.clone(),
            MeasuredCpu {
                cpu: report.cpu,
                identity: xstate_probe::cpu_identity(report.cpu).unwrap(),
            },
        );
        let mut normalized = host.clone();
        normalized.hermit_binary = xstate_probe::DECIDED_CACHE_ALGORITHM_VERSION.to_owned();
        assert!(crate::host_qualification::store(
            &path,
            &normalized,
            &old_inputs,
            &verdict
        ));
        let measures = std::cell::Cell::new(0usize);
        let result = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &crate::host_qualification::HostKey::current,
                facts: &|| xstate_probe::decided_key_facts(xcr0, &options),
                facts_on: &|cpu| xstate_probe::decided_key_facts_on(cpu, &options),
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                measures.set(measures.get() + 1);
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(xcr0, &options),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(result.is_ok());
        assert_eq!(measures.get(), 1, "an older-version entry hit");
        // Same-version control: the entry just stored under the
        // current version hits without measuring again.
        let result = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &crate::host_qualification::HostKey::current,
                facts: &|| xstate_probe::decided_key_facts(xcr0, &options),
                facts_on: &|cpu| xstate_probe::decided_key_facts_on(cpu, &options),
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                measures.set(measures.get() + 1);
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(xcr0, &options),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(result.is_ok());
        assert_eq!(measures.get(), 1, "a same-version entry did not hit");
    }

    /// The wall-age cap fails closed: a verdict older than the
    /// cap, and one with a future mtime, both read as expired.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn decided_age_cap_fails_closed_on_a_future_timestamp() {
        let now = std::time::SystemTime::now();
        assert!(!decided_age_expired(now, now));
        assert!(decided_age_expired(
            now - (DECIDED_CACHE_MAX_AGE + std::time::Duration::from_secs(1)),
            now
        ));
        // A future mtime cannot be a decision this boot made.
        assert!(decided_age_expired(
            now + std::time::Duration::from_secs(60),
            now
        ));
    }

    /// The algorithm-version guard: changing either calibration
    /// source fails here until the change is decided: bump
    /// DECIDED_CACHE_ALGORITHM_VERSION when calibration
    /// semantics changed, or re-pin here with the reason when
    /// they did not. The older-entry test above proves a version
    /// change actually discards entries.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn calibration_source_changes_force_an_algorithm_version_decision() {
        use sha2::Digest as _;

        let mut hasher = sha2::Sha256::new();
        for source in [
            include_str!("xstate_probe/mod.rs"),
            include_str!("xstate_probe/irq_counter.rs"),
            include_str!("xstate_probe/asm.rs"),
        ] {
            let production = source
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .expect("production prefix");
            hasher.update(production.as_bytes());
            hasher.update([0]);
        }
        assert_eq!(
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            // Calibration drops the TLB and PMI rows the kernel
            // already counts in CAL and NMI, and on Intel it keeps
            // the sibling hyperthread busy while it measures. Both
            // change what a decided verdict means, so the version
            // moves to xinuse-v4 and older entries miss.
            "edc416925b2115ae88b31186777a73b25fc26161d82a6ed7757325833af16f9d",
            "calibration source changed: bump DECIDED_CACHE_ALGORITHM_VERSION \
             if calibration semantics changed, then update this pin deliberately"
        );
        assert_eq!(
            xstate_probe::DECIDED_CACHE_ALGORITHM_VERSION,
            "xinuse-v4",
            "the pinned source above is the xinuse-v4 calibration semantics"
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_expired_pass_is_never_published() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.forced_exit = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let facts = xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default());
        let sources = DecidedSources {
            host: &|| host.clone(),
            facts: &|| {
                xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
            },
            facts_on: &|cpu| {
                xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
            },
        };
        let measures = std::cell::Cell::new(0usize);
        for result in [
            Ok(report.clone()),
            Err(xstate_probe::ProbeRefusal::refused(
                "the interrupts-taken counter failed calibration: \
                 counter disagreement: the counter saw 312 interrupts",
            )),
        ] {
            let outcome = decided_probe_at(
                Some(&path),
                &sources,
                xcr0,
                std::time::Instant::now(),
                std::time::Duration::from_millis(1),
                &|_| {},
                |_, store, _| {
                    measures.set(measures.get() + 1);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: facts.clone(),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            );
            assert!(
                matches!(&outcome, Err(why) if why.undecided && !why.cached),
                "{outcome:?}"
            );
            assert!(!path.exists(), "an expired result was published");
        }
        assert_eq!(
            measures.get(),
            2,
            "the expired outcomes were refused before measuring"
        );
        // Positive control: the same measurement inside its
        // budget publishes.
        let outcome = decided_probe_at(
            Some(&path),
            &sources,
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                measures.set(measures.get() + 1);
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: facts.clone(),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(measures.get(), 3);
        assert!(path.exists(), "an unexpired pass was not published");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn changed_measured_cpu_facts_prevent_publication() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.forced_exit = std::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let outcome = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &|| host.clone(),
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    let mut moved = xstate_probe::decided_key_facts_on(
                        cpu,
                        &xstate_probe::ProbeOptions::default(),
                    );
                    moved.cpuid_facts.push_str(" moved");
                    moved
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok());
        assert!(!path.exists(), "a verdict was stored after its facts moved");
        // Positive control: with the measured CPU's facts
        // unchanged at publication, the same outcome publishes.
        let outcome = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &|| host.clone(),
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok());
        assert!(path.exists(), "unchanged facts did not publish");
    }

    /// A real store failure (the cache path's parent is a
    /// regular file, so the atomic write cannot land) counts
    /// exactly one store failure, separately from misses, and
    /// the measured result still stands.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_store_failure_is_counted_separately_from_misses() {
        let _cache_guard = decided_cache_test_lock();
        let counts_before = decided_cache_counts();
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let outcome = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &|| host.clone(),
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        let (_hits, _misses, store_failures) = decided_cache_counts();
        assert_eq!(
            store_failures,
            counts_before.2 + 1,
            "the store failure was not counted exactly once"
        );
    }

    /// Unusable key facts - any one live input unobserved -
    /// miss on load and never store, through the whole probe:
    /// the facts providers are planted, so this holds on every
    /// host.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn unusable_key_facts_miss_and_never_store() {
        let _cache_guard = decided_cache_test_lock();
        let host = cache_host();
        let xcr0 = live_xcr0();
        let budget = std::time::Duration::from_secs(30);
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let real_facts =
            xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default());
        let mutations: Vec<(&str, xstate_probe::DecidedKeyFacts)> = vec![
            (
                "livepatch unknown",
                xstate_probe::DecidedKeyFacts {
                    livepatch: None,
                    ..real_facts.clone()
                },
            ),
            (
                "nohz unknown",
                xstate_probe::DecidedKeyFacts {
                    nohz_full: None,
                    ..real_facts.clone()
                },
            ),
            (
                "perf does not open",
                xstate_probe::DecidedKeyFacts {
                    perf_opens: false,
                    ..real_facts.clone()
                },
            ),
        ];
        for (name, mutated) in mutations {
            let lines: std::cell::RefCell<Vec<String>> = Default::default();
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("decided.json");
            let outcome = decided_probe_at(
                Some(&path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| mutated.clone(),
                    facts_on: &|_| mutated.clone(),
                },
                xcr0,
                std::time::Instant::now(),
                budget,
                &|line: &str| lines.borrow_mut().push(line.to_owned()),
                |_, store, _| {
                    let result = Ok(report.clone());
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: mutated.clone(),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            );
            assert!(outcome.is_ok(), "{name}: {outcome:?}");
            assert!(!path.exists(), "{name}: an unusable verdict was stored");
            assert!(
                lines
                    .borrow()
                    .iter()
                    .any(|line| line.contains("decided verdict not cached (store skipped)")),
                "{name}: the skipped store was not announced: {:?}",
                lines.borrow()
            );
        }
    }

    /// The HostKey re-read at store time must equal the
    /// snapshot this attempt loaded under: a host that moves
    /// mid-attempt publishes nothing.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_moved_host_key_prevents_publication() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let moved = std::cell::Cell::new(false);
        let current_host = || {
            if moved.get() {
                crate::host_qualification::HostKey {
                    kernel_release: "moved-kernel".into(),
                    ..host.clone()
                }
            } else {
                host.clone()
            }
        };
        let outcome = decided_probe_at(
            Some(&path),
            &DecidedSources {
                host: &current_host,
                facts: &|| {
                    xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
                },
                facts_on: &|cpu| {
                    xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
                },
            },
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                moved.set(true);
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok());
        assert!(
            !path.exists(),
            "a verdict was stored after its host key moved"
        );
    }

    /// An incomplete HostKey (any one identity field empty)
    /// reads no entry and writes none, through the whole probe.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_incomplete_host_key_never_reads_or_writes_the_cache() {
        let _cache_guard = decided_cache_test_lock();
        let host = cache_host();
        let xcr0 = live_xcr0();
        let budget = std::time::Duration::from_secs(30);
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let run_with = |path: &std::path::Path,
                        host: &crate::host_qualification::HostKey,
                        measures: &std::cell::Cell<usize>| {
            decided_probe_at(
                Some(path),
                &DecidedSources {
                    host: &|| host.clone(),
                    facts: &|| {
                        xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                    facts_on: &|cpu| {
                        xstate_probe::decided_key_facts_on(
                            cpu,
                            &xstate_probe::ProbeOptions::default(),
                        )
                    },
                },
                xcr0,
                std::time::Instant::now(),
                budget,
                &|_| {},
                |_, store, _| {
                    measures.set(measures.get() + 1);
                    let result = Ok(report.clone());
                    let measured = xstate_probe::MeasuredFacts {
                        cpu: report.cpu,
                        identity: xstate_probe::cpu_identity(report.cpu),
                        facts: xstate_probe::decided_key_facts(
                            xcr0,
                            &xstate_probe::ProbeOptions::default(),
                        ),
                    };
                    store(Some(&measured), &result);
                    xstate_probe::CachedProbe::measured(result)
                },
            )
        };
        // Store gate: each empty field publishes nothing.
        let incompletes = [
            crate::host_qualification::HostKey {
                kernel_release: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                boot_id: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                cpu: String::new(),
                ..host.clone()
            },
            crate::host_qualification::HostKey {
                microcode: String::new(),
                ..host.clone()
            },
        ];
        for incomplete in &incompletes {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("decided.json");
            let measures = std::cell::Cell::new(0usize);
            assert!(run_with(&path, incomplete, &measures).is_ok());
            assert_eq!(measures.get(), 1);
            assert!(!path.exists(), "an incomplete host key stored a verdict");
        }
        // Load gate: a good entry under the complete host is
        // not read back under an incomplete one.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let measures = std::cell::Cell::new(0usize);
        assert!(run_with(&path, &host, &measures).is_ok());
        assert!(path.exists());
        assert!(run_with(&path, &incompletes[1], &measures).is_ok());
        assert_eq!(
            measures.get(),
            2,
            "an incomplete host key read a stored verdict"
        );
    }

    /// Refusal equivalence is proven only by a known, nonempty
    /// allowed set sharing the measured identity exactly.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn refusal_equivalence_needs_every_allowed_cpu_to_share_the_identity() {
        let same = vec![
            "sig=a microcode=0x1".to_owned(),
            "sig=a microcode=0x1".to_owned(),
        ];
        assert!(refusal_equivalence_proven(
            "sig=a microcode=0x1",
            Some(&same)
        ));
        let differing = vec![
            "sig=a microcode=0x1".to_owned(),
            "sig=b microcode=0x1".to_owned(),
        ];
        assert!(!refusal_equivalence_proven(
            "sig=a microcode=0x1",
            Some(&differing)
        ));
        assert!(!refusal_equivalence_proven(
            "sig=a microcode=0x1",
            Some(&[])
        ));
        assert!(!refusal_equivalence_proven("sig=a microcode=0x1", None));
    }

    /// A cache hit that arrives only after the budget is spent
    /// is never accepted: the outcome is the named
    /// did-not-finish and nothing measures.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_late_cache_hit_is_never_accepted() {
        let _cache_guard = decided_cache_test_lock();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("decided.json");
        let host = cache_host();
        let xcr0 = live_xcr0();
        let mut report = probe_report(xcr0);
        report.cpu = xstate_probe::candidate_cpu().unwrap_or(report.cpu);
        let sources = DecidedSources {
            host: &|| host.clone(),
            facts: &|| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                xstate_probe::decided_key_facts(xcr0, &xstate_probe::ProbeOptions::default())
            },
            facts_on: &|cpu| {
                xstate_probe::decided_key_facts_on(cpu, &xstate_probe::ProbeOptions::default())
            },
        };
        // Publish a good entry inside a generous budget first.
        let outcome = decided_probe_at(
            Some(&path),
            &sources,
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_secs(30),
            &|_| {},
            |_, store, _| {
                let result = Ok(report.clone());
                let measured = xstate_probe::MeasuredFacts {
                    cpu: report.cpu,
                    identity: xstate_probe::cpu_identity(report.cpu),
                    facts: xstate_probe::decided_key_facts(
                        xcr0,
                        &xstate_probe::ProbeOptions::default(),
                    ),
                };
                store(Some(&measured), &result);
                xstate_probe::CachedProbe::measured(result)
            },
        );
        assert!(outcome.is_ok());
        assert!(path.exists());
        // The slow facts read spends the whole budget during
        // load: the hit it then finds is late and refused by
        // name, never accepted - had it been accepted, the
        // outcome would be the stored Ok.
        let outcome = decided_probe_at(
            Some(&path),
            &sources,
            xcr0,
            std::time::Instant::now(),
            std::time::Duration::from_millis(1),
            &|_| {},
            |_, _, _| xstate_probe::CachedProbe::measured(Ok(report.clone())),
        );
        assert!(
            matches!(&outcome, Err(why) if why.undecided && !why.cached),
            "{outcome:?}"
        );
    }

    #[cfg(target_arch = "x86_64")]
    fn kvm_fixed_report() -> reverie_kvm::guest_probe::FixedXstateQualification {
        reverie_kvm::guest_probe::FixedXstateQualification {
            guest_xcr0: detcore_model::cpu_profile::FIXED_GUEST_XCR0,
            xss: reverie_kvm::guest_probe::XssOutcome {
                kind: reverie_kvm::guest_probe::XssOutcomeKind::Kept(
                    reverie_kvm::guest_probe::XssKeepReason::NoHostComponents,
                ),
                read_back: 0,
            },
            host_cpuid_d_1_eax: 0,
            comparisons: 6,
            unstable: 0,
            first_image_difference: None,
        }
    }

    /// Only a stable measurement of the fixed machine is a KVM fixed-guest
    /// qualification: any unstable comparison, a guest XCR0 other than the
    /// fixed one, or no comparisons at all is a miss, never a pass.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn only_a_stable_fixed_guest_measurement_qualifies_kvm() {
        assert!(kvm_fixed_qualification_matches(&kvm_fixed_report()));
        let mut unstable = kvm_fixed_report();
        unstable.unstable = 1;
        assert!(!kvm_fixed_qualification_matches(&unstable));
        let mut wrong_xcr0 = kvm_fixed_report();
        wrong_xcr0.guest_xcr0 = 0x2e7;
        assert!(!kvm_fixed_qualification_matches(&wrong_xcr0));
        let mut empty = kvm_fixed_report();
        empty.comparisons = 0;
        assert!(!kvm_fixed_qualification_matches(&empty));
    }

    /// The product path refuses an unstable measurement by name instead
    /// of letting it qualify: a stable report passes through, and an
    /// unstable one is an AdmissionRefusal naming the changed XSAVE
    /// answers, on every host.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn an_unstable_fixed_guest_measurement_is_a_named_admission_refusal() {
        assert_eq!(
            ensure_kvm_fixed_qualification(kvm_fixed_report()).unwrap(),
            kvm_fixed_report()
        );
        let mut unstable = kvm_fixed_report();
        unstable.unstable = 2;
        unstable.first_image_difference = Some(512);
        let refusal = ensure_kvm_fixed_qualification(unstable).unwrap_err();
        assert!(refusal.contains("2 of 6 comparisons unstable"), "{refusal}");
        assert!(refusal.contains("XSAVE answers changed"), "{refusal}");
    }

    /// The KVM qualification's cache inputs bind the fixed guest layout, so
    /// a layout change measures again instead of reusing a stale verdict.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_kvm_fixed_cache_inputs_bind_the_fixed_layout() {
        let inputs = kvm_fixed_cache_inputs();
        assert!(inputs.contains("xcr0=0x7"), "{inputs}");
        assert!(inputs.contains("xsave_size=832"), "{inputs}");
    }

    /// A host with AMX TILEDATA in XCR0 or in the supported mask is refused by
    /// name; one without it is not.
    #[test]
    fn a_dynamic_xstate_feature_is_refused() {
        assert_eq!(super::refuse_dynamic_features(0x2e7, 0x2e7), Ok(()));
        for (xcr0, supp) in [(0x602e7, 0x2e7), (0x2e7, 0x602e7), (0x402e7, 0x402e7)] {
            assert!(
                super::refuse_dynamic_features(xcr0, supp)
                    .unwrap_err()
                    .contains("AMX TILEDATA"),
                "{xcr0:#x} {supp:#x}"
            );
        }
    }

    use super::*;

    fn request(backend: &str) -> AdmissionRequest<'_> {
        AdmissionRequest {
            backend,
            ptrace: backend == "ptrace",
            virtualize_cpuid: true,
            virtualize_time: true,
            strace_only: false,
            gdbserver: false,
            namespace_only: false,
        }
    }

    /// A split verification keeps its first profile decision even when the
    /// host cache gains another answer between its processes.
    #[test]
    fn a_verification_pair_keeps_an_undecided_first_decision() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cpu-profile.json");
        let request = request("ptrace");
        let undecided = AutoChoice {
            choice: ProfileChoice {
                profile: CpuProfile::X86_64V2,
                reason: ProfileReason::QualificationUndecided,
                detail: Some("the qualification did not finish: planted".to_owned()),
            },
            log: vec!["x86-64-v3 undecided for this run".to_owned()],
        };
        assert_eq!(
            choose_auto_shared_with(&path, CpuProfile::X86_64V2, false, &request, || {
                Ok(undecided.clone())
            }),
            Ok(undecided.clone())
        );
        assert_eq!(
            choose_auto_shared_with(&path, CpuProfile::X86_64V2, false, &request, || {
                Ok(AutoChoice {
                    choice: ProfileChoice {
                        profile: CpuProfile::X86_64V3,
                        reason: ProfileReason::Admitted,
                        detail: Some("decided-cached".to_owned()),
                    },
                    log: Vec::new(),
                })
            }),
            Ok(undecided),
            "the cached admission must not split the pair"
        );
        let error = choose_auto_shared_with(&path, CpuProfile::X86_64V3, false, &request, || {
            panic!("another request must not be resolved from this pair")
        })
        .unwrap_err();
        assert!(error.contains("another program or request"), "{error}");
    }

    #[test]
    fn only_a_ptrace_run_with_virtual_cpuid_and_no_gdbserver_is_considered() {
        assert_eq!(check_request(&request("ptrace")), Ok(()));
        for backend in [
            "kvm",
            "dbt",
            "sabre",
            "liteinst",
            "in-guest-trap",
            "e9patch",
        ] {
            let refusal = check_request(&request(backend)).unwrap_err();
            assert!(
                refusal.starts_with(&format!("--backend={backend}")),
                "{refusal}"
            );
        }
        assert!(check_request(&request("kvm")).unwrap_err().contains("XCR0"));
        assert!(
            check_request(&request("dbt"))
                .unwrap_err()
                .contains("carries no CPU profile")
        );
        let mut r = request("ptrace");
        r.virtualize_cpuid = false;
        assert!(check_request(&r).is_err());
        let mut r = request("ptrace");
        r.strace_only = true;
        assert!(check_request(&r).is_err());
        let mut r = request("ptrace");
        r.gdbserver = true;
        assert!(check_request(&r).unwrap_err().contains("--gdbserver"));
        let mut r = request("ptrace");
        r.namespace_only = true;
        assert!(check_request(&r).unwrap_err().contains("--namespace-only"));
    }

    /// auto's choice for `hermit run`: a program that declares x86-64-v3 gets
    /// it (to be admitted as an explicit one is) and a request that cannot
    /// carry it gets x86-64-v2, both without asking the host; otherwise the
    /// host's answer decides, and only a refusal by a check that can change
    /// between runs adds a line for the run's log.
    #[test]
    fn auto_asks_the_host_only_for_a_program_and_request_it_could_upgrade() {
        let unasked = || -> Result<AutoHost, String> { panic!("the host was asked") };
        let chosen = |needs, request: &AdmissionRequest<'_>, host: Result<AutoHost, String>| {
            choose_auto_with(needs, false, request, || host).unwrap()
        };
        let choice = |profile, reason, detail: Option<&str>| ProfileChoice {
            profile,
            reason,
            detail: detail.map(str::to_owned),
        };
        assert_eq!(
            choose_auto_with(CpuProfile::X86_64V3, false, &request("kvm"), unasked).unwrap(),
            AutoChoice {
                choice: choice(CpuProfile::X86_64V3, ProfileReason::Declared, None),
                log: Vec::new(),
            }
        );
        let no_cpuid = AdmissionRequest {
            virtualize_cpuid: false,
            ..request("ptrace")
        };
        for r in [request("kvm"), request("dbt"), no_cpuid] {
            let auto = choose_auto_with(CpuProfile::X86_64V2, false, &r, unasked).unwrap();
            let why = check_request(&r).unwrap_err();
            assert_eq!(
                auto.choice,
                choice(
                    CpuProfile::X86_64V2,
                    ProfileReason::RequestNotAdmissible,
                    Some(&why),
                ),
            );
            assert_eq!(auto.log, Vec::<String>::new());
        }
        let ptrace = request("ptrace");
        assert_eq!(
            chosen(
                CpuProfile::X86_64V2,
                &ptrace,
                Ok(AutoHost::Admitted { cached: false })
            )
            .choice,
            choice(
                CpuProfile::X86_64V3,
                ProfileReason::Admitted,
                Some("measured"),
            )
        );
        // The manifest record carries cache provenance on
        // every admitted auto run (C6).
        assert_eq!(
            chosen(
                CpuProfile::X86_64V2,
                &ptrace,
                Ok(AutoHost::Admitted { cached: true })
            )
            .choice,
            choice(
                CpuProfile::X86_64V3,
                ProfileReason::Admitted,
                Some("decided-cached"),
            )
        );
        assert_eq!(
            chosen(CpuProfile::X86_64V2, &ptrace, Ok(AutoHost::Hypervisor)),
            AutoChoice {
                choice: choice(CpuProfile::X86_64V2, ProfileReason::Hypervisor, None),
                log: Vec::new(),
            }
        );
        let fixed = chosen(
            CpuProfile::X86_64V2,
            &ptrace,
            Ok(AutoHost::Refused {
                why: "AMX".into(),
                dynamic: false,
                undecided: false,
            }),
        );
        assert_eq!(
            fixed.choice,
            choice(
                CpuProfile::X86_64V2,
                ProfileReason::QualificationRefused,
                Some("AMX")
            )
        );
        assert_eq!(fixed.log, Vec::<String>::new());
        let dynamic = chosen(
            CpuProfile::X86_64V2,
            &ptrace,
            Ok(AutoHost::Refused {
                why: "the probe's deadline passed".into(),
                dynamic: true,
                undecided: false,
            }),
        );
        assert_eq!(
            dynamic.log,
            vec![
                "x86-64-v3 is unavailable for this run (the probe's deadline passed); running \
                 x86-64-v2. Name --cpu-profile to choose the profile."
                    .to_owned()
            ]
        );
        assert_eq!(dynamic.choice.reason, ProfileReason::QualificationRefused);
        // Undecided emits its own reason and log line, never the
        // refused one: restoring QualificationRefused here fails.
        let undecided = chosen(
            CpuProfile::X86_64V2,
            &ptrace,
            Ok(AutoHost::Undecided {
                why: "calibration did not finish".into(),
            }),
        );
        assert_eq!(
            undecided.choice,
            choice(
                CpuProfile::X86_64V2,
                ProfileReason::QualificationUndecided,
                Some("calibration did not finish")
            )
        );
        assert_eq!(
            undecided.log,
            vec![
                "x86-64-v3 undecided for this run (calibration did not finish); \
                 running x86-64-v2. Name --cpu-profile to choose the profile."
                    .to_owned()
            ]
        );
        assert_eq!(
            serde_json::to_value(ProfileReason::QualificationUndecided).unwrap(),
            serde_json::json!("qualification-undecided")
        );
        assert_eq!(
            choose_auto_with(CpuProfile::X86_64V2, false, &ptrace, || Err("bad".into())),
            Err("bad".into())
        );
    }

    /// The order of auto's host answer, on hosts that report a hypervisor and
    /// hosts that do not: a forced refusal (fixed or dynamic) stands either
    /// way, with its words, before anything else is consulted, and only a
    /// dynamic one adds a line for the log; a forced hypervisor takes the reported
    /// hypervisor's branch, after this process's admission and before any
    /// qualification; unforced, the reported bit decides between that branch
    /// and qualifying. Nothing forced ever admits.
    #[test]
    fn a_forced_refusal_stands_on_a_host_that_reports_a_hypervisor() {
        let why = format!("{AUTO_HOST_TEST_ENV}=forced");
        let refused = |dynamic| ForcedHost::Refused {
            why: why.clone(),
            dynamic,
        };
        let ptrace = request("ptrace");
        for dynamic in [false, true] {
            // Decided before the admission, the hypervisor bit or the
            // qualification is consulted: each of those panics if asked.
            let first = measure_auto_host_with(
                Some(refused(dynamic)),
                || panic!("a forced refusal consulted this process's admission"),
                || panic!("a forced refusal consulted the hypervisor bit"),
                default_qualify_budget(),
                |_, _| panic!("a forced refusal qualified the host"),
            );
            // And on a host that reports a hypervisor, explicitly.
            let on_a_hypervisor = measure_auto_host_with(
                Some(refused(dynamic)),
                || false,
                || true,
                default_qualify_budget(),
                |_, _| panic!("a forced refusal qualified the host"),
            );
            for host in [first, on_a_hypervisor] {
                assert_eq!(
                    host,
                    AutoHost::Refused {
                        why: why.clone(),
                        dynamic,
                        undecided: false,
                    }
                );
                let auto =
                    choose_auto_with(CpuProfile::X86_64V2, false, &ptrace, || Ok(host)).unwrap();
                assert_eq!(
                    auto.choice,
                    ProfileChoice {
                        profile: CpuProfile::X86_64V2,
                        reason: ProfileReason::QualificationRefused,
                        detail: Some(why.clone()),
                    }
                );
                assert_eq!(
                    auto.log,
                    dynamic
                        .then(|| format!(
                            "x86-64-v3 is unavailable for this run ({why}); running x86-64-v2. \
                             Name --cpu-profile to choose the profile."
                        ))
                        .into_iter()
                        .collect::<Vec<_>>()
                );
            }
        }
        let qualified = || AutoHost::Admitted { cached: false };
        for reported in [false, true] {
            for admitted in [false, true] {
                let forced_hypervisor = measure_auto_host_with(
                    Some(ForcedHost::Hypervisor),
                    || admitted,
                    || reported,
                    default_qualify_budget(),
                    |_, _| panic!("a forced hypervisor qualified the host"),
                );
                let expected = if admitted {
                    AutoHost::Admitted { cached: true }
                } else {
                    AutoHost::Hypervisor
                };
                assert_eq!(
                    forced_hypervisor, expected,
                    "forced hypervisor, reported hypervisor {reported}, admitted {admitted}"
                );
                let unforced = measure_auto_host_with(
                    None,
                    || admitted,
                    || reported,
                    default_qualify_budget(),
                    |_, _| qualified(),
                );
                let expected = if !admitted && reported {
                    AutoHost::Hypervisor
                } else {
                    AutoHost::Admitted { cached: admitted }
                };
                assert_eq!(
                    unforced, expected,
                    "unforced, reported hypervisor {reported}, admitted {admitted}"
                );
            }
        }
        // Unforced on a reported hypervisor, the host is never qualified.
        assert_eq!(
            measure_auto_host_with(
                None,
                || false,
                || true,
                default_qualify_budget(),
                |_, _| panic!("a reported hypervisor qualified the host"),
            ),
            AutoHost::Hypervisor
        );
        // The values the variable forces are the ones tested above.
        let forced_from = |value: Option<&str>| forced_from(value.map(std::ffi::OsStr::new));
        assert_eq!(
            forced_from(Some("qualification-refused")),
            Ok(Some(ForcedHost::Refused {
                why: format!("{AUTO_HOST_TEST_ENV}=qualification-refused forced it"),
                dynamic: false,
            }))
        );
        assert_eq!(
            forced_from(Some("qualification-refused-dynamic")),
            Ok(Some(ForcedHost::Refused {
                why: format!("{AUTO_HOST_TEST_ENV}=qualification-refused-dynamic forced it"),
                dynamic: true,
            }))
        );
        assert_eq!(
            forced_from(Some("qualification-undecided")),
            Ok(Some(ForcedHost::Undecided {
                why: format!(
                    "{AUTO_HOST_TEST_ENV}=qualification-undecided forced it; \
                     the qualification did not finish"
                ),
            }))
        );
        assert_eq!(
            forced_from(Some("hypervisor")),
            Ok(Some(ForcedHost::Hypervisor))
        );
        assert_eq!(forced_from(None), Ok(None));
        assert!(forced_from(Some("admitted")).is_err());
    }

    /// A manifest's `cpu_profile` reads back as written, with the reasons'
    /// names; a field it does not know is refused. Only the reasons that
    /// depend on the host are host-drawn.
    #[test]
    fn a_profile_choice_round_trips_and_names_its_reason() {
        let reasons = [
            ProfileReason::Explicit,
            ProfileReason::Declared,
            ProfileReason::Admitted,
            ProfileReason::Hypervisor,
            ProfileReason::QualificationRefused,
            ProfileReason::QualificationUndecided,
            ProfileReason::RequestNotAdmissible,
        ];
        for reason in reasons {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::json!(reason.name())
            );
            assert_eq!(
                reason.host_dependent(),
                matches!(
                    reason.name(),
                    "admitted" | "hypervisor" | "qualification-refused" | "qualification-undecided"
                ),
                "{reason:?}"
            );
        }
        let choice = ProfileChoice {
            profile: CpuProfile::X86_64V2,
            reason: ProfileReason::QualificationRefused,
            detail: Some("AMX".into()),
        };
        let written = serde_json::to_value(&choice).unwrap();
        // One name everywhere a manifest speaks: the fresh psABI
        // choice and a pre-split manifest both say "x86-64-v2" here;
        // the era that tells the tables apart is the manifest
        // schema (and, for recordings, the recording version), not
        // a second spelling.
        assert_eq!(
            written,
            serde_json::json!({
                "profile": "x86-64-v2",
                "reason": "qualification-refused",
                "detail": "AMX",
            })
        );
        assert_eq!(
            serde_json::from_value::<ProfileChoice>(written).unwrap(),
            choice
        );
        assert_eq!(
            serde_json::to_value(ProfileChoice {
                profile: CpuProfile::X86_64V3,
                reason: ProfileReason::Admitted,
                detail: None,
            })
            .unwrap(),
            serde_json::json!({"profile": "x86-64-v3", "reason": "admitted"})
        );
        assert!(
            serde_json::from_value::<ProfileChoice>(serde_json::json!({
                "profile": "x86-64-v2",
                "reason": "explicit",
                "source": "flag",
            }))
            .is_err()
        );
    }

    #[test]
    fn host_profile_requires_interception_and_virtual_time() {
        let mut host = qualifying_host();
        assert_eq!(check_host_no_rdrand_cpuid(&host), Ok(()));
        host.0.get_mut(&(7, 0)).unwrap()[3] |= 1 << 15;
        assert!(
            check_host_no_rdrand_cpuid(&host)
                .unwrap_err()
                .contains("use a homogeneous CPU host")
        );
        host.0.get_mut(&(7, 0)).unwrap()[3] &= !(1 << 15);
        host.0.insert((0x8000_0000, 0), [0x8000_0026, 0, 0, 0]);
        host.0.insert((0x8000_0026, 0), [1 << 30, 0, 0, 0]);
        assert!(
            check_host_no_rdrand_cpuid(&host)
                .unwrap_err()
                .contains("use a homogeneous CPU host")
        );
        host.0.get_mut(&(0x8000_0026, 0)).unwrap()[0] = 0;
        assert_eq!(check_host_no_rdrand_cpuid(&host), Ok(()));
        // An unsupported leaf can alias a supported leaf; honor the maximum.
        host.0.get_mut(&(0x8000_0000, 0)).unwrap()[0] = 0x8000_0025;
        host.0.get_mut(&(0x8000_0026, 0)).unwrap()[0] = 1 << 30;
        assert_eq!(check_host_no_rdrand_cpuid(&host), Ok(()));
        assert_eq!(check_host_no_rdrand_request(&request("ptrace")), Ok(()));
        for backend in [
            "kvm",
            "dbt",
            "sabre",
            "liteinst",
            "in-guest-trap",
            "e9patch",
        ] {
            let refusal = check_host_no_rdrand_request(&request(backend)).unwrap_err();
            assert!(
                refusal.contains(&format!("--backend={backend}")),
                "{refusal}"
            );
            assert!(refusal.contains("use --backend=ptrace"), "{refusal}");
        }
        for (r, option) in [
            (
                AdmissionRequest {
                    virtualize_cpuid: false,
                    ..request("ptrace")
                },
                "--no-virtualize-cpuid",
            ),
            (
                AdmissionRequest {
                    virtualize_time: false,
                    ..request("ptrace")
                },
                "--no-virtualize-time",
            ),
            (
                AdmissionRequest {
                    strace_only: true,
                    ..request("ptrace")
                },
                "--strace-only",
            ),
            (
                AdmissionRequest {
                    namespace_only: true,
                    ..request("ptrace")
                },
                "--namespace-only",
            ),
        ] {
            let refusal =
                admit_host_no_rdrand_with(&r, || panic!("invalid request probed")).unwrap_err();
            assert!(refusal.contains(&format!("remove {option}")), "{refusal}");
        }
        // Only v3 binds qualified FPU register state and forbids gdb writes.
        let mut gdb = request("ptrace");
        gdb.gdbserver = true;
        assert_eq!(check_host_no_rdrand_request(&gdb), Ok(()));
    }

    #[test]
    fn host_profile_refuses_absent_faulting_and_requires_admission_to_launch() {
        let original = host_profile_affinity().unwrap();
        let mut config = detcore::Config {
            cpu_profile: CpuProfile::HostNoRdrand,
            ..Default::default()
        };
        let unadmitted = refuse_unadmitted_launch(&config, true).unwrap_err();
        assert!(unadmitted.reason.contains("did not verify CPUID faulting"));
        let simulated = "CPUID faulting is unavailable: ARCH_SET_CPUID(0) failed";
        let refusal =
            admit_host_no_rdrand_with(&request("ptrace"), || Err(simulated.into())).unwrap_err();
        assert_eq!(refusal, simulated);
        assert_eq!(
            affinity_cpus(&host_profile_affinity().unwrap()),
            affinity_cpus(&original)
        );
        assert!(refuse_unadmitted_launch(&config, true).is_err());

        // The source is chosen from the original mask, before a container or
        // cached worker has narrowed it. Admission restores the caller's mask.
        let source = admit_host_no_rdrand_with(&request("ptrace"), || Ok(())).unwrap();
        assert_eq!(source, affinity_cpus(&original)[0]);
        assert_eq!(
            affinity_cpus(&host_profile_affinity().unwrap()),
            affinity_cpus(&original)
        );
        assert!(refuse_unadmitted_launch(&config, true).is_err());
        config.cpu_profile_source = Some(source);
        for mode in [
            detcore_model::network_trace::NetworkTraceMode::Record,
            detcore_model::network_trace::NetworkTraceMode::Replay,
        ] {
            config.network_trace.mode = mode;
            let refusal = refuse_unadmitted_launch(&config, true).unwrap_err();
            assert!(refusal.reason.contains("record/replay is not supported"));
        }
        config.network_trace.mode = detcore_model::network_trace::NetworkTraceMode::Off;
        let other_config = config.clone();
        let original_cpus = affinity_cpus(&original);
        std::thread::spawn(move || {
            // A previously created library worker can have a wider or different
            // mask than admission's caller. The actual launch pins that worker.
            let other_cpu = *original_cpus.last().unwrap();
            let mut other = CpuSet::new();
            other.set(other_cpu).unwrap();
            sched_setaffinity(Pid::from_raw(0), &other).unwrap();
            assert_eq!(refuse_unadmitted_launch(&other_config, true), Ok(()));
            assert_eq!(affinity_cpus(&host_profile_affinity().unwrap()), [source]);
        })
        .join()
        .unwrap();
        assert_eq!(refuse_unadmitted_launch(&config, true), Ok(()));
        assert_eq!(affinity_cpus(&host_profile_affinity().unwrap()), [source]);
        assert!(refuse_unadmitted_launch(&config, false).is_err());
        config.virtualize_cpuid = false;
        assert!(refuse_unadmitted_launch(&config, true).is_err());
        config.virtualize_cpuid = true;
        config.virtualize_time = false;
        assert!(refuse_unadmitted_launch(&config, true).is_err());
        sched_setaffinity(Pid::from_raw(0), &original).unwrap();
    }

    #[test]
    fn host_profile_recordings_are_refused_before_v3_host_checks() {
        for profile in [CpuProfile::X86_64V2, CpuProfile::X86_64V3] {
            assert_eq!(check_record_or_replay(profile), Ok(()));
        }
        let refused = check_record_or_replay(CpuProfile::HostNoRdrand).unwrap_err();
        assert_eq!(refused.profile, CpuProfile::HostNoRdrand);
        assert!(refused.reason.contains("record/replay is not supported"));
        assert!(
            refused
                .reason
                .contains("hermit run --cpu-profile=host-no-rdrand --verify")
        );
        assert_eq!(
            precheck_replay(CpuProfile::HostNoRdrand, None, None),
            Err(refused)
        );
        assert_eq!(
            CpuProfileRefusal::new(CpuProfile::HostNoRdrand, "no faulting").to_string(),
            "--cpu-profile host-no-rdrand refused: no faulting"
        );
    }

    /// Recording on the legacy table is refused by name: it exists
    /// for pre-split recordings and documents, and a fresh default
    /// is the psABI table.
    #[test]
    fn recording_the_legacy_table_is_refused() {
        let refused = check_record(CpuProfile::X86_64V2LegacyBroadwell).unwrap_err();
        assert!(refused.reason.contains("cannot be recorded"), "{refused}");
        assert_eq!(check_record(CpuProfile::X86_64V2), Ok(()));
    }

    /// A psABI-v2 recording binds its table digest: the right one
    /// passes, a wrong or absent one is refused by name, so a future
    /// table change cannot silently replay it elsewhere.
    #[test]
    fn psabi_v2_replay_requires_the_recorded_table_digest() {
        let profile = CpuProfile::X86_64V2;
        let config = detcore::Config {
            cpu_profile: profile,
            ..Default::default()
        };
        let digest = crate::record::hex_digest(&detcore::virtual_cpuid_digest(&config));
        assert_eq!(check_recorded_table_digest(profile, Some(&digest)), Ok(()));
        let wrong = check_recorded_table_digest(profile, Some("00")).unwrap_err();
        assert!(wrong.reason.contains("CPUID table digest"), "{wrong}");
        let absent = check_recorded_table_digest(profile, None).unwrap_err();
        assert!(
            absent.reason.contains("carries no CPUID table digest"),
            "{absent}"
        );
    }

    /// The launch certificate, in one process (no other test admits v3): a v3
    /// configuration with facts but no admission is refused; a refused
    /// request neither probes nor forbids floating-point writes; an admission
    /// forbids them before it is visible, and then exactly the admitted facts
    /// launch, on ptrace only.
    #[test]
    fn only_the_admitted_facts_launch_and_the_write_ban_comes_first() {
        let host = HostXstate {
            vendor: [1, 2, 3],
            signature: 0x00b1_0f11,
            xcr0: 0x2e7,
            xsave_leaves: vec![[0, 0x2e7, 0x988, 0x988, 0]],
            xcomp_supp: 0x2e7,
            xcomp_perm: 0x2e7,
            xcomp_guest_perm: 0x2e7,
            xfeature_max: 20,
            probe_cases: 33,
            probe_forced_exit: false,
        };
        let mut config = detcore::Config {
            cpu_profile: detcore_model::cpu_profile::CpuProfile::X86_64V3,
            cpu_profile_host: Some(host.clone()),
            ..Default::default()
        };
        let unadmitted = refuse_unadmitted_launch(&config, true).unwrap_err();
        assert!(
            unadmitted.reason.contains("did not qualify"),
            "{unadmitted}"
        );
        let v2 = detcore::Config {
            cpu_profile: CpuProfile::X86_64V2,
            ..Default::default()
        };
        assert_eq!(refuse_unadmitted_launch(&v2, false), Ok(()));

        let refused = admit_with(&request("kvm"), || {
            panic!("a refused request probed the host")
        });
        assert!(refused.is_err());
        assert!(!safeptrace::fpu_register_writes_forbidden());
        assert!(ADMITTED.get().is_none());

        let report = xstate_probe::ProbeReport {
            cpu: 3,
            xcr0: 0x2e7,
            cases: 33,
            cells: 396,
            repetitions: 32,
            certified_pairs: 12672,
            forced_exit: false,
            reload_bound: 0,
            cpuid_min_cycles: 0,
            calibration: String::new(),
            retried_references: 0,
            retried_reloads: 0,
            retried_exits: 0,
            counter_reopens: 0,
        };
        let admitted = admit_with(&request("ptrace"), || {
            // The ban is not yet in force while the host qualifies.
            assert!(!safeptrace::fpu_register_writes_forbidden());
            Ok(QualifiedHost {
                qualification: (report.clone(), host.clone()),
                cached: false,
            })
        });
        assert_eq!(
            admitted,
            Ok(QualifiedHost {
                qualification: (report, host.clone()),
                cached: false,
            })
        );
        // A second admission is the pin, and counts as cached even
        // though its calibration text says nothing of the kind.
        let pinned = admit_with(&request("ptrace"), || {
            panic!("a pinned admission probed the host")
        })
        .unwrap();
        assert!(pinned.cached);
        assert!(safeptrace::fpu_register_writes_forbidden());
        assert_eq!(refuse_unadmitted_launch(&config, true), Ok(()));
        assert!(refuse_unadmitted_launch(&config, false).is_err());
        let mut other = host;
        other.probe_cases = 0;
        config.cpu_profile_host = Some(other);
        let forged = refuse_unadmitted_launch(&config, true).unwrap_err();
        assert!(
            forged
                .reason
                .contains("not the ones this process qualified"),
            "{forged}"
        );
        config.cpu_profile_host = None;
        assert!(refuse_unadmitted_launch(&config, true).is_err());
    }

    /// Replay admission rechecks fixed facts and sets the write ban,
    /// without a probe step that load could leave unfinished.
    #[test]
    fn a_busy_replay_uses_the_recorded_admission() {
        let recorded = HostXstate {
            vendor: [1, 2, 3],
            signature: 0x00b1_0f11,
            xcr0: 0x2e7,
            xsave_leaves: vec![[0, 0x2e7, 0x988, 0x988, 0]],
            xcomp_supp: 0x2e7,
            xcomp_perm: 0x2e7,
            xcomp_guest_perm: 0x2e7,
            xfeature_max: 20,
            probe_cases: 33,
            probe_forced_exit: false,
        };
        let cell = std::sync::OnceLock::new();
        let banned = std::cell::Cell::new(false);
        assert_eq!(
            admit_recorded_with(
                &cell,
                &request("ptrace"),
                &recorded,
                || Ok(recorded.xcr0),
                || banned.set(true),
            ),
            Ok(())
        );
        assert!(banned.get());
        let mut other = recorded.clone();
        other.signature = 9;
        assert!(
            admit_recorded_with(&cell, &request("ptrace"), &other, || Ok(other.xcr0), || {})
                .unwrap_err()
                .contains("different host facts")
        );
        let mut vm = recorded.clone();
        vm.probe_forced_exit = true;
        assert_eq!(
            first_difference(&recorded, &vm),
            Some("the qualification it passed")
        );
        let mut fewer = recorded.clone();
        fewer.probe_cases = 32;
        assert_eq!(
            first_difference(&fewer, &recorded),
            Some("the qualification it passed")
        );
        assert!(facts_admitted(&recorded, None, Some(&recorded)));
        assert!(!facts_admitted(&other, None, Some(&recorded)));
        if let Ok(xcr0) = fixed_host_checks() {
            let host = host_facts(
                xstate_probe::expected_case_count(xcr0) as u32,
                under_hypervisor(),
            )
            .unwrap();
            let config = detcore::Config {
                cpu_profile: CpuProfile::X86_64V3,
                cpu_profile_host: Some(host.clone()),
                ..Default::default()
            };
            let digest = cpu_table_digest(&config);
            assert!(precheck_replay(CpuProfile::X86_64V3, Some(&host), Some(&digest)).is_ok());
            let mut changed = host.clone();
            changed.probe_forced_exit = !changed.probe_forced_exit;
            {
                assert!(
                    precheck_replay(CpuProfile::X86_64V3, Some(&changed), Some(&digest))
                        .unwrap_err()
                        .to_string()
                        .contains("the qualification it passed")
                );
                let mut fewer = host.clone();
                fewer.probe_cases -= 1;
                assert!(
                    precheck_replay(CpuProfile::X86_64V3, Some(&fewer), Some(&digest))
                        .unwrap_err()
                        .to_string()
                        .contains("the qualification it passed")
                );
            }
        }
        let fresh = std::sync::OnceLock::new();
        assert!(
            admit_recorded_with(&fresh, &request("ptrace"), &recorded, || Ok(0x207), || {})
                .unwrap_err()
                .contains("differs from the recording's in XCR0")
        );
    }

    #[test]
    fn a_replay_host_is_compared_fact_by_fact() {
        let recorded = HostXstate {
            vendor: [1, 2, 3],
            signature: 0x00b1_0f11,
            xcr0: 0x2e7,
            xsave_leaves: vec![[0, 0x2e7, 0x988, 0x988, 0]],
            xcomp_supp: 0x2e7,
            xcomp_perm: 0x2e7,
            xcomp_guest_perm: 0x2e7,
            xfeature_max: 20,
            probe_cases: 33,
            probe_forced_exit: false,
        };
        assert_eq!(first_difference(&recorded, &recorded.clone()), None);
        let differs = |f: fn(&mut HostXstate)| {
            let mut other = recorded.clone();
            f(&mut other);
            first_difference(&recorded, &other)
        };
        assert_eq!(differs(|h| h.vendor[0] = 9), Some("the CPU vendor"));
        assert_eq!(
            differs(|h| h.signature = 0x00a1_0f11),
            Some("the CPU family, model or stepping")
        );
        assert_eq!(differs(|h| h.xcr0 = 0x207), Some("XCR0"));
        assert_eq!(
            differs(|h| h.xsave_leaves[0][2] = 0xa88),
            Some("the XSAVE layout (CPUID leaf 0xD)")
        );
        assert_eq!(
            differs(|h| h.xcomp_perm = 0x207),
            Some("the ARCH_GET_XCOMP masks")
        );
        assert_eq!(differs(|h| h.xfeature_max = 19), Some("XFEATURE_MAX"));
        assert_eq!(
            differs(|h| h.probe_forced_exit = true),
            Some("the qualification it passed")
        );
        assert_eq!(
            CpuProfileRefusal::new(CpuProfile::X86_64V3, "why").to_string(),
            "--cpu-profile x86-64-v3 refused: why"
        );
    }

    /// The XINUSE refusal gains a remedy line and nothing else: the
    /// measured first line stays byte-identical, C-library suffix
    /// included, because classifiers match that line. Every other
    /// refusal keeps its old message exactly.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_xinuse_refusal_names_the_working_path_below_its_measured_line() {
        use detcore_model::cpu_profile::V3_XINUSE_DECLARED_REMEDY;
        use detcore_model::cpu_profile::V3_XINUSE_NAMED_REMEDY;

        let reason = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 \
                      against 0x2e7, first difference at save-area byte 512 (case \
                      XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) \
                      (host CPU GenuineIntel family 0x6 model 0x8f stepping 0x8, \
                      microcode 0x2b000620 on cpu0)";
        let declared = v3_run_refusal_message(reason, Some(ProfileReason::Declared), None);
        assert_eq!(
            declared,
            format!("--cpu-profile x86-64-v3 refused: {reason}\n{V3_XINUSE_DECLARED_REMEDY}")
        );
        assert!(V3_XINUSE_DECLARED_REMEDY.contains("--image and --cpu-profile=x86-64-v2"));
        // A named v3, and a choice nobody recorded, get the shorter
        // form: it must not claim the program needs v3.
        for who in [Some(ProfileReason::Explicit), None] {
            let named = v3_run_refusal_message(reason, who, None);
            assert_eq!(
                named,
                format!("--cpu-profile x86-64-v3 refused: {reason}\n{V3_XINUSE_NAMED_REMEDY}")
            );
        }
        assert!(!V3_XINUSE_NAMED_REMEDY.contains("needs x86-64-v3"));
        // The decided-cached form and the C-library suffix stay on
        // the first line, where the host-fact classifier expects
        // them; the remedy still follows below.
        let cached = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd \
                      against 0x2ff (decided-cached: boot 1234-boot) \
                      (host CPU Vendor, microcode 0x1 on cpu0)"
            .to_owned();
        let with_libc = v3_run_refusal_message(
            &cached,
            Some(ProfileReason::Declared),
            Some(Path::new("/usr/lib64/libc.so.6")),
        );
        let (first, remedy) = with_libc.split_once('\n').expect("two lines");
        assert_eq!(
            first,
            format!(
                "--cpu-profile x86-64-v3 refused: {cached}; auto chose x86-64-v3 because \
                 the C library at /usr/lib64/libc.so.6 declares that it needs x86-64-v3 \
                 or above; pass --cpu-profile=x86-64-v2 if the guest really runs at \
                 x86-64-v2"
            )
        );
        assert_eq!(remedy, V3_XINUSE_DECLARED_REMEDY);
        // All three measured instabilities earn the remedy. A
        // declared or named v3 still probes under a hypervisor, so
        // the exit and repetition forms reach real users too.
        for instability in [
            "XINUSE is not stable across a hypervisor exit: XSTATE_BV 0x2fd against 0x2ff",
            "XINUSE is not stable across repetitions: the reference image changed at \
             repetition 3 (case XrstorInit of component 1, peer DirtyPkruDiffers, \
             MXCSR 0x3f80)",
        ] {
            assert_eq!(
                v3_run_refusal_message(instability, Some(ProfileReason::Declared), None),
                format!(
                    "--cpu-profile x86-64-v3 refused: {instability}\n\
                     {V3_XINUSE_DECLARED_REMEDY}"
                )
            );
            assert_eq!(
                v3_run_refusal_message(instability, Some(ProfileReason::Explicit), None),
                format!(
                    "--cpu-profile x86-64-v3 refused: {instability}\n\
                     {V3_XINUSE_NAMED_REMEDY}"
                )
            );
        }
        // Other refusals have other working paths, so they don't
        // borrow this one.
        for other in [
            "only the ptrace backend is qualified",
            "the interrupts-taken counter failed calibration: the counter saw 1",
            "XCR0 0x802e7 enables components the XINUSE probe does not cover (it covers 0x2ff)",
        ] {
            assert_eq!(
                v3_run_refusal_message(other, Some(ProfileReason::Declared), None),
                format!("--cpu-profile x86-64-v3 refused: {other}")
            );
        }
    }

    #[test]
    fn kernels_before_5_16_are_refused() {
        assert_eq!(kernel_version("7.1.3-0_fbk0_0_g295ad0959f34"), Some((7, 1)));
        assert_eq!(check_kernel("5.16.0"), Ok(()));
        assert_eq!(check_kernel("6.4.3-0_fbk20"), Ok(()));
        assert!(check_kernel("5.15.120").is_err());
        assert!(check_kernel("4.18.0-553.el8").is_err());
        assert!(check_kernel("garbage").is_err());
    }

    struct FakeHost(BTreeMap<(u32, u32), [u32; 4]>);

    impl HostCpuid for FakeHost {
        fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
            self.0.get(&(leaf, subleaf)).copied().unwrap_or([0; 4])
        }
    }

    /// A bare-metal-shaped host with every v3 bit, AMD with XSAVEERPTR.
    fn qualifying_host() -> FakeHost {
        let mut regs = BTreeMap::new();
        regs.insert((0, 0), [0xd, 0x6874_7541, 0x444d_4163, 0x6974_6e65]);
        regs.insert((0x8000_0000, 0), [0x8000_0008, 0, 0, 0]);
        regs.insert((0x8000_0008, 0), [0, 1 << 2, 0, 0]);
        for &(leaf, subleaf, register, bits) in &detcore::v3_feature_words() {
            regs.entry((leaf, subleaf)).or_insert([0; 4])[register] |= bits;
        }
        regs.get_mut(&(1, 0)).unwrap()[2] |= 1 << 27;
        FakeHost(regs)
    }

    #[test]
    fn a_host_with_every_v3_bit_qualifies_and_removing_any_one_is_named() {
        let words = detcore::v3_feature_words();
        let host = qualifying_host();
        assert_eq!(check_host_cpuid(&host, &words), Ok(()));
        // The hypervisor bit is not required: v3 clears it.
        assert!(words.iter().all(|&(leaf, _, register, bits)| !(leaf == 1
            && register == 2
            && bits & (1 << 31) != 0)));
        let mut checked = 0;
        for &(leaf, subleaf, register, bits) in &words {
            for bit in (0..32).filter(|b| bits & (1 << b) != 0) {
                let mut host = qualifying_host();
                host.0.get_mut(&(leaf, subleaf)).unwrap()[register] &= !(1 << bit);
                if leaf == 1 && register == 2 && bit == 27 {
                    continue; // OSXSAVE: refused by its own check, below
                }
                let refusal = check_host_cpuid(&host, &words).unwrap_err();
                assert!(
                    refusal.contains(&format!(
                        "leaf {leaf:#x}.{subleaf} {} bit {bit}",
                        REGISTER_NAMES[register]
                    )),
                    "{refusal}"
                );
                checked += 1;
            }
        }
        let advertised: u32 = words.iter().map(|&(_, _, _, bits)| bits.count_ones()).sum();
        // Every advertised bit but OSXSAVE, which has its own check.
        assert_eq!(checked, advertised - 1);
    }

    /// The kernel-module pointer is given only on a VM before Linux 6.17, and
    /// only after an error that reports missing faulting and lacks it already.
    #[test]
    fn cpuid_faulting_vm_pointer_needs_a_hypervisor_and_a_kernel_before_6_17() {
        let mut vm = qualifying_host();
        vm.0.get_mut(&(1, 0)).unwrap()[2] |= 1 << 31;
        let pointer = cpuid_faulting_vm_pointer(&vm, "6.16.1-0_fbk5_0_g0e127f210adc").unwrap();
        assert!(pointer.contains(CPUID_FAULTING_VM_SCRIPT), "{pointer}");
        assert!(pointer.contains("Linux 6.16.1-0_fbk5"), "{pointer}");
        assert!(cpuid_faulting_vm_pointer(&vm, "5.19.0").is_some());
        assert_eq!(cpuid_faulting_vm_pointer(&vm, "6.17.0"), None);
        assert_eq!(cpuid_faulting_vm_pointer(&vm, "7.1.3-0_fbk0"), None);
        assert_eq!(cpuid_faulting_vm_pointer(&vm, "garbage"), None);
        let bare_metal = qualifying_host();
        assert_eq!(cpuid_faulting_vm_pointer(&bare_metal, "6.16.1"), None);

        // Host-independent cases of the note: no matching message, or a
        // message that already names the script.
        assert_eq!(
            missing_cpuid_faulting_note(&["permission denied".to_string()]),
            None
        );
        assert_eq!(
            missing_cpuid_faulting_note(&[format!(
                "CPUID faulting is unavailable: ARCH_SET_CPUID(0) failed; {pointer}"
            )]),
            None
        );
    }

    #[test]
    fn osxsave_hybrid_parts_and_old_amd_are_refused() {
        let words = detcore::v3_feature_words();
        let mut host = qualifying_host();
        host.0.get_mut(&(1, 0)).unwrap()[2] &= !(1 << 27);
        assert!(check_host_cpuid(&host, &words).is_err());
        let mut host = qualifying_host();
        host.0.get_mut(&(7, 0)).unwrap()[3] |= 1 << 15;
        assert!(
            check_host_cpuid(&host, &words)
                .unwrap_err()
                .contains("hybrid")
        );
        let mut host = qualifying_host();
        host.0.get_mut(&(0x8000_0008, 0)).unwrap()[1] = 0;
        assert!(
            check_host_cpuid(&host, &words)
                .unwrap_err()
                .contains("XSAVEERPTR")
        );
    }

    /// On a host that is not x86-64, `--cpu-profile auto` names the default
    /// profile for an ELF64 image built for that host's machine, and for its
    /// program interpreter, instead of refusing it as not x86-64. An x86-64
    /// host still refuses such an image, every host still refuses a file
    /// that is not an ELF64 image, and a missing interpreter is still
    /// refused by name.
    #[test]
    fn auto_names_the_default_for_an_image_of_a_host_that_is_not_x86_64() {
        let directory = tempfile::tempdir().unwrap();
        // A little-endian ELF64 executable for `machine`, naming `interpreter`
        // in a PT_INTERP right after its one program header, if any.
        let image = |name: &str, machine: u16, interpreter: Option<&std::path::Path>| {
            let mut bytes = vec![0_u8; 64];
            bytes[..4].copy_from_slice(b"\x7fELF");
            bytes[4] = 2; // ELFCLASS64
            bytes[5] = 1; // ELFDATA2LSB
            bytes[6] = 1; // EV_CURRENT
            bytes[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
            bytes[18..20].copy_from_slice(&machine.to_le_bytes());
            bytes[20..24].copy_from_slice(&1_u32.to_le_bytes());
            bytes[52..54].copy_from_slice(&64_u16.to_le_bytes()); // e_ehsize
            bytes[54..56].copy_from_slice(&56_u16.to_le_bytes()); // e_phentsize
            if let Some(interpreter) = interpreter {
                bytes[32..40].copy_from_slice(&64_u64.to_le_bytes()); // e_phoff
                bytes[56..58].copy_from_slice(&1_u16.to_le_bytes()); // e_phnum
                let mut name = interpreter.as_os_str().as_encoded_bytes().to_vec();
                name.push(0);
                let mut header = vec![0_u8; 56];
                header[..4].copy_from_slice(&3_u32.to_le_bytes()); // PT_INTERP
                header[8..16].copy_from_slice(&120_u64.to_le_bytes()); // p_offset
                header[32..40].copy_from_slice(&(name.len() as u64).to_le_bytes());
                bytes.extend(header);
                bytes.extend(name);
            }
            let path = directory.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        let loader = image("loader", super::EM_AARCH64, None);
        let program = image("program", super::EM_AARCH64, Some(&loader));
        let (profile, _) = super::resolve_auto_on(super::EM_AARCH64, &program, same)
            .expect("an aarch64 image on an aarch64 host resolves");
        assert_eq!(profile, super::CpuProfile::X86_64V2);
        let why = super::resolve_auto_on(super::EM_X86_64, &program, same).unwrap_err();
        assert!(why.contains("not an x86-64 ELF64 image"), "{why}");
        let text = directory.path().join("text");
        std::fs::write(&text, b"not an image\n").unwrap();
        let why = super::resolve_auto_on(super::EM_X86_64, &text, same).unwrap_err();
        assert!(why.contains("not an x86-64 ELF64 image"), "{why}");
        let why = super::resolve_auto_on(super::EM_AARCH64, &text, same).unwrap_err();
        assert!(why.contains("neither a little-endian ELF64 image"), "{why}");
        let orphan = image(
            "orphan",
            super::EM_AARCH64,
            Some(&directory.path().join("no-such-loader")),
        );
        let why = super::resolve_auto_on(super::EM_AARCH64, &orphan, same).unwrap_err();
        assert!(why.contains("no-such-loader"), "{why}");
    }

    // Full little-endian ELF64 fixtures for the interpreter-only regressions.
    fn auto_interpreter_image(
        directory: &std::path::Path,
        name: &str,
        machine: u16,
        interpreter: Option<&std::path::Path>,
    ) -> std::path::PathBuf {
        let mut bytes = vec![0_u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2; // ELFCLASS64
        bytes[5] = 1; // ELFDATA2LSB
        bytes[6] = 1; // EV_CURRENT
        bytes[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes[20..24].copy_from_slice(&1_u32.to_le_bytes());
        bytes[52..54].copy_from_slice(&64_u16.to_le_bytes()); // e_ehsize
        bytes[54..56].copy_from_slice(&56_u16.to_le_bytes()); // e_phentsize
        if let Some(interpreter) = interpreter {
            bytes[32..40].copy_from_slice(&64_u64.to_le_bytes()); // e_phoff
            bytes[56..58].copy_from_slice(&1_u16.to_le_bytes()); // e_phnum
            let mut name = interpreter.as_os_str().as_encoded_bytes().to_vec();
            name.push(0);
            let mut header = vec![0_u8; 56];
            header[..4].copy_from_slice(&3_u32.to_le_bytes()); // PT_INTERP
            header[8..16].copy_from_slice(&120_u64.to_le_bytes()); // p_offset
            header[32..40].copy_from_slice(&(name.len() as u64).to_le_bytes());
            bytes.extend(header);
            bytes.extend(name);
        }
        let path = directory.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn auto_refuses_a_truncated_interpreter_on_a_host_that_is_not_x86_64() {
        let directory = tempfile::tempdir().unwrap();
        let loader = auto_interpreter_image(directory.path(), "loader", super::EM_AARCH64, None);
        let program = auto_interpreter_image(
            directory.path(),
            "program",
            super::EM_AARCH64,
            Some(&loader),
        );
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        assert_eq!(
            super::resolve_auto_on(super::EM_AARCH64, &program, same)
                .unwrap()
                .0,
            super::CpuProfile::X86_64V2
        );
        let mut bytes = std::fs::read(&loader).unwrap();
        assert_eq!(bytes.len(), 64);
        bytes.truncate(20); // The machine word remains, but the ELF64 header does not.
        std::fs::write(&loader, bytes).unwrap();
        assert_eq!(
            super::resolve_auto_on(super::EM_AARCH64, &program, same),
            Err(format!(
                "its program interpreter {} is unreadable, or neither a little-endian ELF64 image \
                 for this aarch64 host nor an x86-64 one",
                loader.display()
            ))
        );
    }

    #[test]
    fn auto_refuses_a_foreign_interpreter_on_a_host_that_is_not_x86_64() {
        let directory = tempfile::tempdir().unwrap();
        let loader = auto_interpreter_image(directory.path(), "loader", super::EM_AARCH64, None);
        let program = auto_interpreter_image(
            directory.path(),
            "program",
            super::EM_AARCH64,
            Some(&loader),
        );
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        assert_eq!(
            super::resolve_auto_on(super::EM_AARCH64, &program, same)
                .unwrap()
                .0,
            super::CpuProfile::X86_64V2
        );
        // A complete ELF64 header for RISC-V, not an unreadable or short file.
        auto_interpreter_image(directory.path(), "loader", 243, None); // EM_RISCV
        assert_eq!(std::fs::metadata(&loader).unwrap().len(), 64);
        assert_eq!(
            super::resolve_auto_on(super::EM_AARCH64, &program, same),
            Err(format!(
                "its program interpreter {} is unreadable, or neither a little-endian ELF64 image \
                 for this aarch64 host nor an x86-64 one",
                loader.display()
            ))
        );
    }

    /// `--cpu-profile auto` follows a valid script chain (script to
    /// script to an ELF image) through every hop, and refuses a chain
    /// longer than the bound and a `#!` line naming no interpreter.
    #[test]
    fn auto_follows_a_script_chain_and_refuses_an_unbounded_one() {
        use std::io::Write as _;
        let directory = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let script = |name: &str, interpreter: &std::path::Path| {
            let path = directory.path().join(name);
            let mut file = std::fs::File::create(&path).unwrap();
            writeln!(file, "#!{}", interpreter.display()).unwrap();
            path
        };
        // A -> B -> the test binary (an ELF image): both hops followed.
        let b = script("b", &exe);
        let a = script("a", &b);
        let (profile, _) = super::resolve_auto(&a, |path| Some(path.to_path_buf()))
            .expect("a valid chain resolves");
        assert_eq!(profile, super::CpuProfile::X86_64V2);
        // Every hop mapped through the caller's view: the same chain with
        // its interpreter names mapped onto the files above (the image
        // linked into the mapped view).
        std::os::unix::fs::symlink(&exe, directory.path().join(exe.file_name().unwrap())).unwrap();
        let (mapped, _) = super::resolve_auto(&a, |guest| {
            // The view maps the chain's own names; system paths (the
            // image's program interpreter) stay as they are.
            if guest.starts_with("/tmp") || guest.parent() == exe.parent() {
                Some(directory.path().join(guest.file_name().unwrap()))
            } else {
                Some(guest.to_path_buf())
            }
        })
        .expect("a mapped chain resolves");
        assert_eq!(mapped, super::CpuProfile::X86_64V2);
        // A self-referring script is a chain past the bound, refused.
        let loop_path = directory.path().join("loop");
        std::fs::write(&loop_path, format!("#!{}\n", loop_path.display())).unwrap();
        let why = super::resolve_auto(&loop_path, |path| Some(path.to_path_buf())).unwrap_err();
        assert!(why.contains("script chain longer"), "{why}");
        // A `#!` line naming no interpreter (NUL first) is declined.
        let declined = directory.path().join("declined");
        std::fs::write(&declined, b"#!\0/bin/sh\n").unwrap();
        let why = super::resolve_auto(&declined, |path| Some(path.to_path_buf())).unwrap_err();
        assert!(why.contains("names no interpreter"), "{why}");
        // An interpreter hidden by a mount with no source refuses, rather
        // than classifying the host file its target shadows.
        let why = super::resolve_auto(&a, |_| None).unwrap_err();
        assert!(why.contains("is hidden by a mount"), "{why}");
    }

    /// A little-endian x86-64 ELF64 image naming `interpreter` in its
    /// `PT_INTERP`, and declaring `needed` (`GNU_PROPERTY_X86_ISA_1_NEEDED`
    /// bits) in the `NT_GNU_PROPERTY_TYPE_0` note of a `PT_GNU_PROPERTY`
    /// segment; with `malformed`, that segment ends in a truncated note
    /// header, which a strict read cannot decide.
    pub(crate) fn isa_image(
        interpreter: Option<&std::path::Path>,
        needed: Option<u32>,
        malformed: bool,
    ) -> Vec<u8> {
        let mut segments = Vec::new();
        if let Some(interpreter) = interpreter {
            let mut name = interpreter.as_os_str().as_encoded_bytes().to_vec();
            name.push(0);
            segments.push((3_u32, name, 1_u64)); // PT_INTERP
        }
        if let Some(bits) = needed {
            let mut note = Vec::new();
            note.extend_from_slice(&4_u32.to_le_bytes()); // n_namesz
            note.extend_from_slice(&16_u32.to_le_bytes()); // n_descsz
            note.extend_from_slice(&5_u32.to_le_bytes()); // NT_GNU_PROPERTY_TYPE_0
            note.extend_from_slice(b"GNU\0");
            note.extend_from_slice(&0xc000_8002_u32.to_le_bytes()); // GNU_PROPERTY_X86_ISA_1_NEEDED
            note.extend_from_slice(&4_u32.to_le_bytes()); // pr_datasz
            note.extend_from_slice(&bits.to_le_bytes());
            note.extend_from_slice(&[0; 4]); // ELF64 pads a property to 8 bytes.
            if malformed {
                note.extend_from_slice(&[0; 8]);
            }
            segments.push((0x6474_e553, note, 8)); // PT_GNU_PROPERTY
        }
        let mut file = vec![0_u8; 64];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 2; // ELFCLASS64
        file[5] = 1; // ELFDATA2LSB
        file[6] = 1; // EV_CURRENT
        file[16..18].copy_from_slice(&3_u16.to_le_bytes()); // ET_DYN
        file[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        file[20..24].copy_from_slice(&1_u32.to_le_bytes());
        file[32..40].copy_from_slice(&64_u64.to_le_bytes()); // e_phoff
        file[52..54].copy_from_slice(&64_u16.to_le_bytes()); // e_ehsize
        file[54..56].copy_from_slice(&56_u16.to_le_bytes()); // e_phentsize
        file[56..58].copy_from_slice(&(segments.len() as u16).to_le_bytes());
        // The contents follow the program headers, each segment 8-aligned.
        let start = 64 + 56 * segments.len();
        let mut data = Vec::new();
        for (kind, contents, align) in &segments {
            let offset = (start + data.len()) as u64;
            let size = (contents.len() as u64).to_le_bytes();
            let mut entry = [0_u8; 56];
            entry[..4].copy_from_slice(&kind.to_le_bytes());
            entry[8..16].copy_from_slice(&offset.to_le_bytes()); // p_offset
            entry[16..24].copy_from_slice(&offset.to_le_bytes()); // p_vaddr
            entry[32..40].copy_from_slice(&size); // p_filesz
            entry[40..48].copy_from_slice(&size); // p_memsz
            entry[48..56].copy_from_slice(&align.to_le_bytes());
            file.extend_from_slice(&entry);
            data.extend_from_slice(contents);
            data.resize(data.len().next_multiple_of(8), 0);
        }
        file.extend(data);
        file
    }

    /// Writes `bytes` at `path`, making its directory.
    pub(crate) fn put(path: &std::path::Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// `resolve_auto` reads the executable and its interpreter alone:
    /// a C library beside the interpreter declaring x86-64-v3 does not
    /// move its answer (the chooser accounts for it, where the run's
    /// CPUID mode is known), while [`libc_needs_v3`] on the same
    /// layout reports it.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn auto_resolution_reads_no_c_library() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        let loader = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        put(&loader, &isa_image(None, None, false));
        let program = root.join("program");
        put(&program, &isa_image(Some(&loader), None, false));
        put(
            &root.join("lib64").join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b111), false),
        );
        assert!(libc_needs_v3(&program, same));
        let (resolved, _) = super::resolve_auto_on(super::EM_X86_64, &program, same).unwrap();
        assert_eq!(resolved, CpuProfile::X86_64V2);
    }

    /// Where only the C library declares x86-64-v3, auto declares
    /// x86-64-v3 (admitted or refused by name afterwards) for a run
    /// presenting a virtual CPU, and keeps the unmarked choice --
    /// recording the C library in its detail -- where the guest
    /// sees the host's real CPU. `hermit record start` always
    /// declares, never asking the host.
    #[test]
    fn auto_where_only_the_c_library_needs_v3() {
        let unasked = || -> Result<AutoHost, String> { panic!("the host was asked") };
        let declared_libc = AutoChoice {
            choice: ProfileChoice {
                profile: CpuProfile::X86_64V3,
                reason: ProfileReason::Declared,
                detail: Some(LIBC_V3_DETAIL.to_owned()),
            },
            log: Vec::new(),
        };
        for backend in ["ptrace", "kvm", "dbt", "liteinst", "in-guest-trap"] {
            assert_eq!(
                choose_auto_with(CpuProfile::X86_64V2, true, &request(backend), unasked).unwrap(),
                declared_libc,
                "{backend}"
            );
        }
        let gdbserver = AdmissionRequest {
            gdbserver: true,
            ..request("ptrace")
        };
        assert_eq!(
            choose_auto_with(CpuProfile::X86_64V2, true, &gdbserver, unasked).unwrap(),
            declared_libc,
            "gdbserver"
        );
        assert_eq!(declared_libc.choice.because(), LIBC_V3_DETAIL);
        for (name, host_request) in [
            ("sabre", request("sabre")),
            (
                "namespace-only",
                AdmissionRequest {
                    namespace_only: true,
                    ..request("ptrace")
                },
            ),
            (
                "no-virtualize-cpuid",
                AdmissionRequest {
                    virtualize_cpuid: false,
                    ..request("ptrace")
                },
            ),
            (
                "strace-only",
                AdmissionRequest {
                    strace_only: true,
                    ..request("ptrace")
                },
            ),
        ] {
            let auto =
                choose_auto_with(CpuProfile::X86_64V2, true, &host_request, unasked).unwrap();
            assert_eq!(auto.choice.profile, CpuProfile::X86_64V2, "{name}");
            assert_eq!(
                auto.choice.reason,
                ProfileReason::RequestNotAdmissible,
                "{name}"
            );
            let detail = auto.choice.detail.expect("a recorded reason");
            assert!(detail.starts_with(LIBC_V3_DETAIL), "{name}: {detail}");
            let unmarked =
                choose_auto_with(CpuProfile::X86_64V2, false, &host_request, unasked).unwrap();
            assert!(
                !unmarked
                    .choice
                    .detail
                    .as_deref()
                    .unwrap_or_default()
                    .contains(LIBC_V3_DETAIL),
                "{name} unmarked"
            );
        }
        for (needs, libc_v3, profile, detail) in [
            (CpuProfile::X86_64V2, false, CpuProfile::X86_64V2, None),
            (CpuProfile::X86_64V3, false, CpuProfile::X86_64V3, None),
            (CpuProfile::X86_64V3, true, CpuProfile::X86_64V3, None),
            (
                CpuProfile::X86_64V2,
                true,
                CpuProfile::X86_64V3,
                Some(LIBC_V3_DETAIL.to_owned()),
            ),
        ] {
            assert_eq!(
                choose_record_auto(needs, libc_v3),
                AutoChoice {
                    choice: ProfileChoice {
                        profile,
                        reason: ProfileReason::Declared,
                        detail,
                    },
                    log: Vec::new(),
                },
                "{needs} {libc_v3}"
            );
        }
    }

    /// The C library beside glibc's program interpreter decides: one whose
    /// highest needed level is x86-64-v3 or above gives `true` (above
    /// counts as v3's need: no profile presents more); any lower level,
    /// no declaration, a file that is no image and no file give
    /// `false`. The interpreter declares nothing, as CentOS Stream 10's
    /// does.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_reads_the_c_library_beside_glibcs_interpreter() {
        use detcore::exec_record::IsaNeeds;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        let loader = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        put(&loader, &isa_image(None, None, false));
        let program = root.join("program");
        put(&program, &isa_image(Some(&loader), None, false));
        let libc = root.join("lib64").join(GLIBC_C_LIBRARY);
        for (needed, v3) in [
            (Some(0b111), true),
            (Some(0b100), true),
            (Some(0b11), false),
            (Some(0b1), false),
            (Some(0), false),
            (Some(0b1111), true),
            (None, false),
        ] {
            put(&libc, &isa_image(None, needed, false));
            assert_eq!(libc_needs_v3(&program, same), v3, "{needed:?}");
        }
        // Read as the loader reads it: a declaration that was found
        // counts beside trailing state the reader cannot decide,
        // which a strict read calls malformed but glibc enforces.
        put(&libc, &isa_image(None, Some(0b111), true));
        assert!(
            matches!(
                IsaNeeds::read_path_strict(&libc),
                Some(IsaNeeds::Malformed(_))
            ),
            "{:?}",
            IsaNeeds::read_path_strict(&libc)
        );
        assert!(libc_needs_v3(&program, same));
        put(&libc, b"not an image\n");
        assert!(!libc_needs_v3(&program, same));
        std::fs::remove_file(&libc).unwrap();
        assert!(!libc_needs_v3(&program, same));
    }

    /// Only glibc's x86-64 program interpreter has a C library read beside
    /// it. Beside musl's interpreter (which is musl's C library, and which
    /// [`resolve_auto`] already reads), beside a static program, and beside
    /// an interpreter the launch's view hides, a C library needing
    /// x86-64-v3 decides nothing; nor does a program that is no image.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_reads_only_beside_glibcs_interpreter() {
        let directory = tempfile::tempdir().unwrap();
        let lib = directory.path().join("lib");
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        put(
            &lib.join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b111), false),
        );
        let glibc = lib.join(GLIBC_X86_64_INTERPRETER);
        put(&glibc, &isa_image(None, None, false));
        let program = directory.path().join("glibc-program");
        put(&program, &isa_image(Some(&glibc), None, false));
        assert!(libc_needs_v3(&program, same));
        let hidden = |path: &std::path::Path| (path != glibc).then(|| path.to_path_buf());
        assert!(!libc_needs_v3(&program, hidden));
        let musl = lib.join("ld-musl-x86_64.so.1");
        put(&musl, &isa_image(None, None, false));
        let program = directory.path().join("musl-program");
        put(&program, &isa_image(Some(&musl), None, false));
        assert!(!libc_needs_v3(&program, same));
        let program = lib.join("static-program");
        put(&program, &isa_image(None, None, false));
        assert!(!libc_needs_v3(&program, same));
        let program = directory.path().join("text");
        put(&program, b"not an image\n");
        assert!(!libc_needs_v3(&program, same));
    }

    /// The C library read is the one beside the interpreter that the
    /// symlinks of its own name lead to, as the kernel opens it: a relative
    /// link stays in its own directory, an absolute one is a guest path read
    /// where the launch's view maps it, and a loop decides nothing.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_reads_beside_the_interpreter_its_links_lead_to() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        // The loader and a C library needing x86-64-v3 in `real`; beside the
        // link, one needing only x86-64-v2, which must not be the one read.
        put(
            &root.join("real").join(GLIBC_X86_64_INTERPRETER),
            &isa_image(None, None, false),
        );
        put(
            &root.join("real").join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b111), false),
        );
        put(
            &root.join("lib64").join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b11), false),
        );
        let link = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        std::os::unix::fs::symlink(
            std::path::Path::new("../real").join(GLIBC_X86_64_INTERPRETER),
            &link,
        )
        .unwrap();
        let program = root.join("program");
        put(&program, &isa_image(Some(&link), None, false));
        assert!(libc_needs_v3(&program, same));
        // An absolute target, a guest path that only the view maps.
        std::fs::remove_file(&link).unwrap();
        let guest = std::path::Path::new("/hermit-guest-only/real").join(GLIBC_X86_64_INTERPRETER);
        std::os::unix::fs::symlink(&guest, &link).unwrap();
        let view = |path: &std::path::Path| match path.strip_prefix("/hermit-guest-only") {
            Ok(rest) => Some(root.join(rest)),
            Err(_) => Some(path.to_path_buf()),
        };
        assert!(libc_needs_v3(&program, view));
        assert!(!libc_needs_v3(&program, same));
        let hidden = |path: &std::path::Path| {
            (!path.starts_with("/hermit-guest-only")).then(|| path.to_path_buf())
        };
        assert!(!libc_needs_v3(&program, hidden));
        // A link to itself.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&link, &link).unwrap();
        assert!(!libc_needs_v3(&program, same));
    }

    /// A script is followed, through the launch's view, to the image the
    /// kernel would exec, and that image's interpreter has its C library
    /// read.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_follows_a_script_to_its_image() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        let loader = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        put(&loader, &isa_image(None, None, false));
        put(
            &root.join("lib64").join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b111), false),
        );
        let image = root.join("image");
        put(&image, &isa_image(Some(&loader), None, false));
        let script = root.join("script");
        put(&script, format!("#!{}\n", image.display()).as_bytes());
        assert!(libc_needs_v3(&script, same));
        // The script names a guest path, read where the view maps it.
        let guest = root.join("guest-script");
        put(&guest, b"#!/hermit-guest-only/image\n");
        let view = |path: &std::path::Path| match path.strip_prefix("/hermit-guest-only") {
            Ok(rest) => Some(root.join(rest)),
            Err(_) => Some(path.to_path_buf()),
        };
        assert!(libc_needs_v3(&guest, view));
        assert!(!libc_needs_v3(&guest, same));
    }

    /// The C library's own symlinks are followed in the launch's view too: a
    /// relative link stays in its own directory, an absolute one is a guest
    /// path read where the view maps it (never at the host path it names),
    /// one the view hides decides nothing, and so does a loop.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_follows_the_c_librarys_own_links_in_the_view() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let same = |path: &std::path::Path| Some(path.to_path_buf());
        let loader = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        put(&loader, &isa_image(None, None, false));
        let program = root.join("program");
        put(&program, &isa_image(Some(&loader), None, false));
        put(
            &root.join("real").join(GLIBC_C_LIBRARY),
            &isa_image(None, Some(0b111), false),
        );
        let link = root.join("lib64").join(GLIBC_C_LIBRARY);
        std::os::unix::fs::symlink(std::path::Path::new("../real").join(GLIBC_C_LIBRARY), &link)
            .unwrap();
        assert!(libc_needs_v3(&program, same));
        // An absolute target, a guest path that only the view maps.
        std::fs::remove_file(&link).unwrap();
        let guest = std::path::Path::new("/hermit-guest-only/real").join(GLIBC_C_LIBRARY);
        std::os::unix::fs::symlink(&guest, &link).unwrap();
        let view = |path: &std::path::Path| match path.strip_prefix("/hermit-guest-only") {
            Ok(rest) => Some(root.join(rest)),
            Err(_) => Some(path.to_path_buf()),
        };
        assert!(libc_needs_v3(&program, view));
        assert!(!libc_needs_v3(&program, same));
        let hidden = |path: &std::path::Path| {
            (!path.starts_with("/hermit-guest-only")).then(|| path.to_path_buf())
        };
        assert!(!libc_needs_v3(&program, hidden));
        // A link to itself.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&link, &link).unwrap();
        assert!(!libc_needs_v3(&program, same));
    }

    /// A C library that is not a regular file decides nothing, and reading
    /// it never waits: a FIFO there (which a blocking open would wait on for
    /// a writer forever) gives `false` at once. Each read runs on its own
    /// thread under a 30-second guard.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn libc_needs_v3_never_waits_on_a_c_library_that_is_not_a_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let loader = root.join("lib64").join(GLIBC_X86_64_INTERPRETER);
        put(&loader, &isa_image(None, None, false));
        let program = root.join("program");
        put(&program, &isa_image(Some(&loader), None, false));
        let library = root.join("lib64").join(GLIBC_C_LIBRARY);
        let fifo = root.join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let directory_too = root.join("a-directory");
        std::fs::create_dir(&directory_too).unwrap();
        for target in [&fifo, &directory_too] {
            // The C library itself, and a link that leads to it.
            for linked in [false, true] {
                let _ = std::fs::remove_file(&library);
                if linked {
                    std::os::unix::fs::symlink(target, &library).unwrap();
                } else if target == &fifo {
                    nix::unistd::mkfifo(&library, nix::sys::stat::Mode::S_IRWXU).unwrap();
                } else {
                    continue;
                }
                let (sender, receiver) = std::sync::mpsc::channel();
                let program = program.clone();
                std::thread::spawn(move || {
                    let _ = sender.send(libc_needs_v3(&program, |path: &std::path::Path| {
                        Some(path.to_path_buf())
                    }));
                });
                assert_eq!(
                    receiver.recv_timeout(std::time::Duration::from_secs(30)),
                    Ok(false),
                    "{target:?} linked={linked}"
                );
            }
        }
    }

    /// The calibration cache's code version IS this digest of the probe
    /// sources: any change to a hashed file fails here, and the only way
    /// to pass again is to change `CALIBRATION_CODE_DIGEST` itself - which
    /// changes every cache key and file name with it, so an unbumped pin
    /// refresh cannot reuse bindings measured by older calibration code.
    /// This test lives outside the hashed set on purpose.
    #[test]
    fn calibration_cache_version_matches_probe_sources() {
        use sha2::Digest;
        fn sha256_hex(bytes: &[u8]) -> String {
            let digest = sha2::Sha256::digest(bytes);
            digest.iter().map(|byte| format!("{byte:02x}")).collect()
        }
        let files: [(&str, &[u8], &str); 4] = [
            (
                "xstate_probe/mod.rs",
                include_bytes!("xstate_probe/mod.rs"),
                PINNED_XSTATE_MOD_SHA256,
            ),
            (
                "xstate_probe/irq_counter.rs",
                include_bytes!("xstate_probe/irq_counter.rs"),
                PINNED_IRQ_COUNTER_SHA256,
            ),
            (
                "xstate_probe/asm.rs",
                include_bytes!("xstate_probe/asm.rs"),
                PINNED_ASM_SHA256,
            ),
            (
                "host_qualification.rs",
                include_bytes!("host_qualification.rs"),
                PINNED_HOST_QUALIFICATION_SHA256,
            ),
        ];
        let mut joined = String::new();
        for (name, bytes, pinned) in files {
            let actual = sha256_hex(bytes);
            assert_eq!(actual, pinned, "{name} changed: refresh its pin");
            joined.push_str(&actual);
        }
        assert_eq!(
            sha256_hex(joined.as_bytes()),
            crate::xstate_probe::calibration_digest::CALIBRATION_CODE_DIGEST,
            "probe sources changed: CALIBRATION_CODE_DIGEST must change with them"
        );
    }
    const PINNED_XSTATE_MOD_SHA256: &str =
        "dcdeb7e9baca9c4e4f8d134c906b816eb880f028dee04f3dd887ec8b091b04a2";
    const PINNED_IRQ_COUNTER_SHA256: &str =
        "6d6dc9766259292960cc084d57c1962c95da54a4501296fa9f84eee31dbfd2a7";
    const PINNED_ASM_SHA256: &str =
        "1a628a1b00f6763e336201baae51f0867e161902db3cbba519dad1616db247e0";
    const PINNED_HOST_QUALIFICATION_SHA256: &str =
        "fefd31ceacdd1f5a5f6b1e2927b89980d387b7590b6ee98b3542c4315560e9b1";
}
