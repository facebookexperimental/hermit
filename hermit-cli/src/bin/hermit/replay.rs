/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use clap::Parser;
use hermit::Context;
use hermit::Error;
use hermit::HermitData;
use hermit::Id;
use hermit::Shebang;
use reverie::process::ExitStatus;

use super::container::deterministic_container;
use super::gdb_client::CLIENT_EXITED_BEFORE_CONNECTING;
use super::gdb_client::GdbClientWatch;
use super::global_opts::GlobalOpts;
use super::run::NetworkingMode;

/// Command-line options for the "replay" subcommand.
#[derive(Debug, Parser, Clone)]
pub struct ReplayOpts {
    /// The recording to replay, by default `last`: the newest one `hermit
    /// record` or `hermit run --record-networking` made, as a bare `rr
    /// replay` replays the newest rr recording. It may be `last`, `last-run`
    /// (the newest of any kind, including the manifest a plain `hermit run`
    /// leaves when it draws an input from the host), a recording ID or a unique prefix
    /// of at least 6 hex digits, or the path of a manifest.json or of its
    /// directory; `hermit list` lists them. A syscall recording (`hermit
    /// record`) replays under gdb, or to the end with `--autopilot`. Any
    /// other recording replays by rerunning its program from its manifest,
    /// as `hermit run --from RECORDING` does, to the end: a network
    /// recording offline from its trace, a run that drew an input from the
    /// host with the values it drew. To serve such a rerun to gdb, run
    /// `hermit run --from RECORDING --gdbserver`.
    #[clap(value_name = "RECORDING")]
    recording: Option<OsString>,

    /// The global options this invocation gave, which a rerun passes on.
    #[clap(skip)]
    global_argv: Vec<OsString>,

    /// Directory where recorded syscall data is stored.
    #[clap(long, value_name = "DIR", env = "HERMIT_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// The loopback TCP port the replay's gdbserver serves on, bound in the
    /// host's network namespace so the replay keeps the network its recording
    /// used; 0 lets the system pick a free one.
    #[clap(long, default_value = "1234")]
    // FIXME: This shouldn't exist. It'd be better to use a Unix domain socket.
    gdbserver_port: u16,

    /// Re-apply regular-file writes and recorded opens in the replay
    /// root, producing the guest's output files there. By default a
    /// replay answers them from the recording and writes no output
    /// files, as rr replay does; captured stdout and stderr are
    /// emitted either way. Either way, inputs a replay needs (the
    /// guest executable and its dependencies, the working directory)
    /// and replay-root namespace state later live calls observe
    /// (mkdir/rename/symlink results, confined creates, materialized
    /// directories, relative removals) may still be created in the
    /// disposable replay root.
    #[clap(long)]
    write_output_files: bool,

    /// Replay to the end without an attached debugger.
    #[clap(long, short)]
    autopilot: bool,

    /// Serve the replay through the gdb remote protocol without launching gdb.
    #[clap(long, conflicts_with = "autopilot")]
    serve_only: bool,

    /// Additional gdb command passed by `-ex`
    #[clap(long, value_delimiter = ';', conflicts_with = "serve_only")]
    gdbex: Vec<String>,

    /// Serve the replay to one Debug Adapter Protocol client, such as an
    /// editor, on the TCP address [HOST:]PORT (HOST defaults to 127.0.0.1).
    /// This runs `hermit-dap --replay` from beside this executable, which
    /// supports stepBack and reverseContinue. See DEBUGGING.md.
    #[clap(
        long,
        value_name = "[HOST:]PORT",
        conflicts_with_all = ["autopilot", "serve_only", "gdbex"]
    )]
    dap_listen: Option<String>,

    /// `--pinned-cpu-dir` and `--pinned-cpu-notice`, as for `hermit run`. A
    /// replay is pinned to one CPU under the default policy,
    /// `--pinned-cpu=share`; a rerun passes both flags on to `hermit run`.
    #[clap(flatten)]
    pinned_cpu_placement: super::pinned_cpu::PinnedCpuPlacementArgs,
}

impl ReplayOpts {
    pub fn main(&self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        use crate::app::manifest::Kind;
        use crate::app::manifest::Target;

        if self.dap_listen.is_some() {
            // Before resolving the recording, so a missing adapter is named
            // first, whatever the recording turns out to be.
            super::dap_adapter::hermit_dap_beside_hermit()?;
        }
        // Before either container is built: this subcommand's own flags under
        // the default policy.
        super::pinned_cpu::set_settings(
            self.pinned_cpu_placement
                .settings(super::pinned_cpu::PinnedCpuPolicy::Share, None),
        );
        let store = HermitData::from(self.data_dir.as_ref());
        let spec = self
            .recording
            .clone()
            .unwrap_or_else(|| hermit::LAST.into());
        // Every kind of recording has one name and one verb
        // (https://github.com/rrnewton/hermit/issues/4271): a syscall
        // recording replays here; any other reruns from its manifest.
        let (hermit, id) = match crate::app::manifest::resolve(store.data_dir(), &spec)? {
            Target::Recording { data_dir, id } => (HermitData::with_dir(data_dir), id),
            Target::Manifest(path) => {
                let manifest = crate::app::manifest::read(&path)?;
                // Check the saved profile before dispatching any manifest
                // kind: network/history reruns otherwise bypass the syscall
                // metadata check below and use this host's unbound CPUID.
                let profile = manifest
                    .inputs
                    .run
                    .get("cpu-profile")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                hermit::cpu_profile_admission::check_record_or_replay(profile).map_err(
                    |refusal| {
                        Error::new(super::container::PolicyRefusal).context(refusal.to_string())
                    },
                )?;
                if manifest.kind != Kind::FullSyscall {
                    return Err(self.rerun(global, &path, &manifest, store.data_dir()));
                }
                // The directory named, as the replayer finds it: its parent
                // and its name.
                let directory = std::path::absolute(crate::app::manifest::directory_of(&path))?;
                let (data_dir, id) =
                    crate::app::manifest::recording_location(&directory, Some(&manifest.id))?;
                (HermitData::with_dir(data_dir), id)
            }
        };
        let metadata = hermit.recording_metadata(id)?;
        // A tape recording replays in the controlled mode; its choice
        // session leaves a fault of Hermit's own here, as for `hermit run`.
        if metadata.schedule.has_choice_tape() {
            super::choice_internal_note::arm()?;
        }
        hermit::cpu_profile_admission::check_record_or_replay(metadata.cpu_profile).map_err(
            |refusal| Error::new(super::container::PolicyRefusal).context(refusal.to_string()),
        )?;
        if let Some(address) = &self.dap_listen {
            return Err(self.exec_dap_adapter(&hermit, id, address));
        }
        if metadata.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V3 {
            // A v3 recording replays only on a qualifying host; qualify before
            // the container, as `record start` does. The replayer compares the
            // host facts (https://github.com/rrnewton/hermit/issues/4243).
            let policy = |refusal: hermit::cpu_profile_admission::CpuProfileRefusal| {
                Error::new(super::container::PolicyRefusal).context(refusal.to_string())
            };
            hermit::cpu_profile_admission::precheck_replay(
                metadata.cpu_profile,
                metadata.cpu_profile_host.as_ref(),
                metadata.cpu_table_digest.as_deref(),
            )
            .map_err(policy)?;
            let gdb_served = !self.autopilot;
            let request = hermit::cpu_profile_admission::record_or_replay_request(gdb_served);
            hermit::cpu_profile_admission::admit(&request).map_err(|refusal| {
                Error::new(super::container::PolicyRefusal)
                    .context(format!("--cpu-profile x86-64-v3 refused: {refusal}"))
            })?;
        }
        let network = replay_network(metadata.local_networking);
        // Bound here, in the host's network namespace, before the container
        // exists, so the gdb client reaches it whatever network the replay
        // has (`hermit::gdbserver`).
        let gdbserver_port = (!self.autopilot)
            .then(|| {
                hermit::gdbserver::GdbPort::bind(self.gdbserver_port).with_context(|| {
                    format!(
                        "Hermit cannot serve gdb on 127.0.0.1:{}: pass another \
                         --gdbserver-port, or --gdbserver-port=0 to let the system pick one",
                        self.gdbserver_port
                    )
                })
            })
            .transpose()?;
        // The port gdb attaches to, the one the system picked for 0.
        let port = gdbserver_port
            .as_ref()
            .map_or(self.gdbserver_port, |bound| bound.port());
        // hermit-dap's managed replay names a socket here when it starts this
        // replay on a port the system picks, and learns the port from this
        // report, sent only once the bind above has succeeded.
        if self.serve_only
            && gdbserver_port.is_some()
            && let Some(owner) = std::env::var_os(super::dap_adapter::REPLAY_REPORT_ENV)
        {
            super::dap_adapter::report_gdbserver_port(
                super::dap_adapter::REPLAY_REPORT_ENV,
                &owner,
                port,
            )?;
        }
        // The executable gdb reads the symbols from.
        let exe = hermit.data_dir().join(format!("{}/exe", id));
        let real_exe = Shebang::new(&exe).map_or(exe, |s| s.interpreter().into());
        if self.serve_only {
            eprintln!(
                "hermit replay: serving recording {id} to one gdb client on 127.0.0.1:{port}; \
                 attach with: gdb -ex 'target remote 127.0.0.1:{port}' {}",
                real_exe.display()
            );
        }
        if self.autopilot || self.serve_only {
            let (mut container, identity) = deterministic_container()?;
            network.configure(&mut container, false);
            let options = self.clone();
            let global = global.clone();
            let resources = format!("replay {} and identity mounts", hermit.data_dir().display());
            super::owned_container::run(
                &mut container,
                (identity, hermit, gdbserver_port),
                resources,
                true,
                "with_container",
                None,
                move |(_, hermit, gdbserver_port)| {
                    if let Some(port) = gdbserver_port.take() {
                        port.serve_next_gdbserver();
                    }
                    options.container_main(&global, options.autopilot, hermit, id)
                },
            )
            .map(|(value, _guards)| value)
        } else {
            // Run the gdb client outside of the PID namespace. This cannot be done
            // inside of the PID namespace because it would perturb the
            // deterministic PID allocation that is needed for the replay.
            let mut gdb_command = std::process::Command::new("gdb");
            gdb_command
                .arg(real_exe)
                .arg("-quiet")
                .arg("-iex")
                // don't prompt (dialog) when breakpoint symbol doesn't exist.
                .arg("set breakpoint pending on")
                .arg("-ex")
                .arg(format!("target remote :{port}"));
            for ex in &self.gdbex {
                gdb_command.arg("-ex").arg(ex);
            }

            // TODO: For replay, we ought to construct the container from
            // `metadata.json`. That logic belongs in `hermit::replay`, but we have
            // to initialize logging inside the container because it may spawn a
            // thread. If we can guarantee that tracing won't spawn a thread, then
            // that restriction be lifted.
            // Same unbounded accept as the record path: the client is spawned
            // before the container that binds the port, so a client that dies
            // early leaves the gdbserver waiting for a peer that cannot arrive.
            // ⚠️ CORRECTION TO WHAT LANDED HERE. This comment used to claim this
            // file's `wait()` "WAS reached on every path ... so it never leaked a
            // zombie", and that only the record path leaked. That is wrong:
            // `deterministic_container()?` on the next line precedes the wait, so
            // an error building the container skipped it here too. BOTH files
            // leaked, and the merged description of hermit#2654 says otherwise.
            // Recorded rather than quietly deleted, because the claim is in a
            // landed commit message where it cannot be edited.
            let gdb_watch = GdbClientWatch::spawn(gdb_command, port)?;
            let (mut container, identity) = deterministic_container()?;
            network.configure(&mut container, false);
            let guards = Rc::new(RefCell::new((identity, hermit, gdb_watch, gdbserver_port)));
            let resources = format!(
                "replay {}, identity mounts and GDB watcher",
                guards.borrow().1.data_dir().display()
            );
            let options = self.clone();
            let global = global.clone();
            let result = super::owned_container::run(
                &mut container,
                Rc::clone(&guards),
                resources,
                true,
                "with_container",
                None,
                move |guards| {
                    if let Some(port) = guards.borrow_mut().3.take() {
                        port.serve_next_gdbserver();
                    }
                    options.container_main(&global, options.autopilot, &guards.borrow().1, id)
                },
            );
            // On unresolved cleanup the factory retains the SAME guard scope.
            // Do not signal watcher completion while its container still owns it.
            if result.as_ref().is_err_and(|e| {
                e.downcast_ref::<super::owned_container::ParentCleanupUnconfirmed>()
                    .is_some()
            }) {
                return result.map(|(status, _)| status);
            }
            let finished = guards.borrow_mut().2.finish();
            match (result, finished) {
                (Ok((status, _)), Ok(_)) => Ok(status),
                (Ok(_), Err(watcher)) => Err(watcher),
                (Err(primary), Err(watcher)) => {
                    Err(primary.context(format!("GDB watcher also failed: {watcher:#}")))
                }
                (Err(primary), Ok(true)) => Err(primary.context(CLIENT_EXITED_BEFORE_CONNECTING)),
                (Err(primary), Ok(false)) => Err(primary),
            }
        }
    }

    /// Sets the global options this invocation gave, which a rerun passes on.
    pub(crate) fn set_global_argv(&mut self, global_argv: Vec<OsString>) {
        self.global_argv = global_argv;
    }

    /// Replaces this process with `hermit [GLOBAL] run --from MANIFEST`, the
    /// replay of a recording that is not a syscall recording, run in the
    /// data directory it came from. Returns only the error that kept it
    /// from doing so.
    fn rerun(
        &self,
        global: &GlobalOpts,
        path: &Path,
        manifest: &crate::app::manifest::Manifest,
        data_dir: &Path,
    ) -> Error {
        use std::os::unix::process::CommandExt;

        let id = &manifest.id;
        let kind = manifest.kind.name();
        if let Some(address) = &self.dap_listen {
            return anyhow::anyhow!(
                "recording {id} is of kind {kind}, which replays by rerunning its program \
                 rather than under gdb, so it has no reverse execution; serve the rerun to a \
                 DAP client with: hermit run --from {} --dap-listen={address}",
                path.display()
            );
        }
        if self.serve_only || !self.gdbex.is_empty() {
            return anyhow::anyhow!(
                "recording {id} is of kind {kind}, which replays by rerunning its program \
                 rather than under gdb; serve the rerun to gdb with: hermit run --from {} \
                 --gdbserver",
                path.display()
            );
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => return Error::from(error).context("Failed to locate hermit"),
        };
        // A WARN: the program runs again from its saved inputs, which is not a
        // replay of its system calls. On stderr even under `--log-file`: the
        // rerun opens that log afresh and would erase it.
        super::tracing::emit_before_tracing(
            global.log,
            super::tracing::EarlyLog::Stderr(global.log_budget()),
            || {
                ::tracing::warn!(
                    target: super::global_opts::CONTROLLER_TARGET,
                    "recording {id} ({kind}) replays by rerunning its program: hermit run --from {}",
                    super::run::home_relative(path)
                )
            },
        );
        let error = std::process::Command::new(&exe)
            .args(&self.global_argv)
            .arg("run")
            .args(self.pinned_cpu_placement.to_args())
            .arg("--from")
            .arg(path)
            .env("HERMIT_DATA_DIR", data_dir)
            .exec();
        Error::from(error).context(format!("Failed to execute {}", exe.display()))
    }

    /// Replaces this process with `hermit-dap --listen ADDRESS --replay ID`,
    /// after telling the user what a DAP client's attach request must name.
    /// Returns only the error that kept it from doing so.
    fn exec_dap_adapter(&self, hermit: &HermitData, id: Id, address: &str) -> Error {
        use std::os::unix::process::CommandExt;

        let adapter = match super::dap_adapter::hermit_dap_beside_hermit() {
            Ok(adapter) => adapter,
            Err(error) => return error,
        };
        let exe = hermit.data_dir().join(format!("{}/exe", id));
        let program = Shebang::new(&exe).map_or(exe, |s| s.interpreter().into());
        let hint = if self.gdbserver_port == 0 {
            // No replay exists yet, so neither does its port: hermit-dap's
            // replay extension names the target once the first replay has
            // reported the port the system picked.
            format!(
                "its attach request needs \"program\": {:?}; hermit-dap names its \"target\" once \
                 the replay reports the port the system picked",
                program.display().to_string()
            )
        } else {
            super::dap_adapter::attach_hint(&program, self.gdbserver_port)
        };
        eprintln!(
            "hermit replay: starting hermit-dap to serve recording {id} to one DAP client; {hint}"
        );
        let error = self
            .dap_adapter_command(&adapter, hermit.data_dir(), &id.to_string(), address)
            .exec();
        Error::from(error).context(format!("Failed to execute {}", adapter.display()))
    }

    /// `hermit-dap --listen ADDRESS --replay ID`. hermit-dap starts its own
    /// `hermit replay --serve-only`, which is not given this replay's flags,
    /// so `--pinned-cpu-dir` and `--pinned-cpu-notice` reach it as their
    /// environment fallbacks. The output policy has no environment
    /// fallback, so it is passed as hermit-dap's own flag, which its
    /// replay command forwards to `hermit replay`.
    fn dap_adapter_command(
        &self,
        adapter: &Path,
        data_dir: &Path,
        id: &str,
        address: &str,
    ) -> std::process::Command {
        let mut command = std::process::Command::new(adapter);
        command
            .arg("--listen")
            .arg(address)
            .arg("--replay")
            .arg(id)
            .arg("--data-dir")
            .arg(data_dir)
            .arg("--gdbserver-port")
            .arg(self.gdbserver_port.to_string())
            .envs(self.pinned_cpu_placement.to_env());
        if self.write_output_files {
            command.arg("--write-output-files");
        }
        command
    }

    fn container_main(
        &self,
        global: &GlobalOpts,
        autopilot: bool,
        hermit: &HermitData,
        id: Id,
    ) -> Result<ExitStatus, Error> {
        let _guard = global.init_tracing();

        // A recording of a deadlocked guest replays to the same deadlock,
        // which returns `hermit::SchedulerEndedRun`: the deadlock under
        // Hermit's model the recording ended on.
        if autopilot {
            hermit.replay_with_output_files(id, self.write_output_files)
        } else {
            hermit.replay_with_gdbserver_and_output_files(
                id,
                self.gdbserver_port,
                self.write_output_files,
            )
        }
    }
}

/// The network a replay runs in. Syscalls the replayer does not serve from
/// the recording are executed for real, so a replay uses the network the
/// recording used, served to gdb or not: its gdbserver's port is bound in the
/// host's network namespace either way. Recordings that predate the stored
/// choice ran on the host network.
fn replay_network(recorded_local: Option<bool>) -> NetworkingMode {
    if recorded_local == Some(true) {
        NetworkingMode::Local
    } else {
        NetworkingMode::Host
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_uses_the_recorded_network() {
        assert_eq!(replay_network(Some(true)), NetworkingMode::Local);
        assert_eq!(replay_network(Some(false)), NetworkingMode::Host);
        assert_eq!(replay_network(None), NetworkingMode::Host);
    }

    /// `replay --dap-listen` hands the replay to hermit-dap, whose own
    /// `hermit replay` must still see the placement flags: they go on as the
    /// environment variables it falls back to, and nothing else is added.
    #[test]
    fn a_dap_replay_passes_the_placement_flags_on() {
        let env_of = |argv: &[&str]| {
            let options = ReplayOpts::parse_from(argv);
            let command = options.dap_adapter_command(
                Path::new("/bin/hermit-dap"),
                Path::new("/data"),
                "0123456789ab",
                "127.0.0.1:4711",
            );
            command
                .get_envs()
                .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            env_of(&[
                "replay",
                "--dap-listen=127.0.0.1:4711",
                "--pinned-cpu-dir=/srv/locks",
                "--pinned-cpu-notice=off",
            ]),
            [
                (
                    OsString::from(super::super::pinned_cpu::LOCK_DIR_ENV),
                    Some(OsString::from("/srv/locks"))
                ),
                (
                    OsString::from(super::super::pinned_cpu::NOTICE_ENV),
                    Some(OsString::from("0"))
                ),
            ]
        );
        assert_eq!(
            env_of(&[
                "replay",
                "--dap-listen=127.0.0.1:4711",
                "--pinned-cpu-notice=on"
            ]),
            [(
                OsString::from(super::super::pinned_cpu::NOTICE_ENV),
                Some(OsString::from("1"))
            )]
        );
        assert!(env_of(&["replay", "--dap-listen=127.0.0.1:4711"]).is_empty());
    }

    /// The output policy has no environment fallback, so the adapter
    /// command carries it as hermit-dap's own flag exactly when this
    /// replay was given it (6805 Astra B7: it was silently dropped).
    #[test]
    fn a_dap_replay_passes_the_output_policy_on() {
        let args_of = |argv: &[&str]| {
            let options = ReplayOpts::parse_from(argv);
            let command = options.dap_adapter_command(
                Path::new("/bin/hermit-dap"),
                Path::new("/data"),
                "0123456789ab",
                "127.0.0.1:4711",
            );
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert!(
            args_of(&[
                "replay",
                "--dap-listen=127.0.0.1:4711",
                "--write-output-files",
            ])
            .iter()
            .any(|arg| arg == "--write-output-files")
        );
        assert!(
            !args_of(&["replay", "--dap-listen=127.0.0.1:4711"])
                .iter()
                .any(|arg| arg == "--write-output-files")
        );
    }
}
