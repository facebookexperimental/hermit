/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Host-side sinks for the access trace and the schedule recording
//! under `--image`.
//!
//! The trace and the schedule file it needs are opened here, in the
//! host namespace before the container replaces its root, and handed
//! to Detcore as inherited descriptors (see `Config::access_trace_fd`
//! and `Config::record_preemptions_fd`). `arm` runs on every launch
//! and sets the slot for that launch: `None` when the launch requests
//! no sink, so a stale sink can never leak into a later launch of the
//! same process. A launch that fails before its container runs removes
//! the files it created, whatever the failure's class
//! (`launch_in_container`). Once the container child exits,
//! `finish_launch` (called by `launch_armed`) decides the files' fate
//! from Hermit's own exit mapping: kept, with the parent's descriptor
//! copies dropped (`clear`), unless the launch ended in a Hermit internal
//! failure, which removes the files the launch created
//! (`disarm_on_failure`).
//! The writers in the child hold their own duplicates and flush before
//! a normal exit; after a wall-clock fallback kill they may not have,
//! so a kept file can be partial or empty.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;

use hermit::Error;

use super::super::audit::record::SCHEDULE_FILE;
use super::super::audit::record::TRACE_FILE;
use super::RunOpts;

/// The lowest descriptor number a sink is duplicated to. Numbers
/// 198-204 are reserved for native roles (`verify_inputs`), and
/// sinks duplicate above them so they cannot perturb the guest's
/// descriptor namespace.
const SINK_FD_MIN: i32 = 205;

struct ArmedSinks {
    trace: Option<OwnedFd>,
    schedule: Option<OwnedFd>,
    /// Files this launch created, removed if the launch fails
    /// after arming (see `disarm_on_failure`).
    created: Vec<PathBuf>,
}

fn slot() -> &'static Mutex<Option<ArmedSinks>> {
    static SLOT: OnceLock<Mutex<Option<ArmedSinks>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Absolutize `path` against the current directory and normalize `.`
/// and `..` components lexically (no filesystem access).
pub(super) fn absolutize(path: &Path) -> Result<PathBuf, Error> {
    let absolute = std::path::absolute(path).map_err(|err| {
        Error::msg(format!(
            "cannot resolve {} against the current directory: {err}",
            path.display()
        ))
    })?;
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Resolve `path` as the kernel would for creation: the parent of the
/// un-normalized absolute path canonicalized (symlinks and `..` resolved
/// in the kernel's order, so a `..` after a symlinked component lands
/// where the kernel lands it), the file name joined onto it. A path
/// naming no file is refused. A parent that cannot be canonicalized
/// keeps the un-normalized absolute form, `..` included, so
/// `check_parent` sees the component the kernel would fail on and
/// refuses by that spelling; no lexical `..` popping can create a file
/// the kernel would not.
fn resolve_sink_path(path: &Path) -> Result<PathBuf, Error> {
    let absolute = std::path::absolute(path).map_err(|err| {
        Error::msg(format!(
            "cannot resolve {} against the current directory: {err}",
            path.display()
        ))
    })?;
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(Error::msg(format!(
            "{} names no file; pass the path of a file",
            path.display()
        )));
    };
    match std::fs::canonicalize(parent) {
        Ok(canonical) => Ok(canonical.join(name)),
        Err(_) => Ok(absolute.clone()),
    }
}

/// Resolve an input the run reads after arming: its full canonical path
/// when it exists (a final symlink resolved), else its sink resolution.
fn resolve_input_path(path: &Path) -> Result<PathBuf, Error> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(_) => resolve_sink_path(path),
    }
}

/// Whether two resolved paths name one file: the same path, or, for
/// files that exist, the same device and inode (a hard link).
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if a == b {
        return true;
    }
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Refuse a sink whose final component is a symlink: creating it would
/// follow the link and truncate whatever it points at, which no alias
/// comparison of spellings can see.
fn refuse_symlinked_sink(sink: &Option<PathBuf>, what: &str) -> Result<(), Error> {
    if let Some(sink) = sink
        && std::fs::symlink_metadata(sink).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(symlinked_sink_error(sink, what));
    }
    Ok(())
}

fn symlinked_sink_error(sink: &Path, what: &str) -> Error {
    Error::msg(format!(
        "the {what} file {} is a symlink, and creating it would truncate its target; \
         pass the path of a regular file",
        sink.display()
    ))
}

/// The resolved (trace, schedule) destination paths of this launch.
/// `None` where the launch names no such sink.
pub(super) fn resolved_paths(opts: &RunOpts) -> Result<(Option<PathBuf>, Option<PathBuf>), Error> {
    let config = &opts.det_opts.det_config;
    let trace = match &config.access_trace {
        Some(path) => Some(resolve_sink_path(path)?),
        None => None,
    };
    let schedule = match &config.record_preemptions_to {
        Some(path) => Some(resolve_sink_path(path)?),
        None => None,
    };
    if trace.is_none() && schedule.is_none() {
        // A launch with no sink resolves none of its inputs here, so it is
        // untouched by the sink rules by construction.
        return Ok((None, None));
    }
    refuse_symlinked_sink(&trace, "access trace")?;
    refuse_symlinked_sink(&schedule, "schedule")?;
    refuse_sink_aliases(opts, &trace, &schedule)?;
    Ok((trace, schedule))
}

/// Refuse sink destinations that alias each other or an input the run
/// reads after arming: two open descriptions of one file corrupt both,
/// and arming truncates an input before the run loads it. The inputs
/// are the two schedule replays, the networking replay, the
/// happens-before specification, and a local `--image` source (an
/// oci-dir is read file by file, so no sink may lie inside it).
fn refuse_sink_aliases(
    opts: &RunOpts,
    trace: &Option<PathBuf>,
    schedule: &Option<PathBuf>,
) -> Result<(), Error> {
    if let (Some(trace), Some(schedule)) = (trace, schedule)
        && same_file(trace, schedule)
    {
        return Err(Error::msg(format!(
            "the access trace and the schedule name the same file {}; pass different paths",
            trace.display()
        )));
    }
    let config = &opts.det_opts.det_config;
    let sinks = [(trace, "access trace"), (schedule, "schedule")];
    for (input, flag) in [
        (&config.replay_schedule_from, "--replay-schedule-from"),
        (&config.replay_preemptions_from, "--replay-preemptions-from"),
        (&opts.replay_networking, "--replay-networking"),
        (&opts.happens_before, "--happens-before"),
    ] {
        let Some(input) = input else { continue };
        let input = resolve_input_path(input)?;
        for (sink, what) in sinks {
            if let Some(sink) = sink
                && same_file(sink, &input)
            {
                return Err(Error::msg(format!(
                    "the {what} file {} is the {flag} input; arming truncates it before the run loads it, so pass a different path",
                    input.display()
                )));
            }
        }
    }
    if let Some(image) = &opts.image
        && let crate::app::image_source::ImageSourceRef::Local { kind, path } =
            crate::app::image_source::parse_image_source(image)
    {
        let source = resolve_input_path(&path)?;
        for (sink, what) in sinks {
            let Some(sink) = sink else { continue };
            let inside = match kind {
                crate::app::image_source::LocalImageKind::OciDir => sink.starts_with(&source),
                crate::app::image_source::LocalImageKind::DockerArchive => same_file(sink, &source),
            };
            if inside {
                return Err(Error::msg(format!(
                    "the {what} file {} lies in the --image {} source {}; arming writes it before the image is read, so pass a path outside the image",
                    sink.display(),
                    kind.prefix(),
                    source.display()
                )));
            }
        }
    }
    Ok(())
}

/// Duplicate `fd` with `F_DUPFD_CLOEXEC` to a number at or above
/// [`SINK_FD_MIN`].
fn dup_high(fd: i32) -> Result<OwnedFd, Error> {
    // SAFETY: fcntl with F_DUPFD_CLOEXEC duplicates a valid open
    // descriptor; the result is a new descriptor this process owns.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, SINK_FD_MIN) };
    if dup < 0 {
        return Err(Error::from(std::io::Error::last_os_error()));
    }
    // SAFETY: `dup` is a fresh descriptor returned by fcntl above.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn check_parent(path: &Path, what: &str) -> Result<(), Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    match std::fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(Error::msg(format!(
            "cannot create {what} file {}: {} is not a directory; pass a path in a \
             directory that exists and is writable",
            path.display(),
            parent.display()
        ))),
        Err(err) => Err(Error::msg(format!(
            "cannot create {what} file {}: {err}; pass a path in a directory that \
             exists and is writable",
            path.display()
        ))),
    }
}

fn create_sink(path: &Path, what: &str, created: &mut Vec<PathBuf>) -> Result<OwnedFd, Error> {
    // `File::create` plus O_NOFOLLOW: the open itself refuses a final
    // symlink, so a link that appears after `refuse_symlinked_sink`
    // looked is refused too, never followed and truncated.
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                return symlinked_sink_error(path, what);
            }
            Error::msg(format!(
                "cannot create {what} file {}: {err}; pass a path in a directory that \
                 exists and is writable",
                path.display()
            ))
        })?;
    // Recorded before the duplicate: a failed duplicate still
    // leaves a created file the failure cleanup must remove.
    created.push(path.to_path_buf());
    dup_high(file.as_raw_fd())
}

/// Create both sinks, recording each created file in `created` (so a
/// failure after the first leaves the caller what to remove).
fn create_sinks(
    trace: &Option<PathBuf>,
    schedule: &Option<PathBuf>,
    created: &mut Vec<PathBuf>,
) -> Result<(Option<OwnedFd>, Option<OwnedFd>), Error> {
    let trace = match trace {
        Some(path) => Some(create_sink(path, "access trace", created)?),
        None => None,
    };
    let schedule = match schedule {
        Some(path) => Some(create_sink(path, "schedule", created)?),
        None => None,
    };
    Ok((trace, schedule))
}

/// Recheck the audited fixed-name rule on canonicalized parents: the
/// refusal checked lexically before `DIR` existed; by arm time the
/// record directory exists, so a symlinked spelling is caught here.
fn recheck_audited(
    opts: &RunOpts,
    trace: &Option<PathBuf>,
    schedule: &Option<PathBuf>,
) -> Result<(), Error> {
    let Some(dir) = &opts.audit else {
        return Ok(());
    };
    let dir = absolutize(dir)?;
    let canonical_dir = std::fs::canonicalize(&dir).map_err(|err| {
        Error::msg(format!(
            "cannot resolve the audit record directory {}: {err}",
            dir.display()
        ))
    })?;
    for (path, fixed) in [(trace, TRACE_FILE), (schedule, SCHEDULE_FILE)] {
        let Some(path) = path else { continue };
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        let canonical_parent = std::fs::canonicalize(parent)
            .map_err(|err| Error::msg(format!("cannot resolve {}: {err}", parent.display())))?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        if canonical_parent != canonical_dir || name.as_deref() != Some(fixed) {
            return Err(Error::msg(format!(
                "the audited sink {} does not name {}; audited trace and schedule \
                 files live at fixed names in the record directory",
                path.display(),
                dir.join(fixed).display()
            )));
        }
    }
    Ok(())
}

/// Arm this launch's sinks. Sets the slot on every call: `None` when
/// the launch is not an image launch or names no sink. Two-phase: both
/// parents are checked before either file is created, and files this
/// arm created are removed when a later step fails.
pub(super) fn arm(opts: &RunOpts) -> Result<(), Error> {
    *slot().lock().expect("trace sink slot poisoned") = None;
    if opts.image.is_none() {
        return Ok(());
    }
    let (trace_path, schedule_path) = resolved_paths(opts)?;
    if trace_path.is_none() && schedule_path.is_none() {
        return Ok(());
    }
    // The sinks reach Detcore as descriptors the ptrace tracer inherits at
    // the clone (`access_trace_fd`, `record_preemptions_fd`, which are not
    // serialized). A backend that receives its configuration another way
    // would never see them and leave the host files empty, so it is
    // refused by name instead.
    // As the access-trace validation and the audit refusal do, a statically
    // selected application backend counts too, whatever `--backend` says.
    if opts.application_backend.is_some() || opts.selected_backend() != super::Backend::Ptrace {
        return Err(Error::msg(format!(
            "--image with --record-preemptions-to or --record-access-trace-to writes host-side \
             sinks only the ptrace backend inherits; this run selects --backend={}. Use \
             --backend=ptrace, or drop the sink option",
            opts.execution_backend_name()
        )));
    }
    recheck_audited(opts, &trace_path, &schedule_path)?;
    if let Some(path) = &trace_path {
        check_parent(path, "access trace")?;
    }
    if let Some(path) = &schedule_path {
        check_parent(path, "schedule")?;
    }
    let mut created: Vec<PathBuf> = Vec::new();
    match create_sinks(&trace_path, &schedule_path, &mut created) {
        Ok((trace, schedule)) => {
            *slot().lock().expect("trace sink slot poisoned") = Some(ArmedSinks {
                trace,
                schedule,
                created,
            });
            Ok(())
        }
        Err(err) => {
            for path in &created {
                let _ = std::fs::remove_file(path);
            }
            Err(err)
        }
    }
}

/// The armed descriptor numbers for `complete_container_config`, read
/// in the container child (which inherited the slot at the clone).
pub(super) fn armed_fds() -> (Option<i32>, Option<i32>) {
    let guard = slot().lock().expect("trace sink slot poisoned");
    match &*guard {
        Some(armed) => (
            armed.trace.as_ref().map(|fd| fd.as_raw_fd()),
            armed.schedule.as_ref().map(|fd| fd.as_raw_fd()),
        ),
        None => (None, None),
    }
}

/// End a launch whose container ran, by one rule taken from Hermit's own
/// exit mapping (`failure_exit_code`): the sink files are kept, and the
/// parent's descriptor copies dropped (`clear`), unless the launch ended
/// in a Hermit internal failure (`HERMIT_INTERNAL_FAILURE_EXIT`), which
/// removes the files this launch created (`disarm_on_failure`). So every
/// end Hermit reports with its own class keeps whatever the writers wrote:
/// the guest's status, a policy refusal, a deadline or virtual timeout, a
/// deadlock, a signal death, a log cap. A kept file can be partial, or
/// empty (a refusal before the writers start, or a wall-clock fallback
/// kill), where a by-path run would have created no file. A failure before
/// the container runs never reaches here: `launch_in_container` removes the
/// files for it, whatever its class. Because the
/// rule is the exit mapping, the sinks' fate and the exit status always
/// agree.
pub(super) fn finish_launch<T>(result: &Result<T, Error>) {
    match result {
        Err(error)
            if crate::app::failure_exit_code(error) == hermit::HERMIT_INTERNAL_FAILURE_EXIT =>
        {
            disarm_on_failure()
        }
        _ => clear(),
    }
}

/// Drop the parent's descriptor copies, keeping the files. Called by
/// `finish_launch` once the container child has exited.
pub(super) fn clear() {
    *slot().lock().expect("trace sink slot poisoned") = None;
}

/// Disarm after a launch failure past `arm`: drop the slot and
/// remove the files this launch created, so a failed plain run
/// leaves no misleading empty outputs and no sink survives into
/// a later launch of this process.
pub(super) fn disarm_on_failure() {
    let armed = slot().lock().expect("trace sink slot poisoned").take();
    if let Some(armed) = armed {
        for path in &armed.created {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    // The sink slot is process-global; serialize the tests that
    // arm it so parallel test threads cannot clear each other's
    // armed state.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn opts(args: &[&str]) -> RunOpts {
        RunOpts::parse_from(args)
    }

    /// The same file for trace and schedule refuses by name in
    /// `arm`, before the guest runs.
    #[test]
    fn sinks_naming_one_file_refuse() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let same = dir.path().join("same.json");
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-access-trace-to={}", same.display()),
            &format!("--record-preemptions-to={}", same.display()),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("name the same file"), "{err}");
        assert!(!same.exists(), "no sink file was created");
    }

    /// A sink naming a replay input refuses, and the input's
    /// bytes are untouched: arming truncates before the load.
    #[test]
    fn a_sink_naming_a_replay_input_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("record.json");
        std::fs::write(&input, b"recording").unwrap();
        let before = std::fs::read(&input).unwrap();
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-preemptions-to={}", input.display()),
            "--replay-schedule-from",
            input.to_str().unwrap(),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("is the --replay-schedule-from input"), "{err}");
        assert_eq!(
            std::fs::read(&input).unwrap(),
            before,
            "the input is unchanged"
        );
    }

    /// A sink path through a symlinked parent with `..` lands at
    /// the kernel-resolved path: the parent canonicalized, the
    /// file name joined onto it.
    #[test]
    fn a_sink_path_through_a_symlinked_parent_lands_at_the_kernel_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let sub = real.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let spelled = link.join("sub").join("..").join("trace.jsonl");
        let resolved = resolve_sink_path(&spelled).unwrap();
        assert_eq!(
            resolved,
            std::fs::canonicalize(&real).unwrap().join("trace.jsonl")
        );
    }

    /// The open itself refuses a final symlink: a link that appears
    /// after `refuse_symlinked_sink` looked (simulated by calling
    /// `create_sink` directly) is refused by name, is not recorded as
    /// created, and its target keeps its bytes.
    #[test]
    fn a_symlink_appearing_after_the_check_is_refused_by_the_open() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        let sink = dir.path().join("trace.jsonl");
        std::os::unix::fs::symlink(&target, &sink).unwrap();
        let mut created = Vec::new();
        let err = create_sink(&sink, "access trace", &mut created).unwrap_err();
        assert!(
            format!("{err:#}").contains("is a symlink, and creating it would truncate its target"),
            "{err:#}"
        );
        assert!(created.is_empty(), "{created:?}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    /// A sink whose final component is a symlink to a replay input
    /// refuses, and the input's bytes are untouched.
    #[test]
    fn a_symlinked_sink_to_a_replay_input_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("record.json");
        std::fs::write(&input, b"recording").unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&input, &link).unwrap();
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-preemptions-to={}", link.display()),
            "--replay-schedule-from",
            input.to_str().unwrap(),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("is a symlink"), "{err}");
        assert_eq!(
            std::fs::read(&input).unwrap(),
            b"recording",
            "the input is unchanged"
        );
    }

    /// Trace and schedule that are hard links of one file refuse.
    #[test]
    fn hard_linked_sinks_refuse() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("trace.jsonl");
        std::fs::write(&trace, b"").unwrap();
        let schedule = dir.path().join("schedule.json");
        std::fs::hard_link(&trace, &schedule).unwrap();
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-access-trace-to={}", trace.display()),
            &format!("--record-preemptions-to={}", schedule.display()),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("name the same file"), "{err}");
    }

    /// A sink naming the happens-before specification refuses, and the
    /// specification's bytes are untouched.
    #[test]
    fn a_sink_naming_the_happens_before_spec_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("hb.json");
        std::fs::write(&spec, b"spec").unwrap();
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-preemptions-to={}", spec.display()),
            &format!("--happens-before={}", spec.display()),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("is the --happens-before input"), "{err}");
        assert_eq!(
            std::fs::read(&spec).unwrap(),
            b"spec",
            "the spec is unchanged"
        );
    }

    /// A sink inside the oci-dir image source refuses before any file
    /// is created there.
    #[test]
    fn a_sink_inside_the_oci_dir_source_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        std::fs::create_dir(&image).unwrap();
        let trace = image.join("trace.jsonl");
        let opts = opts(&[
            "hermit",
            &format!("--image=oci-dir:{}", image.display()),
            &format!("--record-access-trace-to={}", trace.display()),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("lies in the --image oci-dir source"), "{err}");
        assert!(!trace.exists(), "no sink file was created in the image");
    }

    /// A `..` after a symlinked component lands where the kernel lands
    /// it (the symlink's target's parent), not where lexically popping
    /// the symlinked component would.
    #[test]
    fn a_dotdot_after_a_symlinked_component_lands_at_the_kernel_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let deep = dir.path().join("real").join("deep");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        let link = a.join("link");
        std::os::unix::fs::symlink(&deep, &link).unwrap();
        let spelled = link.join("..").join("trace.jsonl");
        let resolved = resolve_sink_path(&spelled).unwrap();
        let kernel = std::fs::canonicalize(dir.path().join("real"))
            .unwrap()
            .join("trace.jsonl");
        assert_eq!(resolved, kernel);
        assert_ne!(
            resolved,
            std::fs::canonicalize(&a).unwrap().join("trace.jsonl")
        );
    }

    /// `finish_launch` follows Hermit's exit mapping: a value and every end
    /// Hermit reports with its own class keep the sink; a Hermit internal
    /// failure removes it. Each error's class is asserted through
    /// `failure_exit_code`, which binds the test to the rule's one source.
    #[test]
    fn finish_launch_keeps_every_reported_end_and_removes_internal_failures() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        use crate::app::container::LogCapExceeded;
        use crate::app::container::PolicyRefusal;
        use crate::app::container::RunTimeoutMarker;
        use crate::app::container::SchedulerOutcome;
        use crate::app::container::SignalDeath;
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("access-trace.jsonl");
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-access-trace-to={}", trace.display()),
            "/bin/true",
        ]);
        arm(&opts).unwrap();
        finish_launch(&Ok::<(), Error>(()));
        assert!(trace.exists(), "a value keeps its sink");
        assert_eq!(armed_fds(), (None, None), "a value: the slot is cleared");
        std::fs::remove_file(&trace).unwrap();
        let kept = [
            (
                Error::msg("deadlock").context(SchedulerOutcome(
                    detcore::TerminalOutcome::GuestDeadlock,
                    None,
                )),
                "a scheduler terminal outcome",
            ),
            (
                Error::msg("the run passed its --timeout").context(RunTimeoutMarker),
                "a wall-clock timeout",
            ),
            (
                Error::msg("refused mid-run").context(PolicyRefusal),
                "a policy refusal",
            ),
            (
                Error::msg("killed").context(SignalDeath(9)),
                "a signal death",
            ),
            (Error::msg("log full").context(LogCapExceeded), "a log cap"),
        ];
        for (error, what) in kept {
            assert_ne!(
                crate::app::failure_exit_code(&error),
                hermit::HERMIT_INTERNAL_FAILURE_EXIT,
                "{what} is not an internal failure"
            );
            arm(&opts).unwrap();
            finish_launch(&Err::<(), Error>(error));
            assert!(trace.exists(), "{what} keeps its sink");
            assert_eq!(armed_fds(), (None, None), "{what}: the slot is cleared");
            std::fs::remove_file(&trace).unwrap();
        }
        let internal = Error::msg("container setup failed");
        assert_eq!(
            crate::app::failure_exit_code(&internal),
            hermit::HERMIT_INTERNAL_FAILURE_EXIT
        );
        arm(&opts).unwrap();
        finish_launch(&Err::<(), Error>(internal));
        assert!(!trace.exists(), "an internal failure removes its sink");
        assert_eq!(
            armed_fds(),
            (None, None),
            "an internal failure: the slot is cleared"
        );
    }

    /// A `..` after a missing component refuses, as the kernel fails on the
    /// missing component, and creates no file where popping the `..`
    /// lexically would have put it.
    #[test]
    fn a_dotdot_after_a_missing_component_refuses_and_creates_nothing() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let spelled = dir.path().join("missing").join("..").join("trace.jsonl");
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-access-trace-to={}", spelled.display()),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("cannot create access trace file"), "{err}");
        assert!(
            !dir.path().join("trace.jsonl").exists(),
            "nothing was created where lexical popping lands"
        );
    }

    /// A launch with no sink resolves none of its inputs, so an input that
    /// names no file does not refuse it.
    #[test]
    fn a_sinkless_launch_resolves_no_inputs() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            "--replay-schedule-from",
            "/nonexistent/..",
            "/bin/true",
        ]);
        arm(&opts).unwrap();
        assert_eq!(armed_fds(), (None, None));
    }

    /// A statically selected application backend (an executable's adapter)
    /// refuses a sink by its name even when `--backend` is the default
    /// ptrace, as the access-trace validation and the audit refusal do.
    #[test]
    fn a_sink_under_an_application_backend_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let schedule = dir.path().join("schedule.json");
        let mut opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-preemptions-to={}", schedule.display()),
            "/bin/true",
        ]);
        opts.application_backend = Some("test-adapter");
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("--backend=test-adapter"), "{err}");
        assert!(!schedule.exists(), "no sink file was created");
    }

    /// Under a backend other than ptrace, which does not inherit the sink
    /// descriptors, a sink refuses by name and no file is created.
    #[test]
    fn a_sink_under_a_non_ptrace_backend_refuses() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let schedule = dir.path().join("schedule.json");
        let schedule_arg = format!("--record-preemptions-to={}", schedule.display());
        let opts = super::super::run_opts_for(&[
            "hermit",
            "--backend",
            "kvm",
            "run",
            "--image=oci-dir:/img",
            schedule_arg.as_str(),
            "/bin/true",
        ]);
        let err = arm(&opts).unwrap_err().to_string();
        assert!(err.contains("--backend=kvm"), "{err}");
        assert!(!schedule.exists(), "no sink file was created");
    }

    /// A launch failure after arming removes the files this
    /// launch created and clears the slot.
    #[test]
    fn disarm_on_failure_removes_created_sinks() {
        if crate::app::test_isolation::rerun_alone() {
            return;
        }
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("access-trace.jsonl");
        let opts = opts(&[
            "hermit",
            "--image=oci-dir:/img",
            &format!("--record-access-trace-to={}", trace.display()),
            "/bin/true",
        ]);
        arm(&opts).unwrap();
        assert!(trace.exists(), "the sink was created");
        assert!(armed_fds().0.is_some(), "the slot is armed");
        disarm_on_failure();
        assert!(!trace.exists(), "the created sink is removed");
        assert_eq!(armed_fds(), (None, None), "the slot is cleared");
    }
}
