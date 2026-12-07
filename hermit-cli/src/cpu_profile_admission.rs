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
/// before [`refuse_unadmitted_launch`]. `hermit run` and `hermit record
/// start` resolve it earlier, before qualification; a configuration naming a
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
    /// [`LIBC_V3_DETAIL`].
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
    Admitted,
    Hypervisor,
    /// `dynamic`: the fixed checks (kernel, CPUID bits, AMX) passed and the
    /// probe or the facts after it refused.
    Refused {
        why: AdmissionRefusal,
        dynamic: bool,
    },
}

/// This process's [`AutoHost`]. A refusal is kept too, unlike [`ADMITTED`],
/// so that one process never runs one unmarked program under x86-64-v3 and
/// another under x86-64-v2 because a check that failed once passed later.
static AUTO_HOST: std::sync::OnceLock<AutoHost> = std::sync::OnceLock::new();

/// A test-only variable that forces the host's answer for auto, so that the
/// x86-64-v2 paths can be tested on a host that qualifies:
/// `hypervisor` (the hypervisor bit, through the same branch as a reported
/// one), `qualification-refused` or `qualification-refused-dynamic` (each a
/// refusal that stands whether or not the host reports a hypervisor).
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
        let host = measure_auto_host(request, forced_auto_host()?, &mut |line: &str| {
            announced.push(announcement_for_log(line))
        });
        Ok(AUTO_HOST.get_or_init(|| host).clone())
    })?;
    auto.log.splice(0..0, announced);
    Ok(auto)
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
        AutoHost::Admitted => AutoChoice {
            choice: chose(CpuProfile::X86_64V3, ProfileReason::Admitted, None),
            log: Vec::new(),
        },
        AutoHost::Hypervisor => AutoChoice {
            choice: chose(CpuProfile::X86_64V2, ProfileReason::Hypervisor, None),
            log: Vec::new(),
        },
        AutoHost::Refused { why, dynamic } => AutoChoice {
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
        || {
            if let Err(why) = fixed_host_checks() {
                return AutoHost::Refused {
                    why,
                    dynamic: false,
                };
            }
            match admit_announcing_to(request, announce) {
                Ok(_) => AutoHost::Admitted,
                Err(why) => AutoHost::Refused { why, dynamic: true },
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
    qualify: impl FnOnce() -> AutoHost,
) -> AutoHost {
    let forced_hypervisor = match forced {
        Some(ForcedHost::Refused { why, dynamic }) => return AutoHost::Refused { why, dynamic },
        Some(ForcedHost::Hypervisor) => true,
        None => false,
    };
    if admitted() {
        return AutoHost::Admitted;
    }
    if forced_hypervisor || reported_hypervisor() {
        return AutoHost::Hypervisor;
    }
    qualify()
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
        _ => Err(format!(
            "{AUTO_HOST_TEST_ENV}={value:?} is not hypervisor, qualification-refused or \
             qualification-refused-dynamic"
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
    let host = host_facts(recorded.probe_cases, recorded.probe_forced_exit).map_err(refuse)?;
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

/// This process's successful qualification. A recording or replay qualifies
/// in the CLI process, before its container child is forked, so the child
/// reuses this result instead of probing again from inside the container,
/// whose CPU affinity can be one busy CPU.
static ADMITTED: std::sync::OnceLock<Qualification> = std::sync::OnceLock::new();

/// Admits a v3 run on this host, or names why not. On success the probe report
/// and the host facts to bind are returned, and this process's ptrace
/// floating-point register writes are refused from then on. The request's own
/// refusals are checked every time; the host qualification runs once per
/// process.
pub fn admit(request: &AdmissionRequest<'_>) -> Result<Qualification, AdmissionRefusal> {
    admit_with(request, || {
        qualify_host_cached_announcing(&mut |line: &str| eprint!("{line}"))
    })
}

/// [`admit`] with the qualification's announcement (that it takes seconds, and
/// where a pass is cached) sent to `announce` instead of stderr: auto, the
/// default, leaves a run's stderr to its guest and logs it.
pub fn admit_announcing_to(
    request: &AdmissionRequest<'_>,
    announce: &mut dyn FnMut(&str),
) -> Result<Qualification, AdmissionRefusal> {
    admit_with(request, || qualify_host_cached_announcing(announce))
}

/// [`admit`] for an x86-64-v3 that `--cpu-profile auto` resolved because the
/// program declares it: the qualification's announcement goes to `log`, as
/// auto keeps it ([`choose_auto`]), and never to stderr. Only a run that
/// finds no cached pass makes the announcement, so on stderr it would make
/// two runs of one default command differ, and a default run's stderr is its
/// guest's. A named x86-64-v3 still announces it on stderr ([`admit`]).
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
    qualify: impl FnOnce() -> Result<Qualification, AdmissionRefusal>,
) -> Result<Qualification, AdmissionRefusal> {
    check_request(request)?;
    if let Some(admitted) = ADMITTED.get() {
        return Ok(admitted.clone());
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
    Ok(ADMITTED.get_or_init(|| qualified).clone())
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
    match (&config.cpu_profile_host, ADMITTED.get()) {
        (None, _) => return refuse("the configuration carries no qualified host facts"),
        (Some(_), None) => return refuse("this process did not qualify the host"),
        (Some(facts), Some((_, admitted))) if facts != admitted => {
            return refuse(
                "the configuration's host facts are not the ones this process qualified",
            );
        }
        _ => {}
    }
    if !safeptrace::fpu_register_writes_forbidden() {
        return refuse("ptrace floating-point register writes are not forbidden");
    }
    Ok(())
}

/// The host half of [`admit`], run once per process: the kernel, the
/// every-bit CPUID check, the dynamic-feature refusal, the probe and the host
/// facts. `hermit host-capabilities --cpu-profile x86-64-v3` runs it alone.
/// It always measures and never reads or writes the cache [`admit`] uses.
#[cfg(target_arch = "x86_64")]
pub fn qualify_host() -> Result<Qualification, AdmissionRefusal> {
    qualify_host_with(&crate::host_qualification::HostKey::current(), |_| {
        xstate_probe::qualify_fresh(xstate_probe::ProbeOptions::default())
    })
}

/// [`admit`]'s host half: the same qualification, with the XINUSE probe
/// through the per-host cache ([`cached_probe`]), its announcement sent to
/// `announce`.
#[cfg(target_arch = "x86_64")]
fn qualify_host_cached_announcing(
    announce: &mut dyn FnMut(&str),
) -> Result<Qualification, AdmissionRefusal> {
    let host = crate::host_qualification::HostKey::current();
    qualify_host_with(&host, |xcr0| cached_probe(&host, xcr0, announce))
}

/// [`admit`]'s host half on a non-x86-64 host: the x86-64-v3 profile
/// qualifies an x86 XSTATE probe, so no qualification exists here and
/// admission refuses by name (issue 5131).
#[cfg(not(target_arch = "x86_64"))]
fn qualify_host_cached_announcing(
    _announce: &mut dyn FnMut(&str),
) -> Result<Qualification, AdmissionRefusal> {
    Err(
        "host qualification for the x86-64-v3 CPU profile is not available \
         on this architecture (aarch64 has no x86 XSTATE probe)"
            .into(),
    )
}

/// The name of the XINUSE probe's file in the host qualification cache.
#[cfg(target_arch = "x86_64")]
const PROBE_CACHE_NAME: &str = "cpu-profile-x86-64-v3-probe";

#[cfg(target_arch = "x86_64")]
fn probe_cache_path() -> Option<std::path::PathBuf> {
    crate::host_qualification::default_path(PROBE_CACHE_NAME)
}

/// The probe's inputs besides the host: its options, the XCR0 it measured
/// and the component mask it covered, so a verdict — pass or refusal — is
/// never reused for a different XCR0 or coverage. `verdict=v2` is the
/// cached-verdict format token: files written before refusals were cached
/// (a bare passing report under the old inputs) miss on the inputs alone
/// and measure again. XCR0 is also checked on the report itself
/// ([`cached_report_matches`]).
#[cfg(target_arch = "x86_64")]
fn probe_cache_inputs(xcr0: u64) -> String {
    format!(
        "verdict=v2 options={:?} xcr0={xcr0:#x} covered={:#x}",
        xstate_probe::ProbeOptions::default(),
        xstate_probe::COVERED_XCR0
    )
}

/// The XINUSE probe for [`admit`]: its verdict cached for this host
/// (`crate::host_qualification`), or else a fresh probe, announced to
/// `announce` (stderr for an explicit x86-64-v3, the log under auto) because
/// it takes seconds, and cached if it passes or refuses deterministically
/// ([`cacheable_refusal`]). The probe certifies the
/// CPU's and kernel's XSAVE behavior, which no sandbox changes, so the host
/// key suffices; the checks that depend on the caller's sandbox run on every
/// run (<https://github.com/rrnewton/hermit/issues/4515>). Under a hypervisor
/// nothing is cached: a live migration keeps the boot, the kernel and CPUID
/// but moves the guest to a host the forced-exit arm never certified.
#[cfg(target_arch = "x86_64")]
fn cached_probe(
    host: &crate::host_qualification::HostKey,
    xcr0: u64,
    announce: &mut dyn FnMut(&str),
) -> Result<xstate_probe::ProbeReport, AdmissionRefusal> {
    cached_probe_at(
        cache_path_for(under_hypervisor()).as_deref(),
        host,
        xcr0,
        announce,
        || xstate_probe::qualify(xstate_probe::ProbeOptions::default()),
    )
}

/// The probe's cache file, or `None` under a hypervisor, where nothing is
/// cached ([`cached_probe`]).
#[cfg(target_arch = "x86_64")]
fn cache_path_for(hypervisor: bool) -> Option<std::path::PathBuf> {
    if hypervisor {
        return None;
    }
    probe_cache_path()
}

/// Whether a cached report is one this host's probe would produce: it binds
/// `cases` and `forced_exit` into a recording (`HostXstate::probe_cases` and
/// `probe_forced_exit`), so they are derived again here, from XCR0 and from
/// the cache's use only off a hypervisor, and a report that disagrees is a
/// miss. Its repetitions and pair count must be the default probe's too.
#[cfg(target_arch = "x86_64")]
fn cached_report_matches(report: &xstate_probe::ProbeReport, xcr0: u64) -> bool {
    let options = xstate_probe::ProbeOptions::default();
    report.xcr0 == xcr0
        && report.cases == xstate_probe::expected_case_count(xcr0)
        && !report.forced_exit
        && report.repetitions == options.repetitions
        && report.certified_pairs == report.cells as u64 * u64::from(report.repetitions)
}

/// One XINUSE probe outcome as cached per host: a passing report, or a
/// deterministic refusal's reason ([`cacheable_refusal`]). A refusal that
/// host load or timing can change is never stored, so a host that recovers
/// is re-measured on the next run instead of being refused from cache.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum CachedProbeVerdict {
    Passed(xstate_probe::ProbeReport),
    Refused(String),
}

/// Whether a probe refusal is a fact of this host key, XCR0 and covered
/// mask — the same answer on every run of one boot — and so may be cached
/// like a pass. Exactly two families are. The XCR0 coverage and pairing
/// refusals (`check_xcr0`/`pkru_usable`, which name `XCR0 ...` first) are
/// arithmetic on the key's own XCR0. The FPU-reload XINUSE instability
/// (`XINUSE is not stable across a host FPU reload: ...`, the matrix's
/// reload compare) was measured deterministic — 200 of 200 trials on
/// the two hosts measured (Skylake-SP and Sapphire Rapids) — so it is a
/// fact of the host in the same sense. The sibling repetitions
/// instability is deliberately not cached: nothing has measured that
/// exact class, and caching it waits for a measurement behind it.
/// Everything else a probe can refuse on — interrupt-counter
/// calibration, an inconclusive cell, the wall deadline, a lost PMU
/// counter, an I/O or peer failure — host load or timing can change, so
/// it is measured again next run. A refusal the probe itself reused
/// from another process is never persisted: its text carries that
/// process's reuse age, and its own one-minute bound already covers the
/// loop it was measured for.
#[cfg(target_arch = "x86_64")]
fn cacheable_refusal(reason: &str) -> bool {
    if reason.contains("(reused refusal:") {
        return false;
    }
    reason.starts_with("XCR0 ") || reason.starts_with(xstate_probe::FPU_RELOAD_INSTABILITY)
}

/// An FPU-reload instability refusal ([`xstate_probe::FPU_RELOAD_INSTABILITY`],
/// fresh or reused) with the host's CPU signature and cpu0's microcode
/// revision named, as `host` read them. Which hosts show this instability is
/// a per-host fact that the CPU model and the kernel alone do not decide, so
/// the refusal names what it was measured on. A value the key could not read
/// is named "unknown". Every other refusal is returned unchanged, and the
/// probe cache always stores the probe's own text: the host key already binds
/// both values.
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
/// a refusal is named, whichever probe ran: [`admit`]'s cached one or the
/// fresh one of `hermit host-capabilities`.
#[cfg(target_arch = "x86_64")]
fn probe_naming_host(
    host: &crate::host_qualification::HostKey,
    xcr0: u64,
    probe: impl FnOnce(u64) -> Result<xstate_probe::ProbeReport, AdmissionRefusal>,
) -> Result<xstate_probe::ProbeReport, AdmissionRefusal> {
    probe(xcr0).map_err(|reason| name_reload_refusal(reason, host))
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

/// [`cached_probe`] with its cache path (`None`: no cache), host key, warning
/// writer and probe as parameters, for the tests. A refusal, measured or
/// cached, is the probe's own text (what the cache stores);
/// [`probe_naming_host`] names the host on it.
#[cfg(target_arch = "x86_64")]
fn cached_probe_at(
    path: Option<&std::path::Path>,
    host: &crate::host_qualification::HostKey,
    xcr0: u64,
    warn: &mut dyn FnMut(&str),
    probe: impl FnOnce() -> Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
) -> Result<xstate_probe::ProbeReport, AdmissionRefusal> {
    // The refuse-only probe test seam answers before the cache, so
    // no stored pass can mask it and nothing forced is persisted.
    if let Some(forced) = xstate_probe::forced_probe_refusal() {
        return Err(forced);
    }
    let Some(path) = path else {
        warn(
            "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes seconds; \
             with no cache to use it is measured again on every run.\n",
        );
        return probe();
    };
    let inputs = probe_cache_inputs(xcr0);
    // A known verdict is read without the probe lock: only a miss queues
    // behind the process measuring, and a stored deterministic refusal
    // answers at once like a stored pass. A cached refusal this build
    // would no longer store (its classifier narrowed) is a miss, never
    // a refusal: the caller measures for itself.
    let cached = || -> Option<Result<xstate_probe::ProbeReport, AdmissionRefusal>> {
        match crate::host_qualification::load::<CachedProbeVerdict>(path, host, &inputs)? {
            CachedProbeVerdict::Passed(report) => {
                cached_report_matches(&report, xcr0).then_some(Ok(report))
            }
            CachedProbeVerdict::Refused(reason) => {
                cacheable_refusal(&reason).then_some(Err(reason))
            }
        }
    };
    if let Some(outcome) = cached() {
        return outcome;
    }
    // Checked again under the lock: another process that missed at the same
    // time may have measured and stored its verdict while this one waited.
    crate::host_qualification::locked(path, || {
        if let Some(outcome) = cached() {
            return outcome;
        }
        warn(&if crate::host_qualification::writable(path) {
            format!(
                "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes \
                 seconds; a pass or a deterministic refusal is cached in {} until the \
                 kernel, CPU, microcode, boot or Hermit binary changes.\n",
                path.display()
            )
        } else {
            format!(
                "WARNING: qualifying this host for --cpu-profile x86-64-v3, which takes \
                 seconds; {} cannot be written, so it is measured again on every run.\n",
                path.display()
            )
        });
        match probe() {
            Ok(report) => {
                crate::host_qualification::store(
                    path,
                    host,
                    &inputs,
                    &CachedProbeVerdict::Passed(report.clone()),
                );
                Ok(report)
            }
            Err(reason) => {
                if cacheable_refusal(&reason) {
                    crate::host_qualification::store(
                        path,
                        host,
                        &inputs,
                        &CachedProbeVerdict::Refused(reason.clone()),
                    );
                }
                Err(reason)
            }
        }
    })
}

/// [`qualify_host`] with this host's key and the XINUSE probe as parameters,
/// given XCR0: the kernel, the every-bit CPUID check and the dynamic-feature
/// refusal run every time, the probe's refusal names `host`
/// ([`probe_naming_host`]), and the host facts are captured from this host
/// every time.
#[cfg(target_arch = "x86_64")]
fn qualify_host_with(
    host: &crate::host_qualification::HostKey,
    probe: impl FnOnce(u64) -> Result<xstate_probe::ProbeReport, AdmissionRefusal>,
) -> Result<Qualification, AdmissionRefusal> {
    let xcr0 = fixed_host_checks()?;
    // The refuse-only XCR0 test seam, before any cached probe report can
    // stand in for measuring (see `xstate_probe::XCR0_EXTRA_TEST_ENV`).
    xstate_probe::check_forced_extra_bits(xcr0)?;
    let probe = probe_naming_host(host, xcr0, probe)?;
    let facts = capture(&probe)?;
    Ok((probe, facts))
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
/// ([`qualify_host_cached_announcing`]).
#[cfg(not(target_arch = "x86_64"))]
fn fixed_host_checks() -> Result<u64, AdmissionRefusal> {
    qualify_host_cached_announcing(&mut |_| {}).map(|_| 0)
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

    /// Runs [`cached_probe_at`] once and returns its result, whether the probe
    /// ran and what it warned.
    fn probe_through_cache(
        path: Option<&std::path::Path>,
        xcr0: u64,
        answer: Result<xstate_probe::ProbeReport, xstate_probe::ProbeRefusal>,
    ) -> (
        Result<xstate_probe::ProbeReport, AdmissionRefusal>,
        bool,
        Vec<String>,
    ) {
        let mut ran = false;
        let mut warnings = Vec::new();
        let result = cached_probe_at(
            path,
            &cache_host(),
            xcr0,
            &mut |line: &str| warnings.push(line.to_owned()),
            || {
                ran = true;
                answer
            },
        );
        (result, ran, warnings)
    }

    /// The first v3 admission on a host measures, warning once on stderr, and
    /// caches the passing report; later ones reuse it without measuring or
    /// warning (<https://github.com/rrnewton/hermit/issues/4515>).
    #[test]
    fn a_passing_probe_is_measured_once_and_announced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hermit").join("probe.json");
        let (result, ran, warnings) =
            probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
        assert_eq!(result, Ok(probe_report(0x2e7)));
        assert!(ran);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("WARNING: "), "{warnings:?}");
        assert!(
            warnings[0].contains(&path.display().to_string()),
            "{warnings:?}"
        );
        assert_eq!(warnings[0].matches('\n').count(), 1, "{warnings:?}");
        let (result, ran, warnings) =
            probe_through_cache(Some(&path), 0x2e7, Err("must not probe".into()));
        assert_eq!(result, Ok(probe_report(0x2e7)));
        assert!(!ran);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A refusal host load or timing can change is not cached, and a
    /// different XCR0 measures again.
    #[test]
    fn a_refusal_or_a_new_xcr0_measures_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.json");
        let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Err("refused".into()));
        assert_eq!(result, Err("refused".into()));
        assert!(ran);
        let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
        assert!(ran && result.is_ok());
        let (result, ran, _) = probe_through_cache(Some(&path), 0x207, Ok(probe_report(0x207)));
        assert_eq!(result, Ok(probe_report(0x207)));
        assert!(ran, "XCR0 is part of the key");
    }

    /// A coverage refusal is measured once and then answered from the
    /// cache without measuring or warning, like a pass; a different
    /// XCR0 does not reuse it.
    #[test]
    fn a_deterministic_refusal_is_measured_once() {
        const COVERAGE: &str =
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7)";
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.json");
        let (result, ran, warnings) = probe_through_cache(Some(&path), 0x2e7, Err(COVERAGE.into()));
        assert_eq!(result, Err(COVERAGE.into()));
        assert!(ran);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let (result, ran, warnings) =
            probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
        assert_eq!(result, Err(COVERAGE.into()), "the cached refusal answers");
        assert!(!ran, "a cached coverage refusal must not re-measure");
        assert!(warnings.is_empty(), "{warnings:?}");
        let (result, ran, _) = probe_through_cache(Some(&path), 0x207, Ok(probe_report(0x207)));
        assert_eq!(result, Ok(probe_report(0x207)));
        assert!(ran, "XCR0 is part of the refusal's key too");
    }

    /// Only coverage and FPU-reload refusals are answered from the cache
    /// on a second admission. Every other family — the repetitions
    /// instability included, until its own follow-up — measures again,
    /// as do calibration, inconclusive, deadline, counter and reused
    /// refusals.
    #[test]
    fn only_coverage_and_fpu_reload_refusals_are_cached() {
        for cached in [
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7)",
            "XCR0 0x207 enables only some of the AVX-512 components",
            "XCR0 0x2e7 enables PKRU but the kernel has not enabled protection keys \
             (OSPKE is clear)",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("probe.json");
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Err(cached.into()));
            assert_eq!(result, Err(cached.into()), "{cached}");
            assert!(ran, "{cached}");
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
            assert_eq!(result, Err(cached.into()), "{cached}: second admission");
            assert!(!ran, "{cached}: second admission re-measured");
        }
        for transient in [
            "XINUSE is not stable across repetitions: the reference image changed",
            "the interrupt-counter calibration on CPU 3 did not finish",
            "no Reload trial was certified in 8 attempts; the result is inconclusive",
            "the XINUSE probe did not finish within 120 seconds, so its result would be inconclusive",
            "the PMU counter was lost and reopened too many times",
            "cannot read /proc/stat: permission denied",
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7) \
             (reused refusal: measured by another Hermit process on this host 3s ago)",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("probe.json");
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Err(transient.into()));
            assert_eq!(result, Err(transient.into()), "{transient}");
            assert!(ran, "{transient}");
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
            assert_eq!(
                result,
                Ok(probe_report(0x2e7)),
                "{transient}: second admission"
            );
            assert!(ran, "{transient}: second admission did not measure");
        }
    }

    /// The load side re-checks a stored refusal against today's
    /// classifier: a refusal this build would no longer store is a
    /// miss and measures, never an answer. Stored coverage and
    /// FPU-reload refusals are answered without measuring; a stored
    /// repetitions refusal is not.
    #[test]
    fn a_stored_refusal_is_rechecked_on_load() {
        const COVERAGE: &str =
            "XCR0 0x2ff enables components the XINUSE probe does not cover (it covers 0x2e7)";
        const RELOAD: &str =
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7";
        const REPETITIONS: &str =
            "XINUSE is not stable across repetitions: the reference image changed";
        for (stored, want_ran) in [(COVERAGE, false), (RELOAD, false), (REPETITIONS, true)] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("probe.json");
            crate::host_qualification::store(
                &path,
                &cache_host(),
                &probe_cache_inputs(0x2e7),
                &CachedProbeVerdict::Refused(stored.into()),
            );
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
            assert_eq!(ran, want_ran, "{stored}");
            if want_ran {
                assert_eq!(result, Ok(probe_report(0x2e7)), "{stored}");
            } else {
                assert_eq!(result, Err(stored.into()), "{stored}");
            }
        }
    }

    /// An FPU-reload instability refusal, fresh or reused, names the host's
    /// CPU signature and cpu0's microcode, as literal text; an unread value
    /// is "unknown"; every other refusal family comes back unchanged.
    #[test]
    fn an_fpu_reload_refusal_names_the_host_cpu_and_microcode() {
        const RELOAD: &str =
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7";
        // cache_host(): AuthenticAMD family 0x1a model 0x11 stepping 0x0, microcode 0xb101054.
        const NAMED: &str = " (host CPU AuthenticAMD family 0x1a model 0x11 stepping 0x0, \
                             microcode 0xb101054 on cpu0)";
        let reused = format!(
            "{RELOAD} (reused refusal: measured by another Hermit process on this host 3s ago)"
        );
        for (reason, want) in [
            (RELOAD.to_owned(), format!("{RELOAD}{NAMED}")),
            (reused.clone(), format!("{reused}{NAMED}")),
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
             (reused refusal: measured by another Hermit process on this host 3s ago)",
        ] {
            assert_eq!(
                name_reload_refusal(other.into(), &cache_host()),
                other,
                "{other} is returned unchanged"
            );
        }
    }

    /// Admission names the host on an FPU-reload refusal exactly once,
    /// whether the cached probe measured it or answered it from the cache, and
    /// the cache keeps the probe's own text. The probe `hermit
    /// host-capabilities` runs goes through the same step.
    #[test]
    fn the_probe_step_names_the_host_once_measured_or_cached() {
        const RELOAD: &str =
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7";
        // cache_host()'s CPU signature and microcode, as the naming writes them.
        let named = format!(
            "{RELOAD} (host CPU AuthenticAMD family 0x1a model 0x11 stepping 0x0, \
             microcode 0xb101054 on cpu0)"
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.json");
        let through_cache = |answer: Result<xstate_probe::ProbeReport, String>| {
            let mut ran = false;
            let result = probe_naming_host(&cache_host(), 0x2e7, |xcr0| {
                cached_probe_at(Some(&path), &cache_host(), xcr0, &mut |_| {}, || {
                    ran = true;
                    answer
                })
            });
            (result, ran)
        };
        let (result, ran) = through_cache(Err(RELOAD.into()));
        assert_eq!(
            result,
            Err(named.clone()),
            "a measured refusal is named once"
        );
        assert!(ran, "the first admission measures");
        assert_eq!(
            crate::host_qualification::load::<CachedProbeVerdict>(
                &path,
                &cache_host(),
                &probe_cache_inputs(0x2e7)
            ),
            Some(CachedProbeVerdict::Refused(RELOAD.into())),
            "the cache keeps the probe's own text"
        );
        let (result, ran) = through_cache(Ok(probe_report(0x2e7)));
        assert_eq!(
            result,
            Err(named.clone()),
            "a cached refusal is named once too"
        );
        assert!(!ran, "the second admission is answered from the cache");

        let fresh = probe_naming_host(&cache_host(), 0x2e7, |_| Err(RELOAD.into()));
        assert_eq!(
            fresh,
            Err(named),
            "the uncached probe is named the same way"
        );
        assert_eq!(
            probe_naming_host(&cache_host(), 0x2e7, |xcr0| Ok(probe_report(xcr0))),
            Ok(probe_report(0x2e7)),
            "a pass is returned as is"
        );
    }

    /// A cached report whose recorded fields this host's probe would not
    /// produce is a miss: the case count and the forced-exit arm are bound
    /// into recordings, so an edited or foreign file never supplies them.
    #[test]
    fn a_cached_report_that_disagrees_with_this_host_is_a_miss() {
        type Edit = fn(&mut xstate_probe::ProbeReport);
        let edits: [(&str, Edit); 5] = [
            ("cases", |r| r.cases = 1),
            ("forced exit", |r| r.forced_exit = true),
            ("repetitions", |r| r.repetitions += 1),
            ("certified pairs", |r| r.certified_pairs += 1),
            ("xcr0", |r| r.xcr0 ^= 1 << 9),
        ];
        for (field, edit) in edits {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("probe.json");
            let mut edited = probe_report(0x2e7);
            edit(&mut edited);
            crate::host_qualification::store(
                &path,
                &cache_host(),
                &probe_cache_inputs(0x2e7),
                &CachedProbeVerdict::Passed(edited),
            );
            let (result, ran, _) = probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
            assert!(ran, "{field}: a disagreeing report was reused");
            assert_eq!(result, Ok(probe_report(0x2e7)), "{field}");
        }
    }

    /// Under a hypervisor nothing is cached; elsewhere the cache file is used.
    #[test]
    fn nothing_is_cached_under_a_hypervisor() {
        assert_eq!(cache_path_for(true), None);
        assert_eq!(cache_path_for(false), probe_cache_path());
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

    /// When the cache cannot be written the warning says it is measured again,
    /// not that it is cached.
    #[test]
    fn an_unwritable_cache_is_announced_as_such() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("hermit");
        std::fs::write(&blocker, b"a file where the directory would go").unwrap();
        let path = blocker.join("probe.json");
        let (result, ran, warnings) =
            probe_through_cache(Some(&path), 0x2e7, Ok(probe_report(0x2e7)));
        assert!(ran && result.is_ok());
        assert!(warnings[0].contains("cannot be written"), "{warnings:?}");
        assert!(!warnings[0].contains("is cached"), "{warnings:?}");
    }

    /// A process that misses while another holds the probe lock waits, finds
    /// the other's verdict under the lock and does not measure: concurrent
    /// cold runs measure once.
    #[test]
    fn a_miss_waits_for_the_lock_and_reuses_the_verdict_stored_meanwhile() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("probe.json");
        let (holding_tx, holding_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let path = path.clone();
            std::thread::spawn(move || {
                crate::host_qualification::locked(&path, || {
                    holding_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    crate::host_qualification::store(
                        &path,
                        &cache_host(),
                        &probe_cache_inputs(0x2e7),
                        &CachedProbeVerdict::Passed(probe_report(0x2e7)),
                    );
                })
            })
        };
        holding_rx.recv().unwrap();
        let waiter = {
            let path = path.clone();
            std::thread::spawn(move || {
                probe_through_cache(Some(&path), 0x2e7, Err("must not measure".into()))
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let (result, ran, warnings) = waiter.join().unwrap();
        assert_eq!(result, Ok(probe_report(0x2e7)));
        assert!(!ran, "the waiter measured instead of reusing the verdict");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Without a cache directory every admission measures, and says so.
    #[test]
    fn without_a_cache_directory_every_admission_measures() {
        for _ in 0..2 {
            let (result, ran, warnings) = probe_through_cache(None, 0x2e7, Ok(probe_report(0x2e7)));
            assert!(ran && result.is_ok());
            assert!(
                warnings[0].contains("measured again on every run"),
                "{warnings:?}"
            );
        }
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
            chosen(CpuProfile::X86_64V2, &ptrace, Ok(AutoHost::Admitted)).choice,
            choice(CpuProfile::X86_64V3, ProfileReason::Admitted, None)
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
                || panic!("a forced refusal qualified the host"),
            );
            // And on a host that reports a hypervisor, explicitly.
            let on_a_hypervisor = measure_auto_host_with(
                Some(refused(dynamic)),
                || false,
                || true,
                || panic!("a forced refusal qualified the host"),
            );
            for host in [first, on_a_hypervisor] {
                assert_eq!(
                    host,
                    AutoHost::Refused {
                        why: why.clone(),
                        dynamic,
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
        let qualified = || AutoHost::Admitted;
        for reported in [false, true] {
            for admitted in [false, true] {
                let forced_hypervisor = measure_auto_host_with(
                    Some(ForcedHost::Hypervisor),
                    || admitted,
                    || reported,
                    || panic!("a forced hypervisor qualified the host"),
                );
                let expected = if admitted {
                    AutoHost::Admitted
                } else {
                    AutoHost::Hypervisor
                };
                assert_eq!(
                    forced_hypervisor, expected,
                    "forced hypervisor, reported hypervisor {reported}, admitted {admitted}"
                );
                let unforced = measure_auto_host_with(None, || admitted, || reported, qualified);
                let expected = if !admitted && reported {
                    AutoHost::Hypervisor
                } else {
                    AutoHost::Admitted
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
                || panic!("a reported hypervisor qualified the host"),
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
                    "admitted" | "hypervisor" | "qualification-refused"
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
            Ok((report.clone(), host.clone()))
        });
        assert_eq!(admitted, Ok((report, host.clone())));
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
        "c93e1b349edbe6238cce3fefe6886b0f0db34da2a6bcd02397effc553c064d06";
    const PINNED_IRQ_COUNTER_SHA256: &str =
        "2d738cdc7afbcfabcd721afc32089953cb6922a7c5bc222e8d544423bade6158";
    const PINNED_ASM_SHA256: &str =
        "1a628a1b00f6763e336201baae51f0867e161902db3cbba519dad1616db247e0";
    const PINNED_HOST_QUALIFICATION_SHA256: &str =
        "f07cc6d2c8901611d8aebbaae38dea348c1dfc047e5c2d356e83dfee8efef646";
}
