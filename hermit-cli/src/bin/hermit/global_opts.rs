/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Error;
use clap::Parser;
use hermit::Backend;
use tracing::metadata::LevelFilter;

use super::tracing::BoundedWriter;
use super::tracing::CappedWriter;
use super::tracing::LogBudget;
use super::tracing::TracingGuard;
use super::tracing::init_stderr_tracing;
use super::tracing::init_sync_file_tracing;
use super::tracing::log_max_bytes;
use super::tracing::parse_max_log_bytes;

/// The target named by controller diagnostics written to `--log-file`. It is
/// not a tracing target: these lines are written directly, before tracing
/// starts, so `--log`/`RUST_LOG` filtering does not apply to them.
pub(crate) const CONTROLLER_TARGET: &str = "hermit::controller";

/// Hermit provides a sandbox for deterministic and reproducible execution.
/// Arbitrary programs run inside (guests) become deterministic
/// functions of their controlled inputs. Configuration flags control the
/// initial environment.
///
/// See the "run" and "record" subcommands to run programs within hermit.
/// In both modes, the host file system is visible
/// to the command run inside hermit, and the results will depend on the contents
/// (but not timestamps or inode numbers) of those inputs.
///
/// In run mode, the guest's clock is virtual and starts at the epoch given by
/// `--epoch` or `HERMIT_EPOCH`. If neither is given, `hermit run` starts it at
/// the host's current time, so time values differ from one invocation to the
/// next. Pass a fixed epoch (for example `--epoch=2026-01-01T00:00:00Z`) when
/// two runs must produce identical time values.
///
/// In run and record mode, by default (`--network=local`), the guest gets its
/// own network namespace with only a loopback interface. `--network=host`
/// exposes the host network, which gives up isolation and reproducibility. A
/// recording stores its choice, and `hermit replay` replays in the same network.
/// `--gdbserver`, and a replay served to gdb, keep the guest's network: the
/// gdbserver's port is bound in the host's network namespace, where a host gdb
/// client reaches it.
///
/// In record mode, the guest's system call results are saved so that
/// `hermit replay` can reproduce the execution. Recordings are stored in
/// `$XDG_CACHE_HOME/hermit`, which is `~/.cache/hermit` when XDG_CACHE_HOME is
/// unset; `--data-dir` or `HERMIT_DATA_DIR` selects another directory.
///
/// Below are options common to all subcommands.
#[derive(Debug, Parser, Clone)]
#[command(group(clap::ArgGroup::new(HOST_OUTPUTS).multiple(true)))]
pub struct GlobalOpts {
    /// The verbosity level of log output.
    #[clap(short, long, value_name = "LEVEL", env = "HERMIT_LOG")]
    pub log: Option<LevelFilter>,

    /// Log to a file instead of the terminal. The path is resolved on the HOST,
    /// exactly like a shell redirect, not inside the container the guest runs in.
    /// A verification keeps its own log for each run, so under `--verify` or
    /// `--verify-run` this file takes only Hermit's notices, not the runs'
    /// tracing.
    #[clap(long, value_name = "FILE", env = "HERMIT_LOG_FILE", group = HOST_OUTPUTS)]
    pub log_file: Option<PathBuf>,

    /// Stop the run (exit 123) once hermit's tracing output exceeds SIZE bytes.
    ///
    /// Counted: every byte hermit's tracing writes to stderr, to --log-file, or
    /// to the per-run logs of `run --verify` and `record --verify`, as one total
    /// for the whole invocation, measured before the HERMIT_LOG_MAX_BYTES file
    /// truncation.
    ///
    /// Not counted: stdout; the guest's own output; hermit messages that do
    /// not go through tracing, such as error reports, the `--verify`
    /// comparison and retention report, and everything `log-diff` prints.
    ///
    /// At the crossing hermit drops the write that crossed and every tracing
    /// write after it. It waits at most 50 ms for tracing writes already in
    /// progress to finish, then tries once, without waiting, to write "log
    /// output exceeded --max-log-bytes=SIZE" followed by "HERMIT_LOG_CAP
    /// class=log-cap" to stderr and to --log-file, and exits 123. When that
    /// message is written, no tracing output follows it; the guest's output
    /// and hermit's error report, which are not tracing output, can. The
    /// message is best effort: it is missing when, for example, stderr is a
    /// full pipe or has no reader, or a tracing write is still in progress
    /// after the 50 ms. A hermit process killed in the middle of a tracing
    /// write never finishes it, so if the cap is crossed later in that
    /// invocation, the message is missing. The exit status is then the only
    /// signal. Where the flag is accepted the guest dies with hermit, because
    /// it runs inside hermit's PID namespace, which dies with hermit.
    ///
    /// Refused with exit 122, before any guest starts, where the guest could
    /// outlive hermit: --no-namespace with every backend, --gdbserver runs
    /// included, and so the trials of `analyze` and `bisect` when their run
    /// arguments include --no-namespace.
    ///
    /// SIZE is a byte count with an optional K/M/G/T suffix in powers of 1024,
    /// e.g. 8G. Omit the flag for no cap.
    #[clap(long, value_name = "SIZE", value_parser = parse_max_log_bytes)]
    pub max_log_bytes: Option<u64>,

    /// Keep the newest SIZE bytes of hermit's log, at the --log level or INFO
    /// if that is quieter, in --log-ring-file, as a flight recorder.
    ///
    /// The file is a fixed-size ring mapped into hermit, so it holds the newest
    /// records however hermit ends, a crash or SIGKILL included, at a cost of one
    /// memory copy per record and no disk writes of its own beyond the page
    /// cache's. Other logging (--log-file, or stderr) is unchanged. Read the file
    /// with `hermit log-diff FILE`, or compare two with `hermit log-diff A B`.
    /// SIZE is a byte count with an optional K/M/G/T suffix in powers of 1024,
    /// at least 4K. The file is SIZE plus 64 bytes.
    #[clap(
        long,
        value_name = "SIZE",
        value_parser = parse_max_log_bytes,
        requires = "log_ring_file",
        group = HOST_OUTPUTS
    )]
    pub log_ring: Option<u64>,

    /// The --log-ring file. Like --log-file it is opened on the HOST, before the
    /// guest's container exists, and replaced if it exists.
    #[clap(long, value_name = "FILE", requires = "log_ring", group = HOST_OUTPUTS)]
    pub log_ring_file: Option<PathBuf>,

    /// The --log-ring file, opened in the host's filename namespace (see
    /// `log_file_handle`).
    #[clap(skip)]
    pub log_ring_handle: Option<Arc<File>>,

    /// Process-shared byte total for `--max-log-bytes`, created by
    /// [`GlobalOpts::prepare_log_budget`] before any container fork so the cap
    /// is one total for the invocation. See [`LogBudget`].
    #[clap(skip)]
    pub(crate) log_budget: Option<LogBudget>,

    /// The log file, already opened in the HOST's filename namespace.
    ///
    /// WHY THE FILE IS CARRIED INSTEAD OF RE-OPENED FROM THE PATH. Tracing has to be
    /// initialized INSIDE the container -- see `init_tracing`, whose reason is that
    /// the tracer may create a thread -- and the container mounts a fresh writable
    /// /tmp over its root (container.rs: "A fresh writable /tmp is mounted separately
    /// for ordinary scratch files"). So opening the path at that point resolves it in
    /// the GUEST namespace. For `--log-file /tmp/x.log` the create then SUCCEEDS, into
    /// the guest's tmpfs, and the file dies with the container: exit 0, no log, no
    /// warning. Measured 2026-08-20; one debugging session was lost to it.
    ///
    /// An open file descriptor is unaffected by a later mount-namespace change, so
    /// opening on the host and carrying the handle in is mechanically what a shell
    /// redirect does. Only the OPEN moves out of the container; tracing itself is
    /// still initialized inside, so the stated reason for that is untouched.
    ///
    /// `Arc` because `GlobalOpts` is `Clone` (verify clones it per run) and because
    /// each `init_tracing` needs its own owned `File`, produced with `try_clone`.
    #[clap(skip)]
    pub log_file_handle: Option<Arc<File>>,

    /// A tighter bound than HERMIT_LOG_MAX_BYTES on this run's log file, in
    /// bytes. `hermit analyze` sets it for its trials
    /// (`AnalyzeOpts::trial_log_limit`).
    #[clap(skip)]
    pub log_file_limit: Option<u64>,

    /// Select the process instrumentation backend. This is a global option and
    /// must come before the subcommand, e.g. `hermit --backend ptrace run ...`.
    #[clap(long, value_enum, value_name = "BACKEND")]
    pub backend: Option<Backend>,

    /// UNSAFE: start the guest even though hermit inherited a seccomp filter from whatever
    /// launched it, such as a container runtime's default profile. Without this option hermit
    /// refuses (exit 122) when /proc/self/status reports such a filter: the filter is an input
    /// hermit does not record, and it can make system calls fail in ways the guest observes, so
    /// the run may not reproduce where the filter differs. With it, hermit prints a warning and
    /// records the filter's mode and count in the INFO log. It may be given before or after the subcommand; a run config holds it as
    /// `global: {unsafe-ignore-host-seccomp: true}`.
    #[clap(long, global = true)]
    pub unsafe_ignore_host_seccomp: bool,
}

/// The clap group of every global option that names, or shapes, a file hermit
/// writes on the host: hermit opens these before any subcommand runs
/// (`open_log_file`). The group is the classification: a manifest and an
/// audited record leave its members out (`manifest::drop_outputs`), and
/// `hermit reproduce` refuses a record that holds one. A global option that
/// takes a path must be in it (`every_global_option_that_takes_a_path_is_a_host_output`).
pub(crate) const HOST_OUTPUTS: &str = "host-outputs";

/// Write `message` to the host log file `handle` as one controller record:
/// the shape of a DEBUG tracing event (wall-clock timestamp, level,
/// [`CONTROLLER_TARGET`]), written directly, not through a subscriber, so the
/// `--log` level does not filter it (`GlobalOpts::write_controller_diagnostic`
/// says why DEBUG). Also the destination of Hermit's notices when there is a
/// log file (`detcore::host_notice`, installed by
/// `GlobalOpts::install_notice_sink`).
///
/// The record is built whole and written with one `write_all`, because the
/// tracing subscriber writes the same open file through a dup. That removes
/// this record's own formatting splits, which is the common interleaving
/// case. It isn't a one-syscall guarantee: `write_all` loops after a partial
/// write, and a disk-full error can then leave a torn partial record in the
/// log while the fallback sends the whole notice to stderr with the reason.
pub(crate) fn write_controller_record(
    handle: &File,
    message: std::fmt::Arguments<'_>,
) -> Result<(), Error> {
    use tracing_subscriber::fmt::format::Writer;
    use tracing_subscriber::fmt::time::FormatTime;
    let mut timestamp = String::new();
    tracing_subscriber::fmt::time::SystemTime
        .format_time(&mut Writer::new(&mut timestamp))
        .map_err(|_| anyhow::anyhow!("cannot format the controller diagnostic time"))?;
    let record = format!("{timestamp} DEBUG {CONTROLLER_TARGET}: {message}\n");
    (&*handle)
        .write_all(record.as_bytes())
        .context("cannot write to the host log file")
}

/// Write one notice `line` to the host log file as a controller record. A
/// failed log write doesn't drop the notice: it goes to stderr instead, with
/// a line naming the failure, through the bounded diagnostic writer, so a
/// capped run's termination never waits on stderr's reader.
fn write_notice_record(handle: &File, line: &str) {
    if let Err(error) = write_controller_record(handle, format_args!("{line}")) {
        super::tracing::write_stderr_diagnostic(&format!(
            "{line}\nhermit: warning: the notice above went to stderr, not --log-file, \
             because the log write failed: {error:#}\n"
        ));
    }
}

/// The bound on one log file: HERMIT_LOG_MAX_BYTES (`env`), or `tighter`
/// where that is smaller. `env` 0 lifts both, as the variable documents.
fn tighter_log_limit(env: u64, tighter: Option<u64>) -> u64 {
    match (env, tighter) {
        (0, _) | (_, None) => env,
        (env, Some(tighter)) => env.min(tighter),
    }
}

impl GlobalOpts {
    /// The bound on this run's log file (0 for none): HERMIT_LOG_MAX_BYTES,
    /// within [`Self::log_file_limit`].
    fn file_log_limit(&self) -> Result<u64, String> {
        Ok(tighter_log_limit(log_max_bytes()?, self.log_file_limit))
    }

    /// Open `--log-file` in the HOST's filename namespace.
    ///
    /// Call this from `main`, before any container exists. That placement is the
    /// whole point: it is the moment a shell would perform `> file`.
    ///
    /// Reports the path on failure instead of proceeding. A run that was asked for a
    /// log and produces neither the log nor an error is indistinguishable from a run
    /// whose log was legitimately empty, and the person debugging cannot tell which.
    pub fn open_log_file(&mut self) -> Result<(), Error> {
        if let Some(path) = &self.log_file {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(path)
                .with_context(|| {
                    format!("cannot open --log-file {} for writing", path.display())
                })?;
            self.log_file_handle = Some(Arc::new(file));
        }
        if let Some(path) = &self.log_ring_file {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(path)
                .with_context(|| {
                    format!("cannot open --log-ring-file {} for writing", path.display())
                })?;
            self.log_ring_handle = Some(Arc::new(file));
        }
        Ok(())
    }

    /// Send this copy's tracing to `path`, an internal log Hermit chose
    /// itself, instead of wherever the user asked.
    ///
    /// The open `--log-file` handle goes with the old path. Tracing prefers
    /// the handle, because only it still names the host's file from inside
    /// the container, so a copy that kept it would go on writing to the
    /// user's file however the path was replaced. That is exactly what
    /// `record start --verify --log-file` did: both legs wrote to the user's
    /// file, the two temporary logs the comparison reads stayed empty, and
    /// the empty comparison read as a match over zero records. Hermit's
    /// notices still go to the user's file, through the sink `main`
    /// installed from that handle.
    pub(crate) fn redirect_log_to(&mut self, path: PathBuf) {
        self.log_file = Some(path);
        self.log_file_handle = None;
    }

    /// Send Hermit's notices to the host log file, when the run has one.
    /// Call from `main` right after `open_log_file` and before any container
    /// exists, so a forked child inherits the sink with the descriptor
    /// (`detcore::host_notice`). Without a log file nothing is installed, and
    /// each notice prints where it always has.
    pub(crate) fn install_notice_sink(&self) {
        if let Some(handle) = &self.log_file_handle {
            let handle = Arc::clone(handle);
            detcore::host_notice::set_sink(Box::new(move |line| {
                write_notice_record(&handle, line);
            }))
            .unwrap_or_else(|_| {
                panic!("a notice sink is already installed; main installs exactly one")
            });
        }
    }

    /// Create the shared `--max-log-bytes` counter. Call from `main` before any
    /// container exists, for the same fork reason as `open_log_file`.
    pub fn prepare_log_budget(&mut self) -> Result<(), Error> {
        if let (Some(limit), None) = (self.max_log_bytes, &self.log_budget) {
            self.log_budget = Some(
                LogBudget::new(limit).context("cannot map the shared --max-log-bytes counter")?,
            );
        }
        Ok(())
    }

    /// The budget public log sinks charge, or `None` when uncapped.
    ///
    /// A caller that never ran `prepare_log_budget` still gets the cap it asked
    /// for, counted per process rather than per invocation: silently dropping a
    /// requested bound is the failure mode this flag exists to remove.
    pub(crate) fn log_budget(&self) -> Option<LogBudget> {
        match (&self.log_budget, self.max_log_bytes) {
            (Some(budget), _) => Some(budget.clone()),
            (None, Some(limit)) => Some(
                LogBudget::new(limit)
                    .unwrap_or_else(|e| panic!("cannot map the --max-log-bytes counter: {e}")),
            ),
            (None, None) => None,
        }
    }

    /// Report controller context before tracing starts, using the selected host
    /// destination without reopening its path or creating a tracing thread.
    ///
    /// In `--log-file` the line is written in the shape of a DEBUG tracing
    /// event (wall-clock timestamp, level, target), because that file is a
    /// record stream: `hermit log-diff` splits it on timestamps and refuses any
    /// record without a level tag, so a bare line made every comparison of two
    /// such files stop at line 0
    /// (<https://github.com/rrnewton/hermit/issues/3410>).
    ///
    /// DEBUG, not INFO, on purpose. The INFO stream and the DETLOG/COMMIT
    /// subset are the guest and Detcore evidence that comparisons count toward
    /// "nonzero compared messages"; a harness line written into every log must
    /// not satisfy that, or two logs holding nothing but this line would be
    /// reported as a match. Plain stderr keeps the bare line.
    pub(crate) fn write_controller_diagnostic(
        &self,
        message: std::fmt::Arguments<'_>,
    ) -> Result<(), Error> {
        if let Some(handle) = &self.log_file_handle {
            write_controller_record(handle, message)?;
        } else if hermit::nonwaiting_write::diagnostics_must_not_wait() {
            // Under --max-log-bytes, termination must not depend on this
            // write: RetryingStderr below waits as long as a full stderr pipe
            // stays unread. One attempt that cannot block; the line is dropped
            // when stderr cannot take it at once.
            super::tracing::write_stderr_diagnostic(&format!("{message}\n"));
        } else {
            // A stopped stderr reader must not replace the command's primary
            // exit status. This shares the existing invocation-wide deadline
            // with later error reports and preserves the inherited fd flags.
            let _ = writeln!(detcore::util::RetryingStderr, "{message}");
        }
        Ok(())
    }

    /// Report, before tracing starts, something the user needs to know about
    /// this invocation: that the run drew an input from the host, or how a
    /// replay reruns its recording. It is a real tracing event on the
    /// controller target, at `level`, written where the run's own log goes
    /// and filtered by its `--log` level (see
    /// [`super::tracing::emit_before_tracing`]); at the default level a WARN
    /// shows.
    ///
    /// Comparisons do not exclude it. A run whose logs are compared passes
    /// every input explicitly (`--strict` refuses one that would not), so it
    /// never carries one of these events; one in a compared log is a defect.
    pub(crate) fn report_event(
        &self,
        level: ::tracing::Level,
        message: std::fmt::Arguments<'_>,
    ) -> Result<(), Error> {
        use super::tracing::EarlyLog;

        let log = match &self.log_file_handle {
            Some(handle) => {
                let file = handle
                    .try_clone()
                    .context("cannot duplicate the host log file descriptor")?;
                let limit = self.file_log_limit().map_err(Error::msg)?;
                EarlyLog::File(CappedWriter::file(file, limit, self.log_budget()))
            }
            None => EarlyLog::Stderr(self.log_budget()),
        };
        super::tracing::emit_before_tracing(self.log, log, || {
            if level == ::tracing::Level::WARN {
                ::tracing::warn!(target: CONTROLLER_TARGET, "{message}");
            } else {
                ::tracing::info!(target: CONTROLLER_TARGET, "{message}");
            }
        });
        Ok(())
    }

    /// Initalizes tracing. If using a container, this must be done *inside* of
    /// the container because the tracer may create a new thread.
    ///
    /// The file itself is NOT opened here when it came from `--log-file`; see
    /// `log_file_handle` for why opening at this point resolves the path in the
    /// guest namespace and silently loses it.
    #[must_use = "This function returns a guard that should not be immediately dropped"]
    pub fn init_tracing(&self) -> Option<TracingGuard> {
        self.init_tracing_for_backend(self.backend.unwrap_or_default())
    }

    /// Initialize tracing with the backend that will actually execute the guest.
    ///
    /// This can differ from the global `--backend` selection: e9patch is
    /// preprocessing that runs on the ptrace runtime. `run` passes its runtime
    /// backend here rather than the raw global value when deciding whether a
    /// Linux PID slot is needed.
    #[must_use = "This function returns a guard that should not be immediately dropped"]
    pub fn init_tracing_for_backend(&self, backend: Backend) -> Option<TracingGuard> {
        let guard = self.install_tracing_for_backend(backend);
        // A run admitted under --unsafe-ignore-host-seccomp says so in every
        // log it writes, the run-evidence log included, from its first record.
        if let Some(host) = crate::app::host_seccomp::unverified() {
            ::tracing::info!(
                target: "hermit::host_seccomp",
                "unverified host seccomp filter: {} (admitted by --unsafe-ignore-host-seccomp)",
                host.describe()
            );
        }
        guard
    }

    /// The file this copy's tracing goes to, when it has one.
    ///
    /// One resolution for every subscriber, the ring's file side included.
    /// The ring used to look only at the open `--log-file` handle, so a
    /// verification under `--log-ring` sent its legs' tracing to the ring
    /// and stderr while the logs the comparison reads stayed empty -- the
    /// same vacuous match `--log-file` produced, by the other door.
    fn log_file_writer(
        &self,
        limit: impl FnOnce() -> u64,
    ) -> Option<CappedWriter<BoundedWriter<File>>> {
        let file = if let Some(handle) = &self.log_file_handle {
            // Each subscriber needs an owned File; `try_clone` dups the
            // descriptor, so every run writes through the same host-side
            // open file.
            handle
                .try_clone()
                .expect("cannot duplicate the host log file descriptor")
        } else {
            // An internal caller set the path directly rather than going
            // through `open_log_file` -- verify's double-run setup and
            // `record --verify-run`, which create their own files and are
            // measured NOT to hit the namespace problem.
            File::create(self.log_file.as_ref()?).expect("Failed to open log file")
        };
        // Bounded so a run that makes no progress cannot fill the disk: a
        // livelocked guest logged 928.8 GiB over 11.7 hours before this.
        // The bound is on the LOG only; the run is unaffected.
        Some(CappedWriter::file(file, limit(), self.log_budget()))
    }

    fn install_tracing_for_backend(&self, backend: Backend) -> Option<TracingGuard> {
        if let (Some(ring_file), Some(capacity)) = (&self.log_ring_handle, self.log_ring) {
            let ring = super::log_ring::LogRing::create(ring_file, capacity)
                .unwrap_or_else(|e| panic!("cannot map the --log-ring file: {e}"));
            return Some(super::tracing::init_ring_tracing(
                self.log,
                super::log_ring::RingWriter::new(ring),
                // A malformed bound is fatal rather than silently defaulted,
                // so a typo in the value meant to DISABLE the bound cannot
                // quietly re-enable it.
                self.log_file_writer(|| log_max_bytes().unwrap_or_else(|e| panic!("{e}"))),
                self.log_budget(),
                backend,
            ));
        }
        if let Some(file_writer) =
            self.log_file_writer(|| self.file_log_limit().unwrap_or_else(|e| panic!("{e}")))
        {
            Some(init_sync_file_tracing(self.log, file_writer, backend))
        } else {
            init_stderr_tracing(self.log, backend, self.log_budget());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    /// A notice is never dropped silently, and a run without a log file
    /// prints the bare line it always has.
    ///
    /// Each case runs in a child process of this test binary, because the
    /// production path writes this process's real stderr through the bounded
    /// diagnostic writer (`super::tracing::write_stderr_diagnostic`). A
    /// closure standing in for stderr would test the message while exempting
    /// exactly the writer that matters.
    ///
    /// - A good log file takes one controller record, and stderr stays empty.
    /// - A real log file opened read-only fails with EBADF, so stderr gets the
    ///   notice plus a line naming the failure, byte for byte.
    /// - The same failure with stderr a full blocking pipe nobody reads, under
    ///   the log cap's no-wait rule, returns at once instead of holding the
    ///   run's termination on that reader.
    /// - Without a sink, the CPU notice is the exact bare line on stderr.
    #[test]
    fn a_failed_log_write_sends_the_notice_to_stderr_and_says_so() {
        const MODE: &str = "HERMIT_NOTICE_SINK_TEST_CHILD";
        const LOG: &str = "HERMIT_NOTICE_SINK_TEST_LOG";
        const NOTICE: &str = "hermit: warning: cpu-shared: a test notice";
        if let Ok(mode) = std::env::var(MODE) {
            let path = std::env::var(LOG).expect("the child log path");
            match mode.as_str() {
                "good" => {
                    let log = std::fs::File::create(&path).expect("create the log");
                    super::write_notice_record(&log, NOTICE);
                }
                "failed" | "capped-full-pipe" => {
                    if mode == "capped-full-pipe" {
                        hermit::nonwaiting_write::forbid_waiting_diagnostics();
                    }
                    let log = std::fs::File::open(&path).expect("open the log read-only");
                    super::write_notice_record(&log, NOTICE);
                }
                "no-log" => super::super::pinned_cpu::write_notice(NOTICE),
                other => panic!("unknown child mode {other}"),
            }
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log");
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let name = format!("{module}::a_failed_log_write_sends_the_notice_to_stderr_and_says_so");
        let child = |mode: &str| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .env(MODE, mode)
                .env(LOG, &path)
                .stdout(std::process::Stdio::piped());
            command
        };
        let run = |mode: &str| {
            let output = child(mode)
                .stderr(std::process::Stdio::piped())
                .output()
                .expect("start the child");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{mode} child didn't run the test: {output:?}"
            );
            String::from_utf8(output.stderr).expect("utf-8 stderr")
        };

        assert_eq!(run("good"), "");
        let logged = std::fs::read_to_string(&path).expect("read the log");
        assert_eq!(logged.lines().count(), 1, "{logged:?}");
        assert!(
            logged
                .trim_end()
                .ends_with(&format!(" DEBUG hermit::controller: {NOTICE}")),
            "{logged:?}"
        );

        assert_eq!(
            run("failed"),
            format!(
                "{NOTICE}\nhermit: warning: the notice above went to stderr, not --log-file, \
                 because the log write failed: cannot write to the host log file: \
                 Bad file descriptor (os error 9)\n"
            )
        );
        // The exact assertion the moved test lost: without a log file, the
        // CPU notice is one bare line and nothing else.
        assert_eq!(run("no-log"), format!("{NOTICE}\n"));

        // A full blocking pipe whose reader never reads. A waiting stderr
        // write would hold this child forever; the bounded writer drops the
        // line under the cap and returns.
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        for chunk in [&[b'x'; 4096][..], &[b'x'; 1][..]] {
            while unsafe { libc::write(fds[1], chunk.as_ptr().cast(), chunk.len()) } > 0 {}
        }
        assert_eq!(unsafe { libc::fcntl(fds[1], libc::F_SETFL, 0) }, 0);
        let mut spawned = child("capped-full-pipe")
            // SAFETY: fds[1] is this test's pipe write end, owned below.
            .stderr(unsafe { std::fs::File::from_raw_fd(fds[1]) })
            .spawn()
            .expect("start the capped child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let status = loop {
            if let Some(status) = spawned.try_wait().expect("poll the capped child") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = spawned.kill();
                let _ = spawned.wait();
                panic!("the capped fallback waited on a full stderr pipe for 20 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        unsafe { libc::close(fds[0]) };
        assert!(status.success(), "capped child: {status:?}");
    }

    /// Every global option whose value is a path is a host output, marked in
    /// its own clap definition: hermit opens these before any subcommand runs
    /// (`open_log_file`), so a run config or an audited record that names one
    /// makes hermit write there. A new path option fails this test until it
    /// is classified where it is declared.
    #[test]
    fn every_global_option_that_takes_a_path_is_a_host_output() {
        use clap::CommandFactory;
        let hermit = super::super::Args::command();
        let outputs = super::super::manifest::global_outputs();
        for arg in hermit.get_arguments() {
            let Some(long) = arg.get_long() else {
                continue;
            };
            let takes_path = arg.get_value_parser().type_id()
                == std::any::TypeId::of::<std::path::PathBuf>()
                || matches!(
                    arg.get_value_hint(),
                    clap::ValueHint::AnyPath
                        | clap::ValueHint::FilePath
                        | clap::ValueHint::DirPath
                        | clap::ValueHint::ExecutablePath
                )
                || arg.get_value_names().into_iter().flatten().any(|name| {
                    ["FILE", "DIR", "PATH"]
                        .iter()
                        .any(|word| name.as_str().contains(word))
                });
            if takes_path {
                assert!(
                    outputs.iter().any(|output| output == long),
                    "--{long} takes a host path and is not classified: if hermit writes \
                     it, give it `group = HOST_OUTPUTS`"
                );
            }
        }
        assert_eq!(outputs, ["log-file", "log-ring", "log-ring-file"]);
    }

    use std::io::Write;

    use super::*;

    fn log_options(path: PathBuf) -> GlobalOpts {
        GlobalOpts {
            log: None,
            log_file: Some(path),
            max_log_bytes: None,
            log_budget: None,
            log_file_handle: None,
            log_file_limit: None,
            log_ring: None,
            log_ring_file: None,
            log_ring_handle: None,
            unsafe_ignore_host_seccomp: false,
            backend: None,
        }
    }

    /// A run's own log bound narrows HERMIT_LOG_MAX_BYTES and never widens
    /// it; HERMIT_LOG_MAX_BYTES=0 lifts it too, as it lifts every bound.
    #[test]
    fn a_runs_log_bound_only_tightens_the_environment_bound() {
        assert_eq!(tighter_log_limit(1 << 30, None), 1 << 30);
        assert_eq!(tighter_log_limit(1 << 30, Some(64 << 20)), 64 << 20);
        assert_eq!(tighter_log_limit(1 << 20, Some(64 << 20)), 1 << 20);
        assert_eq!(tighter_log_limit(0, Some(64 << 20)), 0);
        assert_eq!(tighter_log_limit(0, None), 0);
    }

    /// Redirecting a copy to an internal log must take its tracing there,
    /// even when the user named a `--log-file` whose handle is already open.
    /// Keeping the handle is what made `record start --verify --log-file`
    /// compare two empty temporary logs.
    #[test]
    fn a_redirected_log_wins_over_the_open_user_log_file() {
        let directory = tempfile::tempdir().unwrap();
        let user = directory.path().join("user.log");
        let internal = directory.path().join("internal.log");
        let mut options = log_options(user.clone());
        options.open_log_file().unwrap();

        // The control: before the redirect, tracing goes to the user's file.
        let mut writer = options.log_file_writer(|| 0).unwrap();
        writer.write_all(b"before\n").unwrap();
        drop(writer);

        let mut copy = options.clone();
        copy.redirect_log_to(internal.clone());
        let mut writer = copy.log_file_writer(|| 0).unwrap();
        writer.write_all(b"after\n").unwrap();
        drop(writer);

        assert_eq!(std::fs::read_to_string(&user).unwrap(), "before\n");
        assert_eq!(std::fs::read_to_string(&internal).unwrap(), "after\n");
        assert!(
            options.log_file_handle.is_some(),
            "the original keeps the user's file; only the copy was redirected"
        );
    }

    /// A reported event is a real tracing record in the run's log file, at
    /// its level and on the controller target, and the run's `--log` level
    /// filters it like any other.
    #[test]
    fn a_reported_event_is_a_tracing_record_in_the_log_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run.log");
        let mut options = log_options(path.clone());
        options.open_log_file().unwrap();
        options
            .report_event(::tracing::Level::WARN, format_args!("drew a setting"))
            .unwrap();
        options
            .report_event(::tracing::Level::INFO, format_args!("below the default"))
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let (timestamp, rest) = written.split_once("  WARN ").unwrap();
        assert!(
            regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z$")
                .unwrap()
                .is_match(timestamp),
            "{written:?}"
        );
        assert_eq!(rest, "hermit::controller: drew a setting\n");

        let path = directory.path().join("quiet.log");
        let mut options = log_options(path.clone());
        options.log = Some(LevelFilter::ERROR);
        options.open_log_file().unwrap();
        options
            .report_event(::tracing::Level::WARN, format_args!("filtered"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    /// Names the log file `a_log_file_is_written_synchronously` gives the copy
    /// of this test binary it starts.
    const SYNCHRONOUS_LOG_CHILD_ENV: &str = "HERMIT_TEST_SYNCHRONOUS_LOG_FILE";

    /// A `--log-file` log is synchronous: each line is in the file when the
    /// call that logged it returns, and no queue can drop one. The
    /// non-blocking queue it used before dropped lines once 128,000 were
    /// waiting, which on a loaded host made run-to-run log comparisons report
    /// divergences that were only missing lines
    /// (https://github.com/rrnewton/hermit/issues/4427). The logger is global
    /// and the log size bound reads the environment, so the check runs in a
    /// fresh copy of this test binary
    /// (`a_log_file_is_written_synchronously_in_its_own_process`), bounded by
    /// `timeout`.
    #[test]
    fn a_log_file_is_written_synchronously() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run.log");
        let output = std::process::Command::new("timeout")
            .args(["--kill-after=5s", "60s"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::global_opts::tests::a_log_file_is_written_synchronously_in_its_own_process",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SYNCHRONOUS_LOG_CHILD_ENV, &path)
            .env_remove(crate::app::tracing::LOG_MAX_BYTES_ENV)
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        let rendered = format!(
            "status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{rendered}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the check did not run:\n{rendered}"
        );
    }

    /// The body of `a_log_file_is_written_synchronously`, which runs it alone
    /// in its own process; run directly, it does nothing.
    #[test]
    #[ignore = "run by a_log_file_is_written_synchronously in its own process"]
    fn a_log_file_is_written_synchronously_in_its_own_process() {
        let Some(path) = std::env::var_os(SYNCHRONOUS_LOG_CHILD_ENV) else {
            return;
        };
        let path = PathBuf::from(path);
        let mut options = log_options(path.clone());
        options.log = Some(::tracing::metadata::LevelFilter::INFO);
        options.open_log_file().unwrap();
        let guard = options
            .init_tracing_for_backend(Backend::Ptrace)
            .expect("a log file installs a guard");
        assert!(
            guard.is_synchronous(),
            "the log file's guard keeps a writer thread"
        );
        ::tracing::info!("the line under test");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("the line under test"),
            "the line was not in the file when info! returned:\n{written}"
        );
    }

    #[test]
    fn host_log_open_refuses_a_symlink_without_changing_its_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.log");
        let link = directory.path().join("requested.log");
        std::fs::write(&target, b"do not truncate").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut options = log_options(link);

        let error = options
            .open_log_file()
            .expect_err("--log-file must never follow a symlink");
        assert!(error.to_string().contains("cannot open --log-file"));
        assert_eq!(std::fs::read(target).unwrap(), b"do not truncate");
    }

    #[test]
    fn host_log_open_creates_a_regular_file_and_keeps_the_opened_object() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requested.log");
        let opened_path = directory.path().join("opened.log");
        let mut options = log_options(path.clone());

        options.open_log_file().unwrap();
        assert!(std::fs::metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        let cloned_options = options.clone();
        drop(options);
        std::fs::rename(&path, &opened_path).unwrap();
        std::fs::write(&path, b"replacement must not change").unwrap();
        cloned_options
            .write_controller_diagnostic(format_args!("controller context"))
            .unwrap();
        let mut held = cloned_options
            .log_file_handle
            .as_ref()
            .unwrap()
            .try_clone()
            .unwrap();
        drop(cloned_options);
        held.write_all(b"written through the held descriptor")
            .unwrap();

        let written = String::from_utf8(std::fs::read(opened_path).unwrap()).unwrap();
        let (timestamp, rest) = written.split_once(" DEBUG ").unwrap();
        assert!(
            regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z$")
                .unwrap()
                .is_match(timestamp),
            "{written:?}"
        );
        assert_eq!(
            rest,
            "hermit::controller: controller context\nwritten through the held descriptor"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"replacement must not change"
        );

        // An explicit log destination that cannot accept the report must refuse,
        // rather than silently falling back to the compared guest stderr.
        let mut read_only_options = log_options(path.clone());
        read_only_options.log_file_handle = Some(Arc::new(File::open(&path).unwrap()));
        let error = read_only_options
            .write_controller_diagnostic(format_args!("must not disappear"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot write to the host log file")
        );
        assert_eq!(std::fs::read(path).unwrap(), b"replacement must not change");
    }

    #[test]
    fn host_log_open_truncates_an_existing_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing.log");
        std::fs::write(&path, b"old log contents that must be truncated").unwrap();
        let mut options = log_options(path.clone());

        options.open_log_file().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        let mut held = options
            .log_file_handle
            .as_ref()
            .unwrap()
            .try_clone()
            .unwrap();
        held.write_all(b"new log").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new log");
    }
}
