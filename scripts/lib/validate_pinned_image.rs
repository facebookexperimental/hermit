/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Read-only admission for the exact image consumed by selected DAG commands.
//!
//! This runs after plan/cache returns. It does not prepare images or reserve
//! them: the wrapper repeats the same bounded check before every container.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::process::ExitStatus;

use dagrun::DagConfig;

use crate::COULD_NOT_RUN_EXIT_CODE;
use crate::RunSummary;
use crate::validate_admission::BoundExecutionPlan;

const WRAPPER: &str = "./ci/hermetic/run-in-pinned-root.sh";

/// The README.md heading that says how to install Podman and build the pinned
/// image. The wrapper's own lines name the same heading.
const README_SECTION: &str = "Running the validation suite";

#[derive(Debug)]
struct Probe {
    env: BTreeMap<String, String>,
    digest: Option<String>,
    consumers: Vec<String>,
}

fn selected_probes(cfg: &DagConfig, second: Option<&DagConfig>) -> Result<Vec<Probe>, String> {
    let mut groups: BTreeMap<(BTreeMap<String, String>, Option<String>), Vec<String>> =
        BTreeMap::new();
    for cfg in std::iter::once(cfg).chain(second) {
        for step in &cfg.steps {
            if step.skip_reason.is_some() {
                continue;
            }
            // The committed generator renders a direct wrapper invocation,
            // not an arbitrary shell program that might mention its pathname.
            // Inspect that executable, never the node name/label/payload text.
            // The driver separately authenticates the complete selected graph.
            let argv = match shell_words::split(&step.cmd) {
                Ok(argv) => argv,
                Err(error) if step.cmd.trim_start().starts_with(WRAPPER) => {
                    return Err(format!(
                        "{}: invalid pinned-root quoting: {error}",
                        step.tag()
                    ));
                }
                Err(_) => continue,
            };
            if argv.first().map(String::as_str) != Some(WRAPPER) {
                continue;
            }
            let boundary = argv
                .iter()
                .position(|arg| arg == "--")
                .ok_or_else(|| format!("{}: missing pinned-root payload boundary", step.tag()))?;
            let tail = &argv[boundary..];
            let mapped = hermit_manifest_plan::validation_dag::family_image_reference(&step.tag());
            let digests: Vec<&str> = argv[1..boundary]
                .windows(2)
                .filter(|pair| pair[0] == "--digest")
                .map(|pair| pair[1].as_str())
                .collect();
            let digest_ok = match (mapped, digests.as_slice()) {
                (None, []) => true,
                (Some(reference), [present]) => *present == reference,
                _ => false,
            };
            let expected_guard = if mapped.is_some() {
                hermit_manifest_plan::validation_dag::TEST_NODE_COMMAND_GUARD
            } else {
                hermit_manifest_plan::validation_dag::PINNED_ROOT_COMMAND_GUARD
            };
            if tail.len() != 6
                || tail[1] != "bash"
                || tail[2] != "-c"
                || tail[4] != "bash"
                || tail[3] != expected_guard
                || !digest_ok
                || argv[1..boundary].iter().any(|arg| arg == "--check-image")
            {
                return Err(format!(
                    "{}: unrecognized canonical pinned-root invocation; cannot bind its image",
                    step.tag()
                ));
            }
            // Preserve every declared outer environment value, including any
            // future Podman storage setting. Only identical environments and
            // digests share a probe. All other caller environment is inherited.
            groups
                .entry((step.env.clone(), mapped.map(str::to_string)))
                .or_default()
                .push(step.tag());
        }
    }
    Ok(groups
        .into_iter()
        .map(|((env, digest), consumers)| Probe {
            env,
            digest,
            consumers,
        })
        .collect())
}

fn probe_command(root: &Path, probe: &Probe) -> Command {
    let mut command = Command::new(root.join(WRAPPER));
    command.arg("--check-image");
    if let Some(digest) = &probe.digest {
        command.args(["--digest", digest]);
    }
    command.current_dir(root).envs(&probe.env);
    command
}

fn refusal(profile: &str, reason: String) -> Box<RunSummary> {
    let mut summary = RunSummary::refused(
        COULD_NOT_RUN_EXIT_CODE,
        profile,
        "selected pinned-root image",
        vec![
            reason,
            "No DAG node or product test was executed; no passing receipt was produced.".into(),
        ],
    );
    summary.executed_tests = Some(0);
    summary.passed_tests = Some(0);
    // Nothing executed, so the diagnostic count is exactly zero too: a
    // current (schema 8) result states it rather than omitting it.
    summary.diagnostic_failed_tests = Some(0);
    summary.skipped_tests = Some(0);
    Box::new(summary)
}

fn admit_with(
    plan: &BoundExecutionPlan,
    profile: &str,
    mut inspect: impl FnMut(&Probe) -> std::io::Result<ExitStatus>,
) -> Result<(), Box<RunSummary>> {
    let probes = selected_probes(&plan.cfg, plan.second.as_ref())
        .map_err(|error| refusal(profile, error))?;
    for probe in probes {
        let status = inspect(&probe).map_err(|error| {
            refusal(
                profile,
                format!(
                    "Cannot start the read-only image probe for {}: {error}",
                    probe.consumers.join(", ")
                ),
            )
        })?;
        if !status.success() {
            return Err(refusal(
                profile,
                probe_refusal_reason(status, &probe.consumers.join(", ")),
            ));
        }
    }
    Ok(())
}

/// The refusal's reason for a failed probe, saying only what the status tells
/// this side, as the wrapper's `--check-image` documents it. 1 is Podman's own
/// answer that the image is absent from the store it read. 127 means some
/// command the probe runs was not found; only the wrapper knows which, and its
/// line above names it (podman itself, when podman is not on PATH). Any other
/// status says nothing certain about a missing prerequisite, so it keeps the
/// probe's own account.
fn probe_refusal_reason(status: ExitStatus, consumers: &str) -> String {
    let (what, next) = match status.code() {
        Some(1) => (
            "The pinned image is not in this user's Podman store: Podman says it is absent",
            format!("Build it as README.md's \"{README_SECTION}\" section shows."),
        ),
        Some(127) => (
            "A command the image probe runs was not found; the lines above name it",
            format!(
                "Validation needs Podman and the pinned image; README.md's \"{README_SECTION}\" section says how to get both."
            ),
        ),
        _ => {
            return format!(
                "Read-only exact-image probe returned {status} for selected consumers [{consumers}]; its raw stdout/stderr are retained above. The wrapper distinguishes absence from unavailable inspection; no image preparation or fallback was attempted."
            );
        }
    };
    format!(
        "{what} ({status}). Validation runs [{consumers}] inside the pinned image with Podman. {next} Nothing was prepared, and nothing falls back to the host."
    )
}

pub(crate) fn admit(
    root: &Path,
    plan: &BoundExecutionPlan,
    profile: &str,
) -> Result<(), Box<RunSummary>> {
    // Inherit the raw streams rather than capturing pipes whose EOF could be
    // held by another process. The shared wrapper owns a 10s query bound plus
    // 2s forced-stop grace; status() waits for that bounded command.
    admit_with(plan, profile, |probe| probe_command(root, probe).status())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Output;

    use super::*;

    /// The wrapper bounds each of the exact-image probe's two attempts at
    /// 120 s of WALL time and retries a timed-out first attempt once. The two
    /// timed tests shorten the bound to PROBE_BOUND_S, so both attempts finish
    /// in seconds: a probe that dies on TERM takes 2 x 5 = 10 s, and one that
    /// ignores TERM takes 2 x (5 + 2 s forced-stop grace) = 14 s.
    const PROBE_BOUND_ENV: &str = "HERMIT_PINNED_IMAGE_PROBE_BOUND_S";
    const PROBE_BOUND_S: &str = "5";

    fn root() -> &'static Path {
        Path::new(file!())
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
    }

    fn observed(case: &str, output: Output) -> Output {
        eprintln!(
            "PINNED_IMAGE_CONTROL {}",
            serde_json::json!({
                "case": case, "raw_exit": output.status.code(), "signal": output.status.signal(),
                "stdout_bytes": output.stdout, "stderr_bytes": output.stderr,
            })
        );
        output
    }

    struct Fixture {
        dir: tempfile::TempDir,
        path: std::ffi::OsString,
        reference: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let here = dir.path().join("ci/hermetic");
            std::fs::create_dir_all(&here).unwrap();
            for name in ["run-in-pinned-root.sh", "image.digest"] {
                crate::exec_safe_fs::copy(root().join("ci/hermetic").join(name), here.join(name))
                    .unwrap();
            }
            let bin = dir.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let podman = bin.join("podman");
            crate::exec_safe_fs::write_executable(
                &podman,
                r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$PROBE_CALLS"
printf '%s\n' "${CONTAINERS_STORAGE_CONF:-inherited}" >> "$PROBE_STORES"
if [[ $# == 3 && $1 == image && $2 == exists ]]; then
    case ${PROBE_MODE:-present} in
        error) printf 'exact inspection error\n' >&2; exit "${PROBE_ERROR:-125}" ;;
        hang) cat "/proc/$$/stat" > "$PROBE_GENERATION"; exec sleep 300 ;;
        ignore-term) trap '' TERM; cat "/proc/$$/stat" > "$PROBE_GENERATION"; exec sleep 300 ;;
    esac
    [[ $3 == "$(cat "$PROBE_AVAILABLE")" ]] && exit 0
    exit 1
fi
if [[ ${1:-} == run ]]; then
    : > "$PROBE_PAYLOAD"
    exit "${PROBE_PAYLOAD_EXIT:-0}"
fi
echo 'unexpected mutating or unknown Podman command' >&2
exit 91
"#,
                0o755,
            )
            .unwrap();
            let reference = std::fs::read_to_string(here.join("image.digest"))
                .unwrap()
                .trim()
                .to_string();
            std::fs::write(dir.path().join("available"), &reference).unwrap();
            let mut paths = vec![bin];
            paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            let path = std::env::join_paths(paths).unwrap();
            Self {
                dir,
                path,
                reference,
            }
        }

        fn command(&self) -> Command {
            let mut command = Command::new(self.dir.path().join(WRAPPER));
            self.configure(&mut command);
            command
        }

        fn configure(&self, command: &mut Command) {
            command
                .current_dir(self.dir.path())
                .env("PATH", &self.path)
                .env("PROBE_CALLS", self.dir.path().join("calls"))
                .env("PROBE_STORES", self.dir.path().join("stores"))
                .env("PROBE_AVAILABLE", self.dir.path().join("available"))
                .env("PROBE_PAYLOAD", self.dir.path().join("payload"))
                .env("PROBE_GENERATION", self.dir.path().join("generation"));
        }

        fn check(&self) -> Output {
            observed(
                "check-image",
                self.command().arg("--check-image").output().unwrap(),
            )
        }

        fn run(&self) -> Output {
            observed(
                "late-payload",
                self.command()
                    .args(["--src", ".", "--out", "out", "--", "true"])
                    .output()
                    .unwrap(),
            )
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
        }
    }

    #[test]
    fn exact_image_probe_is_read_only_and_late_guard_remains() {
        let f = Fixture::new();
        let checked = f.check();
        assert!(checked.status.success(), "{checked:?}");
        assert_eq!(f.calls(), format!("image exists {}\n", f.reference));
        assert!(!f.dir.path().join("out").exists());
        assert!(!f.dir.path().join("payload").exists());
        let ran = f.run();
        assert!(ran.status.success(), "{ran:?}");
        assert!(f.dir.path().join("payload").exists());
        assert!(
            f.calls()
                .lines()
                .any(|line| line.starts_with("run --rm --pull=never ")),
            "{}",
            f.calls()
        );
        let failed_payload = f
            .command()
            .args(["--src", ".", "--out", "out", "--", "true"])
            .env("PROBE_PAYLOAD_EXIT", "23")
            .output()
            .unwrap();
        assert_eq!(failed_payload.status.code(), Some(23));

        // The successful early observation is no image lease. Only a different
        // digest/tag remains now; the actual late wrapper must refuse it.
        std::fs::remove_file(f.dir.path().join("payload")).unwrap();
        std::fs::write(
            f.dir.path().join("available"),
            "localhost/hermit-hermetic-validate:latest",
        )
        .unwrap();
        let late = f.run();
        assert_eq!(late.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&late.stderr).contains("not present locally"));
        assert!(!f.dir.path().join("payload").exists());
        assert_eq!(
            f.calls()
                .lines()
                .filter(|line| line.starts_with("run "))
                .count(),
            2
        );
    }

    #[test]
    fn shared_pinned_cpu_dir_is_mounted_only_in_shared_form() {
        use std::os::unix::fs::PermissionsExt;

        let f = Fixture::new();
        let shared = f.dir.path().join("pinned-cpu");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let ran = f
            .command()
            .args(["--src", ".", "--out", "out", "--", "true"])
            .env("HERMIT_VALIDATE_PINNED_CPU_HOST_DIR", &shared)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        assert!(
            f.calls().contains(&format!(
                "type=bind,source={},destination=/dev/shm/hermit-pinned-cpu",
                shared.display()
            )),
            "{}",
            f.calls()
        );

        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        let calls_before = f
            .calls()
            .lines()
            .filter(|line| line.starts_with("run "))
            .count();
        let refused = f
            .command()
            .args(["--src", ".", "--out", "out", "--", "true"])
            .env("HERMIT_VALIDATE_PINNED_CPU_HOST_DIR", &shared)
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(2), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("is not a mode-1777 directory"),
            "{refused:?}"
        );
        assert_eq!(
            f.calls()
                .lines()
                .filter(|line| line.starts_with("run "))
                .count(),
            calls_before
        );
    }

    #[test]
    fn absence_and_inspection_errors_keep_actual_status_and_stderr() {
        let f = Fixture::new();
        std::fs::write(
            f.dir.path().join("available"),
            "localhost/other@sha256:".to_owned() + &"0".repeat(64),
        )
        .unwrap();
        let absent = f.check();
        assert_eq!(absent.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&absent.stderr).contains("Podman status 1"));
        for code in [125, 127] {
            let error = f
                .command()
                .arg("--check-image")
                .env("PROBE_MODE", "error")
                .env("PROBE_ERROR", code.to_string())
                .output()
                .unwrap();
            let error = observed(&format!("inspection-error-{code}"), error);
            assert_eq!(error.status.code(), Some(code));
            assert!(error.stderr.starts_with(b"exact inspection error\n"));
            let text = String::from_utf8_lossy(&error.stderr);
            assert!(text.contains("inspection unavailable"));
            assert!(!text.contains("not present locally"));
        }
        assert!(!f.dir.path().join("out").exists());
        assert!(!f.dir.path().join("payload").exists());
        assert!(
            f.calls()
                .lines()
                .all(|line| line == format!("image exists {}", f.reference))
        );
    }

    #[test]
    fn missing_podman_is_named_with_the_install_line() {
        // A host with no podman at all must be told that, with the fix,
        // never left with timeout's raw "failed to run command" line or a
        // claim about the image. The PATH below holds only the tools the
        // wrapper itself needs before the probe, found on the ambient
        // PATH, and deliberately no podman (fake or real).
        let f = Fixture::new();
        let clean_bin = f.dir.path().join("clean-bin");
        std::fs::create_dir(&clean_bin).unwrap();
        for tool in ["bash", "cat", "dirname", "timeout"] {
            let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join(tool))
                .find(|candidate| candidate.exists())
                .unwrap_or_else(|| panic!("ambient PATH has no {tool} for the clean bin"));
            std::os::unix::fs::symlink(&found, clean_bin.join(tool)).unwrap();
        }
        let output = f
            .command()
            .arg("--check-image")
            .env("PATH", &clean_bin)
            .output()
            .unwrap();
        let output = observed("no-podman", output);
        assert_eq!(output.status.code(), Some(127), "{output:?}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            text.contains("podman is required to run the pinned validation image"),
            "{text}"
        );
        assert!(text.contains("apt-get install -y podman"), "{text}");
        assert!(text.contains(&format!("\"{README_SECTION}\"")), "{text}");
        assert!(!text.contains("failed to run command"), "{text}");
        assert!(!text.contains("not present locally"), "{text}");
        assert!(f.calls().is_empty());
    }

    #[test]
    fn missing_prerequisites_refuse_in_plain_words_naming_the_readme_section() {
        let (cfg, _, _) = crate::load_committed_validation_dag(root()).unwrap();
        let plan = BoundExecutionPlan::bind(&cfg, None, None).unwrap();
        let reason = |code: i32| {
            let summary = admit_with(&plan, "quick", |_| Ok(ExitStatus::from_raw(code << 8)))
                .expect_err("nonzero probe must refuse");
            assert_eq!(summary.detail[0], "refused by: selected pinned-root image");
            summary.detail[1].clone()
        };
        // Each names only what its status tells this side: 127 cannot say
        // which command was missing, so it defers to the wrapper's own line.
        for (code, what) in [
            (
                127,
                "A command the image probe runs was not found; the lines above name it",
            ),
            (
                1,
                "The pinned image is not in this user's Podman store: Podman says it is absent",
            ),
        ] {
            let text = reason(code);
            assert!(text.starts_with(what), "{text}");
            assert!(text.contains(&format!("exit status: {code}")), "{text}");
            assert!(
                text.contains(&format!("README.md's \"{README_SECTION}\" section")),
                "{text}"
            );
            assert!(!text.contains("Podman is not installed"), "{text}");
        }
        // A status that names no prerequisite keeps the probe's own account.
        let other = reason(125);
        assert!(other.starts_with("Read-only exact-image probe returned exit status: 125"));
        assert!(!other.contains(README_SECTION));
        // The section both this module and the wrapper point to exists, under
        // the README's Requirements.
        let readme = std::fs::read_to_string(root().join("README.md")).unwrap();
        let requirements = readme
            .find("\n## Requirements\n")
            .expect("README Requirements");
        let section = readme
            .find(&format!("\n### {README_SECTION}\n"))
            .expect("README validation requirements section");
        assert!(section > requirements);
        assert!(!readme[requirements + 1..section].contains("\n## "));
        let wrapper = std::fs::read_to_string(root().join(WRAPPER)).unwrap();
        assert!(wrapper.contains(&format!("\nREADME_SECTION=\"{README_SECTION}\"\n")));
    }

    #[test]
    fn missing_or_malformed_pin_never_reaches_podman() {
        let f = Fixture::new();
        let pin = f.dir.path().join("ci/hermetic/image.digest");
        for value in [
            "".to_string(),
            "localhost/hermit-hermetic-validate:latest".to_string(),
            "name@sha256:bad".to_string(),
            format!("prefix {}", f.reference),
        ] {
            std::fs::write(&pin, value).unwrap();
            let output = f.check();
            assert_eq!(output.status.code(), Some(2));
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("invalid exact image reference")
            );
            assert!(f.calls().is_empty());
        }
        std::fs::remove_file(pin).unwrap();
        let output = f.check();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("no --digest"));
        assert!(f.calls().is_empty());
    }

    #[test]
    fn invalid_probe_bound_never_reaches_podman() {
        let f = Fixture::new();
        for value in ["", "0", "05", "x"] {
            let output = f
                .command()
                .arg("--check-image")
                .env(PROBE_BOUND_ENV, value)
                .output()
                .unwrap();
            let output = observed("invalid-probe-bound", output);
            assert_eq!(output.status.code(), Some(2), "{value:?}: {output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(PROBE_BOUND_ENV), "{stderr}");
            assert!(stderr.contains("positive integer"), "{stderr}");
            assert!(f.calls().is_empty(), "{value:?}");
        }
        // The late caller refuses the same way, before the node's run.
        let output = f
            .command()
            .args(["--src", ".", "--out", "out", "--", "true"])
            .env(PROBE_BOUND_ENV, "0")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(f.calls().is_empty());
        assert!(!f.dir.path().join("payload").exists());
        assert!(!f.dir.path().join("out").exists());
    }

    #[test]
    fn hanging_inspection_is_bounded_and_never_runs_payload() {
        let f = Fixture::new();
        let started = std::time::Instant::now();
        // Both attempts time out and the probe dies on TERM: 2 x 5 = 10 s.
        let output = f
            .command()
            .arg("--check-image")
            .env("PROBE_MODE", "hang")
            .env(PROBE_BOUND_ENV, PROBE_BOUND_S)
            .output()
            .unwrap();
        let output = observed("hanging-query", output);
        assert_eq!(output.status.code(), Some(124), "{output:?}");
        let elapsed = started.elapsed();
        eprintln!(
            "PINNED_IMAGE_HANG_ELAPSED_SECONDS {}",
            elapsed.as_secs_f64()
        );
        assert!(elapsed >= std::time::Duration::from_secs(10), "{elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("retrying once"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("inspection unavailable"));
        let saved = std::fs::read_to_string(f.dir.path().join("generation")).unwrap();
        eprintln!("PINNED_IMAGE_HANG_GENERATION {}", saved.trim());
        let pid = saved.split_once(' ').unwrap().0;
        let saved_start = saved
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap();
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(current) => {
                assert_ne!(
                    current
                        .rsplit_once(") ")
                        .unwrap()
                        .1
                        .split_whitespace()
                        .nth(19)
                        .unwrap(),
                    saved_start
                );
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => panic!("cannot verify stopped probe generation: {error}"),
        }
        assert!(!f.dir.path().join("payload").exists());
        assert!(!f.dir.path().join("out").exists());
    }

    #[test]
    fn term_ignoring_late_inspection_is_forced_to_stop_and_defers_to_the_run() {
        let f = Fixture::new();
        let started = std::time::Instant::now();
        // The late caller: a query that only timed out says nothing about the
        // image, so after the forced stop the node's own run proceeds, and that
        // run carries --pull=never, which refuses a missing image itself. Both
        // attempts are forced to stop: 2 x (5 + 2) = 14 s.
        let output = f
            .command()
            .args(["--src", ".", "--out", "out", "--", "true"])
            .env("PROBE_MODE", "ignore-term")
            .env(PROBE_BOUND_ENV, PROBE_BOUND_S)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        let output = observed("term-ignoring-late-query", output);
        eprintln!(
            "PINNED_IMAGE_FORCED_STOP_ELAPSED_SECONDS {}",
            elapsed.as_secs_f64()
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(elapsed >= std::time::Duration::from_secs(12), "{elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("sending signal TERM"), "{stderr}");
        assert!(stderr.contains("sending signal KILL"), "{stderr}");
        assert!(stderr.contains("timed out (probe status 137"), "{stderr}");
        assert!(stderr.contains("retrying once"), "{stderr}");
        assert!(f.dir.path().join("payload").exists());
        let calls = f.calls();
        let calls = calls.lines().collect::<Vec<_>>();
        // The probe, its one retry, then the node's run.
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0], format!("image exists {}", f.reference));
        assert_eq!(calls[1], calls[0], "{calls:?}");
        assert!(calls[2].starts_with("run --rm --pull=never "), "{calls:?}");

        // Admission still refuses on the same forced stop.
        std::fs::remove_file(f.dir.path().join("payload")).unwrap();
        let admission = f
            .command()
            .arg("--check-image")
            .env("PROBE_MODE", "ignore-term")
            .env(PROBE_BOUND_ENV, PROBE_BOUND_S)
            .output()
            .unwrap();
        let admission = observed("term-ignoring-admission-query", admission);
        assert_eq!(admission.status.code(), Some(137), "{admission:?}");
        assert!(String::from_utf8_lossy(&admission.stderr).contains("inspection unavailable"));
        assert!(!f.dir.path().join("payload").exists());

        let saved = std::fs::read_to_string(f.dir.path().join("generation")).unwrap();
        eprintln!("PINNED_IMAGE_FORCED_STOP_GENERATION {}", saved.trim());
        let pid = saved.split_once(' ').unwrap().0;
        let saved_start = saved
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap();
        // timeout and its direct command receive KILL together. Allow only a
        // bounded observation interval for the original command to be reaped
        // after adoption; a zombie of that generation is still not gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(current) => {
                    let current_start = current
                        .rsplit_once(") ")
                        .unwrap()
                        .1
                        .split_whitespace()
                        .nth(19)
                        .unwrap();
                    if current_start != saved_start {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "original forced-stop probe generation still present: {current}"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ESRCH) =>
                {
                    break;
                }
                Err(error) => panic!("cannot verify forced-stop probe generation: {error}"),
            }
        }
        eprintln!("PINNED_IMAGE_FORCED_STOP_ORIGINAL_GENERATION_GONE");
    }

    #[test]
    fn committed_pinned_consumer_ids_are_all_recognized() {
        let (canonical, _, _) = crate::load_committed_validation_dag(root()).unwrap();
        // This conservative census is a test of the committed generator's
        // direct-invocation contract, not a wider production trigger. A future
        // prefix or text-only mention in that DAG requires explicit review.
        let expected: BTreeSet<_> = canonical
            .steps
            .iter()
            .filter(|step| step.skip_reason.is_none() && step.cmd.contains(WRAPPER))
            .map(|step| step.tag())
            .collect();
        let probes = selected_probes(&canonical, None).unwrap();
        let recognized: BTreeSet<_> = probes
            .iter()
            .flat_map(|probe| probe.consumers.iter().cloned())
            .collect();
        assert!(!expected.is_empty());
        assert_eq!(recognized, expected);
        eprintln!(
            "PINNED_IMAGE_COMMITTED_CONSUMERS {}",
            serde_json::json!({"expected":expected,"recognized":recognized})
        );
    }

    #[test]
    fn selected_executables_and_both_lanes_own_admission() {
        let (canonical, _, _) = crate::load_committed_validation_dag(root()).unwrap();
        let pinned = canonical
            .steps
            .iter()
            .find(|s| s.tag() == "test.regular_crates")
            .unwrap()
            .clone();
        let host = canonical
            .steps
            .iter()
            .find(|s| s.tag() == "test.regular_crates_on_host")
            .unwrap()
            .clone();
        let cfg = canonical.with_steps(vec![host.clone()]);
        let mut second_step = pinned.clone();
        second_step.group = "unrelated".into();
        second_step.job = "name_without_a_pinned_suffix".into();
        second_step.env.insert(
            "CONTAINERS_STORAGE_CONF".into(),
            "/fixture/second-store".into(),
        );
        let second = canonical.with_steps(vec![second_step]);
        let plan = BoundExecutionPlan::bind(&cfg, Some(&second), None).unwrap();
        let f = Fixture::new();
        admit_with(&plan, "fixture", |probe| {
            let mut command = probe_command(f.dir.path(), probe);
            f.configure(&mut command);
            let output = command.output()?;
            Ok(output.status)
        })
        .unwrap_or_else(|s| panic!("{:?}", s.detail));
        assert_eq!(f.calls().lines().count(), 1);
        assert_eq!(
            std::fs::read_to_string(f.dir.path().join("stores")).unwrap(),
            "/fixture/second-store\n"
        );

        let mut decoy = host;
        decoy.job = "decoy_in_pinned_root".into();
        decoy.cmd = format!("printf '%s' '{WRAPPER}'");
        let mut omitted = pinned;
        omitted.skip_reason = Some(dagrun::model::IntentionalSkipReason::EmptyManifestBucket);
        let cfg = canonical.with_steps(vec![decoy, omitted]);
        let plan = BoundExecutionPlan::bind(&cfg, None, None).unwrap();
        admit_with(&plan, "host", |_| {
            panic!("nonexecuting decoy/skip must not inspect images")
        })
        .unwrap_or_else(|s| panic!("{:?}", s.detail));

        let mut bad = second;
        bad.steps[0].cmd = bad.steps[0]
            .cmd
            .replacen(" --src ", " --digest wrong --src ", 1);
        assert!(selected_probes(&bad, None).is_err());
    }

    #[test]
    fn canonical_full_and_hosted_selections_preserve_image_boundary() {
        // The real hosted entrypoint requires its existing off-record policy;
        // image admission must not turn the original invalid form into a pass.
        assert!(crate::parse_argv(&["--hosted-portable-only".into()]).is_err());
        for (argv, needs_image) in [
            (vec!["full", "--all", "--ignore-cache"], true),
            (
                vec![
                    "--hosted-portable-only",
                    crate::ALLOW_LOCAL_OFF_THE_RECORD_RUN_OPTION,
                ],
                false,
            ),
            (vec!["--only", "portable", "test.regular_crates"], true),
            (
                vec![
                    "--only",
                    "hosted-portable",
                    "test.regular_crates",
                    crate::ALLOW_LOCAL_OFF_THE_RECORD_RUN_OPTION,
                ],
                false,
            ),
        ] {
            let argv = argv.into_iter().map(str::to_owned).collect::<Vec<_>>();
            let args = crate::parse_argv(&argv).unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let plan = crate::build_plan(root(), &args, scratch.path()).unwrap();
            let executable =
                BoundExecutionPlan::bind(&plan.cfg, plan.second.as_ref(), None).unwrap();
            let probes = selected_probes(&executable.cfg, executable.second.as_ref()).unwrap();
            assert_eq!(!probes.is_empty(), needs_image, "{argv:?}");
            if needs_image {
                let mut calls = 0;
                let refused = admit_with(&executable, &plan.profile, |_| {
                    calls += 1;
                    Ok(ExitStatus::from_raw(1 << 8))
                })
                .expect_err("absent image must stop this selected plan");
                assert_eq!(calls, 1);
                assert_eq!(refused.nodes_executed, 0);
                assert_eq!(refused.executed_tests, Some(0));
            }
        }
    }

    #[test]
    fn image_refusal_uses_typed_zero_execution_service_result() {
        let f = Fixture::new();
        let (cfg, _, _) = crate::load_committed_validation_dag(root()).unwrap();
        let plan = BoundExecutionPlan::bind(&cfg, None, None).unwrap();
        for code in [1, 124, 125, 127, 137] {
            let mut summary = admit_with(&plan, "full", |_| Ok(ExitStatus::from_raw(code << 8)))
                .expect_err("nonzero probe must refuse");
            assert_eq!(summary.verdict, crate::Verdict::Refused);
            assert_eq!(summary.exit_code, COULD_NOT_RUN_EXIT_CODE);
            assert_eq!(summary.nodes_executed, 0);
            assert_eq!(summary.executed_tests, Some(0));
            assert_eq!(summary.passed_tests, Some(0));
            assert!(summary.ledger.is_none());
            summary.commit = "0123456789abcdef0123456789abcdef01234567".into();
            let path = f.dir.path().join(format!("refused-{code}.json"));
            crate::write_validation_service_result(&path, &summary).unwrap();
            let read =
                crate::ValidationServiceResult::from_json_slice(&std::fs::read(path).unwrap())
                    .unwrap();
            assert_eq!(
                read.final_validate_status,
                crate::FinalValidateStatus::CouldNotRun
            );
            assert_eq!(read.executed_nodes, 0);
            assert_eq!(read.executed_tests, Some(0));
            assert_eq!(read.passed_tests, Some(0));
            assert_eq!(read.diagnostic_failed_tests, Some(0));
            assert_eq!(read.skipped_tests, Some(0));
            assert!(
                read.detail
                    .unwrap()
                    .iter()
                    .any(|s| s.contains(&format!("exit status: {code}")))
            );
        }
        std::fs::remove_file(f.dir.path().join(WRAPPER)).unwrap();
        let unavailable = admit(f.dir.path(), &plan, "full")
            .expect_err("an unstartable probe must refuse before graph execution");
        assert_eq!(unavailable.nodes_executed, 0);
        assert_eq!(unavailable.executed_tests, Some(0));
        assert!(
            unavailable
                .detail
                .iter()
                .any(|line| line.contains("Cannot start the read-only image probe"))
        );
        assert_eq!(crate::completed_verdict(1), crate::Verdict::Fail);
    }

    #[test]
    fn family_suite_probe_is_selected_and_its_absence_refuses() {
        // F5 regression guard (seat on 814a8104): the suite bucket's
        // own probe must be selected from the committed DAG, and its
        // absence alone (default pin present) must refuse admission.
        let (canonical, _, _) = crate::load_committed_validation_dag(root()).unwrap();
        let suite_reference = hermit_manifest_plan::validation_dag::family_image_reference(
            "e2e.manifest_system_utils",
        )
        .expect("system-utils is family-mapped");
        let probes = selected_probes(&canonical, None).unwrap();
        let suite_probe = probes
            .iter()
            .find(|probe| probe.digest.as_deref() == Some(suite_reference))
            .unwrap_or_else(|| panic!("no probe carries the suite digest: {probes:?}"));
        assert!(
            suite_probe
                .consumers
                .contains(&"e2e.manifest_system_utils".to_string()),
            "suite probe consumers: {:?}",
            suite_probe.consumers
        );
        let bucket = canonical
            .steps
            .iter()
            .find(|step| step.tag() == "e2e.manifest_system_utils")
            .unwrap()
            .clone();
        let cfg = canonical.with_steps(vec![bucket]);
        let plan = BoundExecutionPlan::bind(&cfg, None, None).unwrap();
        admit_with(&plan, "portable", |_| Ok(ExitStatus::from_raw(0)))
            .unwrap_or_else(|s| panic!("{:?}", s.detail));
        let refused = admit_with(&plan, "portable", |probe| {
            if probe.digest.as_deref() == Some(suite_reference) {
                Ok(ExitStatus::from_raw(1 << 8))
            } else {
                Ok(ExitStatus::from_raw(0))
            }
        })
        .expect_err("absent suite image must refuse admission");
        assert_eq!(refused.nodes_executed, 0);
        assert_eq!(refused.executed_tests, Some(0));
        // Wrapper level: only the default pin is available, so the
        // exact suite digest check exits 1 naming its absence.
        let f = Fixture::new();
        let out = f
            .command()
            .args(["--check-image", "--digest", suite_reference])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("not present locally"),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
