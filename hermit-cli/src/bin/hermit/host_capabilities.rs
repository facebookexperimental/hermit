/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::Read;
use std::io::Write;

use clap::Args;
use detcore_model::cpu_profile::CpuProfile;
use detcore_model::host_capability::CapabilityVerdict;
use detcore_model::host_capability::HostCapabilitiesReport;
use hermit::Error;
use hermit::ExitStatus;
use reverie_ptrace::PmuValidationError;

use super::global_opts::GlobalOpts;

#[derive(Debug, Args)]
pub struct HostCapabilitiesOpts {
    /// Emit JSON: the complete producer-owned capability record, or with
    /// `--cpu-profile` that profile's qualification verdict, as one object.
    #[clap(long)]
    json: bool,

    /// Also run the startup qualification of this CPU profile and report its
    /// verdict. x86-64-v3 runs the XINUSE probe; host-no-rdrand checks CPUID
    /// faulting without the XINUSE probe. A refusal names its reason and exits 122.
    #[clap(long, value_enum)]
    cpu_profile: Option<CpuProfile>,
}

impl HostCapabilitiesOpts {
    pub fn main(&self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        // The qualification's calibration diagnostics ride the
        // same tracing every other command installs; without this
        // they are computed and dropped.
        let _guard = global.init_tracing();
        if let Some(profile) = self.cpu_profile {
            return qualify_cpu_profile(profile, self.json);
        }
        let report = HostCapabilitiesReport::probe(exact_branch_counter_verdict());
        report.validate().map_err(Error::msg)?;
        let mut stdout = std::io::stdout().lock();
        if self.json {
            serde_json::to_writer(&mut stdout, &report)?;
            writeln!(stdout)?;
        } else {
            for (capability, verdict) in report.host_capabilities {
                writeln!(
                    stdout,
                    "{}: {} — {}",
                    capability.value(),
                    if verdict.present { "PRESENT" } else { "ABSENT" },
                    verdict.evidence
                )?;
            }
            writeln!(
                stdout,
                "exact-branch-counter: {} — {}",
                if report.exact_branch_counter.present {
                    "PRESENT"
                } else {
                    "ABSENT"
                },
                report.exact_branch_counter.evidence
            )?;
        }
        Ok(ExitStatus::Exited(0))
    }
}

/// Why this host's retired-conditional-branch counter cannot drive an exact
/// virtual clock, or `None` when it can or when no counter is in use.
///
/// Hermit's virtual clock and preemption points on the ptrace and e9patch
/// backends come from that counter, so a counter that miscounts makes two runs
/// of one program diverge. Reverie validates the counters once per process;
/// `validation` returns its verdict. Without perf support Reverie arms no
/// counter, so there is nothing to validate.
pub(crate) fn inexact_branch_counter(
    perf_supported: bool,
    validation: impl FnOnce() -> Result<(), String>,
) -> Option<String> {
    if !perf_supported {
        return None;
    }
    validation().err()
}

/// [`inexact_branch_counter`] for this host, using Reverie's validation, with
/// Reverie's full message, measured counts included.
pub(crate) fn host_inexact_branch_counter() -> Option<String> {
    inexact_branch_counter(reverie_ptrace::is_perf_supported(), || {
        reverie_ptrace::pmu_validation().map_err(|error| error.to_string())
    })
}

/// The kind of validation failure, without the measured counts that Reverie's
/// message carries. Those differ from one process to the next (the SpecLockMap
/// check counted 91 to 2,374 commits on one AMD EPYC 9D64), while two probes of
/// one host, such as the Cargo- and Buck-built binaries that the release check
/// compares, must report the same verdict. The error is non-exhaustive, so the
/// kind is the variant name that its `Debug` output starts with.
fn validation_failure_kind(error: &PmuValidationError) -> String {
    format!("{error:?}")
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The `exact_branch_counter` verdict that `hermit host-capabilities` reports.
/// It is absent exactly when `hermit run --strict` refuses the ptrace and
/// e9patch backends with a timeslice, which names the counts.
pub(crate) fn exact_branch_counter_verdict() -> CapabilityVerdict {
    let cpu = cpu_identity();
    let failure = inexact_branch_counter(reverie_ptrace::is_perf_supported(), || {
        reverie_ptrace::pmu_validation().map_err(validation_failure_kind)
    });
    match failure {
        Some(kind) => CapabilityVerdict {
            present: false,
            evidence: format!(
                "{cpu}: Reverie performance-counter validation failed ({kind}); \
                 `hermit run --strict` names the measured counts"
            ),
        },
        None if reverie_ptrace::is_perf_supported() => CapabilityVerdict {
            present: true,
            evidence: format!("{cpu}: Reverie performance-counter validation passed"),
        },
        None => CapabilityVerdict {
            present: true,
            evidence: format!(
                "{cpu}: perf hardware events are unavailable, so Reverie arms no branch counter"
            ),
        },
    }
}

/// The CPU vendor, family, model and microcode from `/proc/cpuinfo`, which is
/// what ties a counter erratum to a CPU model.
///
/// Only the first processor's block is read. Linux generates the file one CPU
/// at a time as it is read (`seq_file`), so the whole file costs one block per
/// online CPU: 617 KB and about 2 ms of CPU time on a 316-CPU host, against
/// one 4 KiB read for the first block.
pub(crate) fn cpu_identity() -> String {
    std::fs::File::open("/proc/cpuinfo")
        .and_then(first_block)
        .map(|text| cpu_identity_from(&text))
        .unwrap_or_else(|error| format!("CPU unknown (/proc/cpuinfo: {error})"))
}

/// The most of `/proc/cpuinfo` that [`first_block`] reads when no blank line
/// ends a block: far more than one processor's block (about 2 KB with every
/// x86 flag), far less than the whole file of a large host.
const FIRST_BLOCK_LIMIT: usize = 64 * 1024;

/// `cpuinfo`'s text up to the blank line that ends its first block, or all of
/// it if it has none, reading no more than [`FIRST_BLOCK_LIMIT`] bytes.
fn first_block(mut cpuinfo: impl Read) -> std::io::Result<String> {
    let mut text = Vec::new();
    let mut chunk = [0; 4096];
    while text.len() < FIRST_BLOCK_LIMIT {
        let read = match cpuinfo.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        // A block's end can straddle two reads.
        let searched = text.len().saturating_sub(1);
        text.extend_from_slice(&chunk[..read]);
        if let Some(end) = text[searched..].windows(2).position(|pair| pair == b"\n\n") {
            text.truncate(searched + end + 1);
            break;
        }
    }
    String::from_utf8(text)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn cpu_identity_from(cpuinfo: &str) -> String {
    let first_processor = cpuinfo.split("\n\n").next().unwrap_or_default();
    let field = |name: &str| {
        first_processor
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_else(|| "unknown".into())
    };
    format!(
        "CPU {} ({} family {} model {} microcode {})",
        field("model name"),
        field("vendor_id"),
        field("cpu family"),
        field("model"),
        field("microcode")
    )
}

/// The schema version of the `--cpu-profile --json` verdict object.
/// Schema 2 adds the top-level `hypervisor` fact (below).
const PROFILE_QUALIFICATION_VERDICT_SCHEMA: u32 = 2;

/// The `--cpu-profile --json` verdict: one JSON object on stdout, with the
/// text form's exit status (0 qualified, 122 refused), so a consumer reads
/// the verdict without parsing prose. `probe` carries the XINUSE probe
/// report on a qualified x86-64-v3 verdict; its field set is
/// informational and outside the schema guarantee, which covers the
/// top-level verdict fields. For `--cpu-profile auto`, the verdict says
/// whether this host qualifies for x86-64-v3; it does not say which
/// profile an auto run presents. The verdict deliberately carries no
/// run/skip classification: a consumer applies its own policy to
/// `qualified` and the refusal reason. `hypervisor` is
/// `cpu_profile_admission::under_hypervisor()`, the very fact auto's
/// present-v2-under-a-hypervisor rule reads; it is set on qualified
/// and refused verdicts alike, for every profile.
#[derive(serde::Serialize)]
struct ProfileQualificationVerdict {
    schema: u32,
    profile: String,
    qualified: bool,
    hypervisor: bool,
    refusal: Option<String>,
    probe: Option<serde_json::Value>,
}

fn write_verdict_json(
    stdout: &mut impl Write,
    profile: CpuProfile,
    qualified: bool,
    refusal: Option<String>,
    probe: Option<serde_json::Value>,
) -> Result<(), Error> {
    let verdict = ProfileQualificationVerdict {
        schema: PROFILE_QUALIFICATION_VERDICT_SCHEMA,
        profile: profile.to_string(),
        qualified,
        hypervisor: hermit::cpu_profile_admission::under_hypervisor(),
        refusal,
        probe,
    };
    serde_json::to_writer(&mut *stdout, &verdict)?;
    writeln!(stdout)?;
    Ok(())
}

/// `hermit host-capabilities --cpu-profile`: the profile's startup
/// qualification, as text (<https://github.com/rrnewton/hermit/issues/4243>),
/// or as one JSON verdict object with `--json`.
fn qualify_cpu_profile(profile: CpuProfile, json: bool) -> Result<ExitStatus, Error> {
    let mut stdout = std::io::stdout().lock();
    if profile.is_default() {
        if json {
            write_verdict_json(&mut stdout, profile, true, None, None)?;
            return Ok(ExitStatus::Exited(0));
        }
        writeln!(
            stdout,
            "{profile}: QUALIFIED — x86-64-v2 needs no qualification"
        )?;
        return Ok(ExitStatus::Exited(0));
    }
    if profile == CpuProfile::HostNoRdrand {
        return match hermit::cpu_profile_admission::qualify_host_no_rdrand() {
            Ok(()) if json => {
                write_verdict_json(&mut stdout, profile, true, None, None)?;
                Ok(ExitStatus::Exited(0))
            }
            Ok(()) => {
                writeln!(
                    stdout,
                    "{profile}: QUALIFIED — CPUID faulting verified with \
                     ARCH_GET_CPUID / ARCH_SET_CPUID(0); CPUID remains intercepted"
                )?;
                writeln!(
                    stdout,
                    "{}",
                    detcore_model::cpu_profile::HOST_NO_RDRAND_RESIDUAL
                )?;
                Ok(ExitStatus::Exited(0))
            }
            Err(refusal) if json => {
                write_verdict_json(&mut stdout, profile, false, Some(refusal), None)?;
                Ok(ExitStatus::Exited(
                    detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
                ))
            }
            Err(refusal) => {
                writeln!(stdout, "{profile}: REFUSED — {refusal}")?;
                Ok(ExitStatus::Exited(
                    detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
                ))
            }
        };
    }
    // The whole host qualification a v3 run admits with, not the probe alone.
    match hermit::cpu_profile_admission::qualify_host() {
        Ok((report, _host)) if json => {
            #[cfg(target_arch = "x86_64")]
            let probe = serde_json::to_value(&report)?;
            #[cfg(not(target_arch = "x86_64"))]
            let probe = match report {};
            write_verdict_json(&mut stdout, profile, true, None, Some(probe))?;
            Ok(ExitStatus::Exited(0))
        }
        Ok((report, _host)) => {
            writeln!(
                stdout,
                "{profile}: QUALIFIED — {}",
                v3_qualification(&report)
            )?;
            if hermit::cpu_profile_admission::under_hypervisor() {
                writeln!(
                    stdout,
                    "auto (the default) presents x86-64-v2 here without qualifying the host, \
                     which reports a hypervisor; name --cpu-profile x86-64-v3 to run it"
                )?;
            } else {
                writeln!(
                    stdout,
                    "auto (the default) presents x86-64-v3 to ptrace runs with virtual CPUID \
                     on this host"
                )?;
            }
            writeln!(stdout, "{}", detcore_model::cpu_profile::V3_RESIDUAL)?;
            Ok(ExitStatus::Exited(0))
        }
        Err(refusal) if json => {
            write_verdict_json(&mut stdout, profile, false, Some(refusal), None)?;
            Ok(ExitStatus::Exited(
                detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
            ))
        }
        Err(refusal) => {
            writeln!(stdout, "{profile}: REFUSED — {refusal}")?;
            writeln!(stdout, "auto (the default) presents x86-64-v2 on this host")?;
            Ok(ExitStatus::Exited(
                detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
            ))
        }
    }
}

/// The x86-64-v3 qualification's probe report, as `host-capabilities` prints
/// it after `QUALIFIED — `.
#[cfg(target_arch = "x86_64")]
fn v3_qualification(report: &hermit::xstate_probe::ProbeReport) -> String {
    format!(
        "XINUSE probe on CPU {}: XCR0 {:#x}, {} cases, {} cells, \
         {} certified pairs at {} repetitions; forced exit {}; interrupt counter: {}; \
         retried {} reference, {} reload and {} exit trials; reopened the counter {} times",
        report.cpu,
        report.xcr0,
        report.cases,
        report.cells,
        report.certified_pairs,
        report.repetitions,
        if report.forced_exit {
            "on"
        } else {
            "off (no hypervisor)"
        },
        report.calibration,
        report.retried_references,
        report.retried_reloads,
        report.retried_exits,
        report.counter_reopens,
    )
}

/// No x86-64-v3 qualification succeeds off x86
/// (`cpu_profile_admission::Qualification`).
#[cfg(not(target_arch = "x86_64"))]
fn v3_qualification(report: &std::convert::Infallible) -> String {
    match *report {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_verdict_carries_the_verdict_not_prose() {
        let mut out = Vec::new();
        write_verdict_json(
            &mut out,
            CpuProfile::X86_64V3,
            false,
            Some(
                "XCR0 0x802e7 enables components the XINUSE probe does not cover (it covers 0x2ff)"
                    .into(),
            ),
            None,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["schema"], 2);
        assert!(value["hypervisor"].is_boolean());
        assert_eq!(value["profile"], "x86-64-v3");
        assert_eq!(value["qualified"], false);
        assert!(
            value["refusal"]
                .as_str()
                .unwrap()
                .starts_with("XCR0 0x802e7")
        );
        assert_eq!(value["probe"], serde_json::Value::Null);

        let mut out = Vec::new();
        write_verdict_json(&mut out, CpuProfile::X86_64V3, true, None, None).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["qualified"], true);
        assert_eq!(value["refusal"], serde_json::Value::Null);
    }

    #[test]
    fn only_a_failed_validation_of_an_armed_counter_is_inexact() {
        assert_eq!(
            inexact_branch_counter(true, || Err("SpecLockMap is enabled".into())),
            Some("SpecLockMap is enabled".into())
        );
        assert_eq!(inexact_branch_counter(true, || Ok(())), None);
        assert_eq!(
            inexact_branch_counter(false, || panic!("no counter, nothing to validate")),
            None
        );
    }

    /// Two failures that differ only in a measured count are one kind, so two
    /// probes of one host report the same verdict.
    #[test]
    fn a_validation_failure_kind_carries_no_measured_count() {
        let failure = |actual_events| PmuValidationError::HardwareCountersNotWorking {
            actual_events,
            expected_min_events: 500,
            config: 0x5101c4,
        };
        assert_ne!(failure(91).to_string(), failure(2374).to_string());
        assert_eq!(
            validation_failure_kind(&failure(91)),
            "HardwareCountersNotWorking"
        );
        assert_eq!(
            validation_failure_kind(&failure(91)),
            validation_failure_kind(&failure(2374))
        );
        assert_eq!(
            validation_failure_kind(&PmuValidationError::IocPeriodBugDetected),
            "IocPeriodBugDetected"
        );
    }

    #[test]
    fn cpu_identity_reads_the_first_processor() {
        let cpuinfo = "processor\t: 0\nvendor_id\t: AuthenticAMD\ncpu family\t: 25\n\
                       model\t\t: 160\nmodel name\t: AMD EPYC 9D64 88-Core Processor\n\
                       microcode\t: 0xaa0021c\n\nprocessor\t: 1\nvendor_id\t: Other\n";
        assert_eq!(
            cpu_identity_from(cpuinfo),
            "CPU AMD EPYC 9D64 88-Core Processor (AuthenticAMD family 25 model 160 microcode \
             0xaa0021c)"
        );
        assert_eq!(
            cpu_identity_from(""),
            "CPU unknown (unknown family unknown model unknown microcode unknown)"
        );
    }

    /// A reader that hands out `piece` bytes per read and counts what it gave.
    struct Pieces<'a> {
        text: &'a [u8],
        piece: usize,
        given: usize,
    }

    impl Read for Pieces<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let rest = &self.text[self.given.min(self.text.len())..];
            let n = rest.len().min(self.piece).min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            self.given += n;
            Ok(n)
        }
    }

    #[test]
    fn cpu_identity_reads_only_the_first_block() {
        let cpuinfo = "processor\t: 0\nvendor_id\t: AuthenticAMD\ncpu family\t: 25\n\
                       model\t\t: 160\nmodel name\t: AMD EPYC 9D64 88-Core Processor\n\
                       microcode\t: 0xaa0021c\n\nprocessor\t: 1\nvendor_id\t: Other\n";
        let end = cpuinfo.find("\n\n").unwrap() + 2;
        // 1, 2 and 7 bytes per read put the blank line across two reads.
        for piece in [1, 2, 7, 4096] {
            let mut reader = Pieces {
                text: cpuinfo.as_bytes(),
                piece,
                given: 0,
            };
            let block = first_block(&mut reader).unwrap();
            assert_eq!(block, cpuinfo[..end - 1], "{piece} bytes per read");
            assert_eq!(
                cpu_identity_from(&block),
                cpu_identity_from(cpuinfo),
                "{piece} bytes per read"
            );
            // It stops reading in the read that ends the block.
            assert!(
                reader.given < end + piece,
                "{piece} bytes per read: read {} bytes, the block ends at {end}",
                reader.given
            );
        }
    }

    #[test]
    fn a_cpuinfo_without_a_blank_line_is_read_to_its_end_or_the_limit() {
        let one_block = "processor\t: 0\nvendor_id\t: GenuineIntel\n";
        assert_eq!(first_block(one_block.as_bytes()).unwrap(), one_block);
        let mut endless = Pieces {
            text: &[b'x'; 4 * FIRST_BLOCK_LIMIT],
            piece: 4096,
            given: 0,
        };
        let text = first_block(&mut endless).unwrap();
        assert!(text.len() >= FIRST_BLOCK_LIMIT && text.len() < FIRST_BLOCK_LIMIT + 4096);
        assert_eq!(endless.given, text.len());
    }

    /// On this host, the first block names the same CPU as the whole file.
    #[test]
    fn cpu_identity_matches_the_whole_file() {
        let whole = std::fs::read_to_string("/proc/cpuinfo").expect("read /proc/cpuinfo");
        assert_eq!(cpu_identity(), cpu_identity_from(&whole));
        // x86 names the family in every block; other architectures do not.
        #[cfg(target_arch = "x86_64")]
        assert!(
            !cpu_identity().contains("unknown family"),
            "{}",
            cpu_identity()
        );
    }
}
