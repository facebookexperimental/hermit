/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Whether the host's kernel forces a process's write to its own memory
//! through `/proc/<pid>/mem`, as Hermit's outer process probes it before a
//! run, and the decision Detcore takes from that.
//!
//! Linux writes through `/proc/<pid>/mem` with `FOLL_FORCE`, so through a
//! read-only page, only where `proc_mem_foll_force` says so (fs/proc/base.c):
//! the `proc_mem.force_override` boot policy, `always` by default, `ptrace`
//! (only the target's ptrace parent), or `never`. That is a fact of the host
//! for the whole boot. Detcore serves such a write itself on the read-only
//! `/proc` fallback, where the kernel refuses the write-open, and only where
//! the host's policy is `always`: there the guest's own write would have gone
//! through on this host.

use serde::Deserialize;
use serde::Serialize;

/// What a probe of the host's `/proc/self/mem` forced-write policy found.
/// Detcore serves a guest's write to its own memory on the read-only `/proc`
/// fallback only for [`ProcMemForce::Always`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcMemForce {
    /// No probe: a configuration made before the probe existed, a launch
    /// that does not probe, or a replay of a recording that recorded none.
    /// Detcore serves no such write.
    #[default]
    NotProbed,
    /// The probe's byte went through a private read-only page and read back:
    /// the policy is `always`.
    Always,
    /// The probe's write failed with EIO: the policy is `never`, or `ptrace`,
    /// which forces only the target's ptrace parent's write.
    NotForced,
    /// The probe failed in another way, named here (for example, the open of
    /// `/proc/self/mem` failed because the probing process's `/proc` is
    /// itself read-only).
    ProbeFailed(String),
}

impl ProcMemForce {
    /// Whether Detcore serves the write: only where the host forces it.
    pub fn serves(&self) -> bool {
        matches!(self, Self::Always)
    }

    /// The outcome in words, for a named refusal or a replay's warning.
    pub fn describe(&self) -> String {
        match self {
            Self::NotProbed => {
                "no probe of the host's /proc mem policy was made or recorded".to_owned()
            }
            Self::Always => "'always'".to_owned(),
            Self::NotForced => "the host's proc_mem.force_override is not 'always'".to_owned(),
            Self::ProbeFailed(reason) => {
                format!("the probe of the host's /proc mem policy failed: {reason}")
            }
        }
    }
}

/// The step of the probe that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcMemProbeStep {
    /// Mapping the private read-only anonymous page.
    Map,
    /// Opening `/proc/self/mem` for reading and writing.
    Open,
    /// The one-byte write through it.
    Write,
}

impl std::fmt::Display for ProcMemProbeStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Map => "mapping of a private read-only page",
            Self::Open => "open of /proc/self/mem for writing",
            Self::Write => "one-byte write through /proc/self/mem",
        })
    }
}

/// What one probe saw: a process writes one byte into a private read-only
/// anonymous page of its own through its own `/proc/self/mem`, then reads
/// the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcMemProbe {
    /// The write returned `written`; the page then read the byte back or not.
    Wrote { written: usize, read_back: bool },
    /// A step failed with this errno.
    Failed { step: ProcMemProbeStep, errno: i32 },
}

/// The decision from one probe, three outcomes and never two: the byte went
/// in and read back, `always`; the write failed with EIO, the kernel's answer
/// for a write it does not force (`mem_rw` returns EIO where
/// `access_remote_vm` writes nothing), not `always`; anything else is a
/// failed probe, named, never folded into either.
pub fn proc_mem_force_from(probe: ProcMemProbe) -> ProcMemForce {
    match probe {
        ProcMemProbe::Wrote {
            written: 1,
            read_back: true,
        } => ProcMemForce::Always,
        ProcMemProbe::Wrote {
            written: 1,
            read_back: false,
        } => ProcMemForce::ProbeFailed(
            "the one-byte write through /proc/self/mem returned 1, but the page did not read the \
             byte back"
                .to_owned(),
        ),
        ProcMemProbe::Wrote { written, .. } => ProcMemForce::ProbeFailed(format!(
            "the one-byte write through /proc/self/mem returned {written}"
        )),
        ProcMemProbe::Failed {
            step: ProcMemProbeStep::Write,
            errno: libc::EIO,
        } => ProcMemForce::NotForced,
        ProcMemProbe::Failed { step, errno } => ProcMemForce::ProbeFailed(format!(
            "the {step} failed: {}",
            std::io::Error::from_raw_os_error(errno)
        )),
    }
}

/// A replay's warning where the recording's decision and this host's probe
/// disagree, in either direction; `None` where they agree. A replay follows
/// the recording's decision whatever this host's policy: its forced writes go
/// through `PTRACE_POKEDATA`, which forces under every policy, so this host's
/// policy cannot change the replay.
pub fn replay_mismatch(recorded: &ProcMemForce, here: &ProcMemForce) -> Option<String> {
    match (recorded.serves(), here.serves()) {
        (true, false) => Some(format!(
            "recorded: served (host 'always'); this host: {}",
            here.describe()
        )),
        (false, true) => Some(format!(
            "recorded: refused ({}); this host: 'always'",
            recorded.describe()
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_that_went_in_and_read_back_is_always() {
        let force = proc_mem_force_from(ProcMemProbe::Wrote {
            written: 1,
            read_back: true,
        });
        assert_eq!(force, ProcMemForce::Always);
        assert!(force.serves());
    }

    #[test]
    fn eio_from_the_write_is_not_forced() {
        let force = proc_mem_force_from(ProcMemProbe::Failed {
            step: ProcMemProbeStep::Write,
            errno: libc::EIO,
        });
        assert_eq!(force, ProcMemForce::NotForced);
        assert!(!force.serves());
        assert_eq!(
            force.describe(),
            "the host's proc_mem.force_override is not 'always'"
        );
    }

    /// Every other outcome is a failed probe that names its step and errno,
    /// never `always` and never "not forced": EIO from another step, another
    /// errno from the write, a short or long count, a byte that did not read
    /// back.
    #[test]
    fn any_other_outcome_is_a_named_failed_probe() {
        let cases = [
            (
                ProcMemProbe::Failed {
                    step: ProcMemProbeStep::Open,
                    errno: libc::EROFS,
                },
                "open of /proc/self/mem for writing",
            ),
            (
                ProcMemProbe::Failed {
                    step: ProcMemProbeStep::Open,
                    errno: libc::EIO,
                },
                "open of /proc/self/mem for writing",
            ),
            (
                ProcMemProbe::Failed {
                    step: ProcMemProbeStep::Map,
                    errno: libc::ENOMEM,
                },
                "mapping of a private read-only page",
            ),
            (
                ProcMemProbe::Failed {
                    step: ProcMemProbeStep::Write,
                    errno: libc::EACCES,
                },
                "one-byte write through /proc/self/mem",
            ),
            (
                ProcMemProbe::Wrote {
                    written: 0,
                    read_back: false,
                },
                "returned 0",
            ),
            (
                ProcMemProbe::Wrote {
                    written: 1,
                    read_back: false,
                },
                "did not read the byte back",
            ),
        ];
        for (probe, named) in cases {
            let force = proc_mem_force_from(probe);
            assert!(
                matches!(&force, ProcMemForce::ProbeFailed(reason) if reason.contains(named)),
                "{probe:?} gave {force:?}"
            );
            assert!(!force.serves());
        }
        let refused = proc_mem_force_from(ProcMemProbe::Failed {
            step: ProcMemProbeStep::Open,
            errno: libc::EROFS,
        });
        assert!(
            refused
                .describe()
                .contains(&std::io::Error::from_raw_os_error(libc::EROFS).to_string())
        );
    }

    /// A configuration or recording without the field serves nothing.
    #[test]
    fn a_missing_field_is_not_probed_and_serves_nothing() {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default)]
            force: ProcMemForce,
        }
        let holder: Holder = serde_json::from_str("{}").unwrap();
        assert_eq!(holder.force, ProcMemForce::NotProbed);
        assert!(!holder.force.serves());
    }

    #[test]
    fn a_replay_names_a_mismatch_in_both_directions() {
        assert_eq!(
            replay_mismatch(&ProcMemForce::Always, &ProcMemForce::NotForced).as_deref(),
            Some(
                "recorded: served (host 'always'); this host: the host's \
                 proc_mem.force_override is not 'always'"
            )
        );
        assert_eq!(
            replay_mismatch(&ProcMemForce::NotForced, &ProcMemForce::Always).as_deref(),
            Some(
                "recorded: refused (the host's proc_mem.force_override is not 'always'); this \
                 host: 'always'"
            )
        );
        assert_eq!(
            replay_mismatch(&ProcMemForce::NotProbed, &ProcMemForce::Always).as_deref(),
            Some(
                "recorded: refused (no probe of the host's /proc mem policy was made or \
                 recorded); this host: 'always'"
            )
        );
        assert_eq!(
            replay_mismatch(&ProcMemForce::Always, &ProcMemForce::Always),
            None
        );
        assert_eq!(
            replay_mismatch(
                &ProcMemForce::NotForced,
                &ProcMemForce::ProbeFailed("x".to_owned())
            ),
            None
        );
    }
}
