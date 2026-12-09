/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! An external deadline must be able to end a hung `hermit` run.
//!
//! `Container::run` puts the process that carries the guest at PID 1 of a fresh
//! PID namespace, and Linux discards `SIG_DFL`-disposition signals sent to a
//! namespace init even from an ancestor namespace. Before the fix in
//! `bin/hermit/container.rs` that made `timeout N` a no-op against a hung run:
//! `timeout` signalled the process group, the outer `hermit` process died, the
//! init process discarded the same signal, `timeout` exited 124 without
//! escalating, and the init process was reparented to host PID 1 and kept
//! running. Three runs survived that way for more than 45 hours and filled the
//! filesystem.
//!
//! Nothing else in the suite would catch a regression here: every observable a
//! caller normally checks -- the deadline exit code 124, the absence of output,
//! the supervisor returning promptly -- looks identical whether or not the run
//! was actually killed. So these tests assert on process liveness directly.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::ptr;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;
use std::time::Instant;

/// A guest that never finishes on its own, and that does not cooperate with
/// `SIGTERM`, so the only way the run can end is for something to kill it.
///
/// Ignoring `SIGTERM` in the guest is load-bearing, not incidental. `timeout`
/// signals the whole process group, and an ordinary ptrace-backend guest is an
/// ordinary host process in that group: it takes the `SIGTERM`, dies, and
/// `hermit` then exits normally because its guest finished. Measured on a
/// build without the fix, a plain spinning `/bin/sh` guest leaves nothing
/// behind for exactly that reason, so a test using one passes whether or not
/// the container init can be killed. With `trap "" TERM` the guest survives the
/// group signal, which is the shape the out-of-disk incident had -- there the
/// guest was inside a KVM backend and was not a host-visible process in the
/// group at all -- and the container init is then the only thing that can end
/// the run.
const SPINNER: &[&str] = &["/bin/sh", "-c", "trap '' TERM; while : ; do : ; done"];

/// Wall-clock budget for the supervised run in [`bare_timeout_kills_a_hung_hermit_run`].
/// It must comfortably exceed hermit's startup cost on a loaded host, because
/// the test refuses to pass unless it saw the container init alive first.
const DEADLINE_SECS: u64 = 15;

/// How long to wait for hermit to get as far as forking its container init.
const STARTUP_BUDGET: Duration = Duration::from_secs(12);

/// How long a correctly supervised run may take to disappear after the stimulus.
const TEARDOWN_BUDGET: Duration = Duration::from_secs(20);

/// Makes the container init wait [`ARMING_STALL`] before it installs its own
/// stop-signal handlers, under the thread name [`ARMING_STALL_COMM`]. All three
/// are copied from `stall_container_init_before_arming_if_asked` in
/// `bin/hermit/container.rs`.
const ARMING_STALL_ENV: &str = "HERMIT_INTERNAL_STALL_CONTAINER_INIT_BEFORE_ARMING";
const ARMING_STALL: Duration = Duration::from_secs(60);
const ARMING_STALL_COMM: &str = "unarmed-init";

// Everything `container_init_honours_signals_sent_before_it_arms` waits for fits
// inside the stall, which is what makes its pass evidence about the window
// before the init arms rather than about the armed handler.
const _: () =
    assert!(2 * STARTUP_BUDGET.as_secs() + TEARDOWN_BUDGET.as_secs() < ARMING_STALL.as_secs());

/// These tests each start a real guest, so run them one at a time.
static HERMIT_RUN_LOCK: Mutex<()> = Mutex::new(());

/// Fields of `/proc/<pid>/stat` after the comm field, which is parenthesised and
/// may itself contain spaces and parentheses. Index 0 is `state` (the third
/// field overall), so `session` (the sixth) is index 3 and `num_threads` (the
/// twentieth) is index 17.
const STAT_STATE_INDEX: usize = 0;
const STAT_SESSION_INDEX: usize = 3;
const STAT_NUM_THREADS_INDEX: usize = 17;

/// The fields of one `/proc/<pid>/stat` read that these tests use. They come
/// from a single read, so they describe the same moment.
#[derive(Debug)]
struct ProcStat {
    /// The state letter of the thread-group leader.
    state: Option<String>,
    session: Option<i32>,
    /// The threads the kernel still counts in the group, the leader included.
    threads: Option<u64>,
}

impl ProcStat {
    fn parse(stat: &str) -> Self {
        let after_comm = stat.rfind(')').map_or("", |end| &stat[end + 1..]);
        let fields: Vec<&str> = after_comm.split_whitespace().collect();
        let field = |index: usize| fields.get(index).copied();
        Self {
            state: field(STAT_STATE_INDEX).map(str::to_owned),
            session: field(STAT_SESSION_INDEX).and_then(|session| session.parse().ok()),
            threads: field(STAT_NUM_THREADS_INDEX).and_then(|threads| threads.parse().ok()),
        }
    }

    /// `None` once `pid` is gone from `/proc` altogether.
    fn read(pid: i32) -> Option<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        Some(Self::parse(&stat))
    }

    /// Whether the process has exited and only its unreaped exit status is left.
    ///
    /// An exited process keeps its `/proc` entry, session included, as a zombie
    /// (`Z`) until its parent reaps it. A container init that outlives its
    /// `hermit` parent is reparented, and under a PID 1 that never reaps
    /// orphans, as in some test sandboxes, it stays a zombie for good. It runs
    /// nothing, so it is not a survivor.
    ///
    /// The state is the thread-group leader's alone, though: a leader whose own
    /// thread has exited shows `Z` while the rest of its process runs on. The
    /// kernel counts every thread it has not yet released in `num_threads`, the
    /// zombie leader included, so `Z`, or `X` while it is being reaped, means
    /// exited only when no other thread is left. A line too short to show the
    /// count never means exited.
    fn exited(&self) -> bool {
        matches!(self.state.as_deref(), Some("Z" | "X"))
            && self.threads.is_some_and(|threads| threads <= 1)
    }
}

/// Every live pid in `session`, which is how we see the whole run -- the
/// supervisor, the outer `hermit` process, the container init, and the guest.
fn pids_in_session(session: i32) -> Vec<i32> {
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if ProcStat::read(pid).is_some_and(|stat| stat.session == Some(session) && !stat.exited()) {
            pids.push(pid);
        }
    }
    pids
}

/// Whether `pid` is PID 1 of a PID namespace below ours. `/proc/<pid>/status`
/// reports `NSpid:` as one entry per namespace from ours inward, so the
/// container init is the process whose innermost pid is 1.
fn is_namespace_init(pid: i32) -> bool {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .is_some_and(|line| {
            let pids: Vec<&str> = line.split_whitespace().collect();
            pids.len() >= 2 && pids[pids.len() - 1] == "1"
        })
}

/// Whether `pid` still has a thread that has not exited; see
/// [`ProcStat::exited`].
fn alive(pid: i32) -> bool {
    ProcStat::read(pid).is_some_and(|stat| !stat.exited())
}

fn poll_until<T>(budget: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(50));
    }
}

/// Kills a whole session even when its members are namespace inits, which
/// ignore every default-disposition signal. Used by the cleanup guard so a
/// failing test can never leak the very processes it is about.
fn kill_session(session: i32) {
    for _ in 0..20 {
        let pids = pids_in_session(session);
        if pids.is_empty() {
            return;
        }
        for pid in pids {
            // SAFETY: `kill` takes a pid and a signal number and touches no
            // caller memory. A stale pid can only fail with ESRCH.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        sleep(Duration::from_millis(100));
    }
}

/// Ensures a test failure cannot leave a run behind.
struct SessionGuard(i32);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        kill_session(self.0);
    }
}

/// The stderr file a spawned run writes, by spawn order, so a Hermit
/// refusal that ends the run before its init forks can be read.
static SPAWN_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn spawn_stderr_path() -> std::path::PathBuf {
    let count = SPAWN_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("container-init-spawn-{count}.stderr"))
}

/// Spawn `argv` as the leader of its own session, so the test can account for
/// every process the run creates by scanning for that session id.
fn spawn_in_new_session(
    argv: &[&str],
    envs: &[(&str, &str)],
) -> io::Result<(Child, std::path::PathBuf)> {
    let stderr_path = spawn_stderr_path();
    let mut command = Command::new(argv[0]);
    command.args(&argv[1..]);
    command.envs(envs.iter().copied());
    hermit_test::configure_guest_execution(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr_path)?);
    // SAFETY: `setsid` is async-signal-safe and allocates nothing. It is called
    // in the forked child before exec, where this process is not already a
    // session leader, so it cannot fail.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().map(|child| (child, stderr_path))
}

fn hermit_bin() -> &'static str {
    hermit_test::hermit_binary()
        .to_str()
        .expect("Hermit test binary path is not valid UTF-8")
}

/// Start a hung run and wait until its container init exists, so that any
/// later assertion is about a run that genuinely reached the dangerous state.
fn start_hung_run(argv: &[&str], envs: &[(&str, &str)]) -> (Child, SessionGuard, i32) {
    let (mut child, stderr_path) = spawn_in_new_session(argv, envs)
        .unwrap_or_else(|error| panic!("failed to spawn {argv:?}: {error}"));
    let session = child.id() as i32;
    let guard = SessionGuard(session);

    let init = poll_until(STARTUP_BUDGET, || {
        pids_in_session(session)
            .into_iter()
            .find(|pid| is_namespace_init(*pid))
    });

    if init.is_none() {
        // A Hermit that refused the run before forking its init (a
        // host-fact x86-64-v3 refusal of the /bin/sh guest) ends the
        // case here as a counted skip, not as the vacuous pass the
        // panic below guards against.
        let code = child.try_wait().ok().flatten().and_then(|s| s.code());
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        hermit_test::abort_on_host_fact_v3_refusal_for(
            "container_init_deadline",
            Some(Path::new("/bin/sh")),
            true,
            code,
            &stderr,
        );
    }
    let init = init.unwrap_or_else(|| {
        panic!(
            "hermit never forked a container init within {STARTUP_BUDGET:?} for {argv:?}; \
             the run under test never reached the state this test is about, so a pass \
             here would be vacuous. Live pids in session {session}: {:?}",
            pids_in_session(session)
        )
    });

    (child, guard, init)
}

fn assert_session_drains(session: i32, what: &str) {
    let survivors = poll_until(TEARDOWN_BUDGET, || {
        let pids = pids_in_session(session);
        pids.is_empty().then_some(())
    });
    assert!(
        survivors.is_some(),
        "{what}: processes from this run were still alive {TEARDOWN_BUDGET:?} later: {:?}. \
         This is the out-of-disk incident's failure mode: the run outlives its supervisor \
         and keeps burning CPU and writing logs with nothing watching it.",
        pids_in_session(session)
            .into_iter()
            .map(|pid| {
                let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
                format!("{pid} ({})", comm.trim())
            })
            .collect::<Vec<_>>()
    );
}

/// The acceptance criterion: a plain `timeout N hermit run ...`, with no
/// `--kill-after` and no `-s KILL`, actually ends the run.
#[test]
fn bare_timeout_kills_a_hung_hermit_run() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = DEADLINE_SECS.to_string();

    let mut argv = vec!["timeout", deadline.as_str(), hermit_bin(), "run", "--"];
    argv.extend_from_slice(SPINNER);

    let (mut supervisor, guard, init) = start_hung_run(&argv, &[]);
    assert!(
        alive(init),
        "container init {init} should still be running while the deadline is pending"
    );

    let status = supervisor.wait().expect("failed to wait for timeout(1)");
    assert_eq!(
        status.code(),
        Some(124),
        "expected timeout(1) to report its deadline (124); got {status:?}. \
         A different code means the guest finished on its own and the test proved nothing."
    );

    assert_session_drains(guard.0, "bare `timeout` against a hung hermit run");
}

/// Isolates the parent-death signal: kill only the outer `hermit` process, with
/// `SIGKILL` so no handler in the container init can be what cleans up, and the
/// container init must still go away.
#[test]
fn container_init_dies_with_the_hermit_process_that_forked_it() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut argv = vec![hermit_bin(), "run", "--"];
    argv.extend_from_slice(SPINNER);

    let (mut hermit, guard, init) = start_hung_run(&argv, &[]);
    let outer = hermit.id() as i32;
    assert_ne!(
        outer, init,
        "the container init must be a distinct process from the hermit CLI"
    );

    // SAFETY: `kill` takes a pid and a signal number and touches no caller
    // memory. `outer` is our own child and has not been reaped yet.
    assert_eq!(
        unsafe { libc::kill(outer, libc::SIGKILL) },
        0,
        "failed to kill the outer hermit process: {}",
        io::Error::last_os_error()
    );
    let status = hermit.wait().expect("failed to wait for hermit");
    assert_eq!(status.signal(), Some(libc::SIGKILL));

    assert_session_drains(
        guard.0,
        "container init after its hermit parent was killed outright",
    );
}

/// A run whose container's first process is killed outright leaves nothing
/// of the container running once the outer `hermit`'s wait for it returns:
/// the keeper, the init and the guest have ended too. The kernel kills those
/// through their death signals (`PR_SET_PDEATHSIG`) only after it reports the
/// first process's death, so the outer waits for the keeper and the init
/// besides the first process (`reverie::process::Container::lock_mounts`),
/// and the init ends only after every process of its PID namespace has.
/// Where the first process was PID 1 of a PID namespace holding them all, the
/// kernel finished that end before reporting the first process's death.
#[test]
fn a_run_whose_first_process_is_killed_leaves_nothing_when_hermit_returns() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut argv = vec![hermit_bin(), "run", "--"];
    argv.extend_from_slice(SPINNER);

    let (mut hermit, guard, _init) = start_hung_run(&argv, &[]);
    let outer = hermit.id() as i32;
    let parent_of = |pid: i32| -> Option<i32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    let first = pids_in_session(guard.0)
        .into_iter()
        .find(|pid| parent_of(*pid) == Some(outer))
        .expect("the run has no container process below the outer hermit");

    // SAFETY: `kill` takes a pid and a signal number and touches no caller
    // memory. `first` is a live process of this test's own session.
    assert_eq!(
        unsafe { libc::kill(first, libc::SIGKILL) },
        0,
        "failed to kill the container's first process: {}",
        io::Error::last_os_error()
    );
    let status = hermit.wait().expect("failed to wait for hermit");
    // At once, without polling: nothing of the run may still run.
    let left: Vec<String> = pids_in_session(guard.0)
        .into_iter()
        .map(|pid| {
            let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            format!("{pid} ({})", comm.trim())
        })
        .collect();
    assert!(
        left.is_empty(),
        "processes of the run still ran when hermit returned ({status:?}): {left:?}"
    );
}

/// The same outright kill, landed while the container init is still in
/// container setup, before it has armed its parent-death signal. The kernel
/// never sends that signal for a parent that died first, so the init has to
/// see for itself that its parent is gone. The init is held before it arms, as
/// in `container_init_honours_signals_sent_before_it_arms`, the outer `hermit`
/// is killed inside that hold, and the whole run must still disappear well
/// before the hold would have ended. The test above lands in this window only
/// by chance under load (2 of 180 runs on 4 loaded CPUs on 2026-10-16, each
/// leaving the init and its guest running); this one lands in it every time.
#[test]
fn container_init_exits_when_its_hermit_parent_died_before_it_armed() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut argv = vec![hermit_bin(), "run", "--"];
    argv.extend_from_slice(SPINNER);

    let spawned = Instant::now();
    let (mut hermit, guard, first) = start_hung_run(&argv, &[(ARMING_STALL_ENV, "1")]);
    let outer = hermit.id() as i32;
    assert_ne!(
        outer, first,
        "the container init must be a distinct process from the hermit CLI"
    );
    // The init held is the one that runs hermit's container closure, found by
    // the name the hold gives it (see
    // `container_init_honours_signals_sent_before_it_arms`).
    let stalled = poll_until(STARTUP_BUDGET, || {
        pids_in_session(guard.0).into_iter().find(|pid| {
            is_namespace_init(*pid)
                && fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|comm| comm.trim_end() == ARMING_STALL_COMM)
        })
    });
    assert!(
        stalled.is_some(),
        "no container init of the run (the first one is {first}) showed the \
         {ARMING_STALL_COMM:?} thread name, so none is waiting before it arms and this \
         test cannot place the parent's death in that window. The hermit under test \
         ignores {ARMING_STALL_ENV}; is it older than this test?"
    );

    // SAFETY: `kill` takes a pid and a signal number and touches no caller
    // memory. `outer` is our own child and has not been reaped yet.
    assert_eq!(
        unsafe { libc::kill(outer, libc::SIGKILL) },
        0,
        "failed to kill the outer hermit process: {}",
        io::Error::last_os_error()
    );
    let status = hermit.wait().expect("failed to wait for hermit");
    assert_eq!(status.signal(), Some(libc::SIGKILL));

    assert_session_drains(
        guard.0,
        "container init whose hermit parent was killed before it armed its death signal",
    );
    let elapsed = spawned.elapsed();
    assert!(
        elapsed < ARMING_STALL,
        "the run drained {elapsed:?} after spawn, which is not inside the {ARMING_STALL:?} \
         hold, so this pass says nothing about the init noticing its parent was gone"
    );
}

/// Isolates the stop-signal handlers: signal only the container init, leaving
/// its `hermit` parent alive so the parent-death signal cannot be what ends the
/// run. Each of these is discarded outright while the container init leaves the
/// disposition at `SIG_DFL`.
#[test]
fn container_init_honours_signals_aimed_at_it_directly() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let mut argv = vec![hermit_bin(), "run", "--"];
        argv.extend_from_slice(SPINNER);

        let (mut hermit, guard, init) = start_hung_run(&argv, &[]);
        let outer = hermit.id() as i32;
        assert!(
            alive(outer),
            "signal {signal}: the hermit parent must still be alive, or this test \
             would be measuring the parent-death signal instead"
        );

        // SAFETY: `kill` takes a pid and a signal number and touches no caller
        // memory. `init` was observed alive immediately above.
        assert_eq!(
            unsafe { libc::kill(init, signal) },
            0,
            "signal {signal}: failed to signal container init {init}: {}",
            io::Error::last_os_error()
        );

        let died = poll_until(TEARDOWN_BUDGET, || (!alive(init)).then_some(()));
        assert!(
            died.is_some(),
            "signal {signal}: container init {init} ignored it and is still running \
             {TEARDOWN_BUDGET:?} later. The kernel discards default-disposition \
             signals sent to a namespace init, so without a handler this signal \
             never arrives at all."
        );

        let _ = hermit.wait();
        assert_session_drains(guard.0, &format!("run after signal {signal} to its init"));
    }
}

/// The same three signals, aimed at the container init before it has installed
/// any handler of its own.
///
/// The container init exists, and is visible in `/proc`, from the moment it is
/// cloned, but it installs its handlers only after Reverie has set up the
/// container. A signal that lands in that window used to be discarded by the
/// kernel, and the test above failed whenever its first sight of the init came
/// early enough: 6 times in one batch of 360 runs on a loaded host, and none in
/// another. Here the init is held before it arms for longer than this test
/// waits, so every signal lands in the window, and the init must still honour
/// it.
///
/// The init held is the namespace init that runs hermit's container closure,
/// found by the name the hold gives it. Where the container locks its mounts
/// it is PID 1 of the container's only PID namespace, below the container's
/// first process and keeper, which only wait for it
/// (`reverie::process::Container::lock_mounts`).
#[test]
fn container_init_honours_signals_sent_before_it_arms() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let mut argv = vec![hermit_bin(), "run", "--"];
        argv.extend_from_slice(SPINNER);

        let spawned = Instant::now();
        let (mut hermit, guard, first) = start_hung_run(&argv, &[(ARMING_STALL_ENV, "1")]);
        let stalled = poll_until(STARTUP_BUDGET, || {
            pids_in_session(guard.0).into_iter().find(|pid| {
                is_namespace_init(*pid)
                    && fs::read_to_string(format!("/proc/{pid}/comm"))
                        .is_ok_and(|comm| comm.trim_end() == ARMING_STALL_COMM)
            })
        });
        assert!(
            stalled.is_some(),
            "signal {signal}: no container init of the run (the first one is {first}) \
             showed the {ARMING_STALL_COMM:?} thread name, so none is waiting before it \
             arms and this test cannot place a signal in that window. The hermit under \
             test ignores {ARMING_STALL_ENV}; is it older than this test?"
        );
        let init = stalled.unwrap();

        // SAFETY: `kill` takes a pid and a signal number and touches no caller
        // memory. `init` was observed alive immediately above.
        assert_eq!(
            unsafe { libc::kill(init, signal) },
            0,
            "signal {signal}: failed to signal container init {init}: {}",
            io::Error::last_os_error()
        );

        let died = poll_until(TEARDOWN_BUDGET, || (!alive(init)).then_some(()));
        let elapsed = spawned.elapsed();
        assert!(
            died.is_some(),
            "signal {signal}: container init {init} ignored a signal sent before it \
             armed its own handlers and is still running {TEARDOWN_BUDGET:?} later. \
             Whatever the init inherits from hermit at clone is all it has during \
             container setup, and the kernel discards a default-disposition signal \
             to a namespace init at send time."
        );
        assert!(
            elapsed < ARMING_STALL,
            "signal {signal}: the init died {elapsed:?} after spawn, which is not \
             inside the {ARMING_STALL:?} stall, so this pass says nothing about the \
             window before it arms"
        );

        let status = hermit.wait().expect("failed to wait for hermit");
        assert_eq!(
            status.code(),
            Some(128 + signal),
            "signal {signal}: hermit should report the init's stop as a signal death, \
             128 + {signal}; got {status:?}"
        );
        assert_session_drains(
            guard.0,
            &format!("run after signal {signal} to its init before it armed"),
        );
    }
}

/// A run that Hermit itself must end: with a configured
/// `--scheduler-turn-cost`, a scheduler turn whose charge would pass the end of
/// representable virtual time ends the run with an internal-failure exit and
/// the report, rather than saturating the clock or leaving every guest parked
/// behind a panicked scheduler (https://github.com/rrnewton/hermit/pull/3885).
/// The epoch starts the clock 51,615 ns before u64::MAX nanoseconds, so the
/// first 1 s scheduler charge passes it, whatever the guest does.
#[test]
fn virtual_clock_exhaustion_under_a_scheduler_turn_cost_ends_the_run() {
    let _lock = HERMIT_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut stderr_file = tempfile::tempfile().expect("failed to create a stderr capture");
    let mut command = Command::new(hermit_bin());
    command.args([
        "--backend=ptrace",
        "run",
        "--strict",
        "--epoch=2554-07-21T23:34:33.7095Z",
        "--max-timeslice=disabled",
        "--scheduler-turn-cost=1000000000",
        "--",
        "/bin/sh",
        "-c",
        "echo unreachable >&2",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            stderr_file
                .try_clone()
                .expect("failed to clone the stderr capture"),
        ));
    // SAFETY: as in `spawn_in_new_session`.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("failed to start hermit");
    let session = child.id() as i32;
    let _guard = SessionGuard(session);
    let status = poll_until(TEARDOWN_BUDGET, || child.try_wait().unwrap());
    let mut stderr = String::new();
    io::Seek::seek(&mut stderr_file, io::SeekFrom::Start(0))
        .expect("failed to rewind the stderr capture");
    io::Read::read_to_string(&mut stderr_file, &mut stderr)
        .expect("failed to read the stderr capture");
    let status = status.unwrap_or_else(|| {
        panic!("the run did not end within {TEARDOWN_BUDGET:?}; stderr:\n{stderr}")
    });
    // On a host whose refusal Hermit classifies and caches as a
    // host fact in the shared dh-38lkn5 class (the same classifier
    // the other v3 cases use), Hermit ends this launch at admission
    // with the refusal exit (122) before the clock-exhaustion path
    // this case is about can be reached. Count that refusal as a
    // skip, as the other v3 cases do; every other exit still fails
    // the equality below.
    hermit_test::abort_on_host_fact_v3_refusal_for(
        "container_init_deadline",
        Some(Path::new("/bin/sh")),
        true,
        status.code(),
        &stderr,
    );
    assert_eq!(
        status.code(),
        Some(hermit::HERMIT_INTERNAL_FAILURE_EXIT),
        "clock exhaustion must end the run as an internal failure: {status}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("HERMIT_VIRTUAL_CLOCK_EXHAUSTED: virtual clock exhausted"),
        "{stderr}"
    );
    assert!(!stderr.contains("unreachable"), "{stderr}");
    assert_session_drains(session, "a run ended by clock exhaustion");
}

/// A `/proc/<pid>/stat` line, laid out as Linux writes it, for pid 4242 in
/// session 4242 with the given comm, state and thread count.
fn stat_line(comm: &str, state: &str, threads: u64) -> String {
    format!(
        "4242 ({comm}) {state} 1 4242 4242 0 -1 4194564 120 0 0 0 3 1 0 0 20 0 {threads} 0 \
         11857783 0 0 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0 0 0 0 0 0 0 \
         0 0\n"
    )
}

/// The classification behind [`alive`] and [`pids_in_session`], against the
/// stat lines it has to tell apart.
#[test]
fn proc_stat_counts_a_zombie_as_exited_only_once_no_other_thread_is_left() {
    for (comm, state, threads, exited) in [
        ("sh", "R", 1, false),
        ("hermit", "S", 9, false),
        // An exited process that nobody has reaped, and one being reaped.
        ("hermit", "Z", 1, true),
        ("hermit", "X", 0, true),
        // A leader whose own thread exited while its other threads run on.
        ("hermit", "Z", 2, false),
        ("hermit", "Z", 9, false),
        // A comm may hold spaces and parentheses, even text that reads like
        // the fields after it.
        ("a) Z 1 1 1 (b", "S", 1, false),
        ("a) S 1 1 1 (b", "Z", 1, true),
    ] {
        let line = stat_line(comm, state, threads);
        let stat = ProcStat::parse(&line);
        assert_eq!(stat.session, Some(4242), "{line}");
        assert_eq!(stat.exited(), exited, "{line}");
    }
    assert!(
        !ProcStat::parse("4242 (sh) Z 1 4242 4242").exited(),
        "a line too short to show the thread count must not read as exited"
    );
}

/// A child forked from this test process, killed and reaped when dropped so
/// that a failed assertion cannot leave it behind.
struct ForkedChild(i32);

impl ForkedChild {
    /// Forks a child that runs `child` and then exits with status 0. The child
    /// is a copy of a multithreaded process, so `child` may make only
    /// async-signal-safe calls.
    fn spawn(child: impl FnOnce()) -> Self {
        // SAFETY: the child runs only `child`, which makes async-signal-safe
        // calls, and then `_exit`, so it never waits on a lock that another
        // thread of this process held at the fork and runs no destructor or
        // exit handler copied from it.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            child();
            // SAFETY: as above.
            unsafe { libc::_exit(0) };
        }
        assert!(pid > 0, "fork failed: {}", io::Error::last_os_error());
        Self(pid)
    }

    /// Polls this child's `/proc/<pid>/stat` until it is in `shape`.
    fn await_stat(&self, what: &str, shape: impl Fn(&ProcStat) -> bool) -> ProcStat {
        let pid = self.0;
        poll_until(STARTUP_BUDGET, || {
            ProcStat::read(pid).filter(|stat| shape(stat))
        })
        .unwrap_or_else(|| {
            panic!(
                "child {pid} never became {what} within {STARTUP_BUDGET:?}; its stat now \
                 reads {:?}",
                ProcStat::read(pid)
            )
        })
    }
}

impl Drop for ForkedChild {
    fn drop(&mut self) {
        // SAFETY: `kill` takes a pid and a signal number and touches no caller
        // memory, and `waitpid` accepts a null status pointer. The pid is our
        // own child, unreaped until here, so it cannot have been reused.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, ptr::null_mut(), 0);
        }
    }
}

/// An exited child that nobody has reaped is what a container init stranded
/// under a PID 1 that never reaps orphans looks like: still listed in `/proc`,
/// but running nothing. It must not count as alive, or the tests above whose
/// outer `hermit` dies first fail wherever that happens.
#[test]
fn an_unreaped_zombie_is_not_alive() {
    let child = ForkedChild::spawn(|| {});
    let stat = child.await_stat("a zombie", |stat| stat.state.as_deref() == Some("Z"));
    let pid = child.0;
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "zombie {pid} should stay listed in /proc until it is reaped"
    );
    assert!(
        stat.exited(),
        "zombie {pid} has no thread left, so it has exited: {stat:?}"
    );
    assert!(!alive(pid), "unreaped zombie {pid} must not count as alive");
}

/// How long the second thread of the child in
/// [`a_zombie_leader_with_a_live_thread_is_alive`] sleeps before it exits on
/// its own, which bounds how long a test process that dies mid-test can leave
/// that child behind.
const PARKED_THREAD_LIFETIME_SECS: u32 = 120;
const _: () = assert!(STARTUP_BUDGET.as_secs() < PARKED_THREAD_LIFETIME_SECS as u64);

/// A process whose leader thread has exited while another of its threads runs
/// on shows `Z` in `/proc/<pid>/stat`, just as a finished one does. It is
/// still running, so it must count as alive; otherwise a container init in
/// that shape would pass these tests while it kept running.
#[test]
fn a_zombie_leader_with_a_live_thread_is_alive() {
    extern "C" fn sleep_then_exit(_: *mut libc::c_void) -> libc::c_int {
        // SAFETY: `sleep` takes a number of seconds and touches no memory of
        // ours.
        unsafe { libc::sleep(PARKED_THREAD_LIFETIME_SECS) };
        0
    }

    let mut stack = vec![0u8; 64 * 1024];
    let top = (stack.as_mut_ptr() as usize + stack.len()) & !15;
    let child = ForkedChild::spawn(move || {
        let thread = libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_THREAD
            | libc::CLONE_SYSVSEM;
        let status: libc::c_long = 0;
        // SAFETY: `close_range` closes every descriptor the fork copied, so
        // this child cannot hold another test's pipe open while it lives.
        // `clone` then starts a second thread of this process on the
        // 16-byte-aligned end of `stack`, which nothing else in the child
        // uses. The raw `exit` system call ends only the calling thread, the
        // group leader, and does not return.
        unsafe {
            libc::syscall(libc::SYS_close_range, 0, libc::c_uint::MAX, 0);
            if libc::clone(
                sleep_then_exit,
                top as *mut libc::c_void,
                thread,
                ptr::null_mut(),
            ) == -1
            {
                libc::_exit(1);
            }
            libc::syscall(libc::SYS_exit, status);
        }
    });
    let stat = child.await_stat("a zombie leader with one other thread", |stat| {
        stat.state.as_deref() == Some("Z") && stat.threads == Some(2)
    });
    let pid = child.0;
    assert!(
        !stat.exited(),
        "process {pid} still has a running thread, so it has not exited: {stat:?}"
    );
    assert!(
        alive(pid),
        "process {pid}, whose leader is a zombie but whose other thread runs, must count \
         as alive"
    );
}
