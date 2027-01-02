// This is a host-permission/lifecycle diagnostic, not a determinism claim.
// The C guest uses only real syscalls; no production failure injection is used.
mod real_random {
    use std::io::Write;
    use std::num::NonZeroU64;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicU32;

    use super::*;

    include!("ptrace_random_permissions.rs");

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>, Arc<AtomicBool>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let mut log = self.0.lock().unwrap();
            if log.len() + bytes.len() > 2 * 1024 * 1024 {
                self.1.store(true, Ordering::SeqCst);
                return Err(std::io::Error::other("real random test log exceeded 2 MiB"));
            }
            log.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Log {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }

        // Search only the bytes appended since `searched` (plus the
        // needle-length overlap a boundary-spanning match needs), so a
        // polling caller pays per new byte, not per whole log. Returns
        // whether the needle occurs at or after the overlap start and
        // the offset to resume from.
        fn find_from(&self, searched: usize, needle: &[u8]) -> (bool, usize) {
            let log = self.0.lock().unwrap();
            let overlap = needle.len().saturating_sub(1);
            let from = searched.saturating_sub(overlap).min(log.len());
            let found =
                !needle.is_empty() && log[from..].windows(needle.len()).any(|w| w == needle);
            (found, log.len())
        }
    }

    struct Mapping(*mut AtomicU32);
    impl Mapping {
        fn new(file: &File) -> Self {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED);
            Self(ptr.cast())
        }
        fn field(&self, n: usize) -> &AtomicU32 {
            assert!(n < 6);
            unsafe { &*self.0.add(n) }
        }
    }
    impl Drop for Mapping {
        fn drop(&mut self) {
            assert_eq!(unsafe { libc::munmap(self.0.cast(), 4096) }, 0);
        }
    }
    fn pidfd(pid: i32) -> OwnedFd {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(
            fd >= 0,
            "pidfd_open({pid}): {}",
            std::io::Error::last_os_error()
        );
        unsafe { OwnedFd::from_raw_fd(fd as i32) }
    }
    fn ready(fd: &OwnedFd) -> bool {
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut poll, 1, 0) };
        assert!(
            result >= 0,
            "pidfd poll: {}",
            std::io::Error::last_os_error()
        );
        result == 1 && poll.revents & (libc::POLLIN | libc::POLLHUP) != 0
    }
    #[derive(Default)]
    struct Facts {
        root: i32,
        child: i32,
        root_fd: Option<OwnedFd>,
        child_fd: Option<OwnedFd>,
        complete: bool,
        primary_address: usize,
        released_after_timer: bool,
        drop_count: usize,
        retired_before_drop: bool,
    }
    struct Guard {
        directory: tempfile::TempDir,
        facts: Rc<RefCell<Facts>>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut facts = self.facts.borrow_mut();
            facts.retired_before_drop = facts.complete
                && facts.root_fd.as_ref().is_some_and(ready)
                && facts.child_fd.as_ref().is_some_and(ready);
            facts.drop_count += 1;
            // TempDir destruction follows the original-pidfd sample above.
            assert!(self.directory.path().exists());
        }
    }
    fn copy_failure(failure: &PtraceRunFailure) -> &detcore::random::RandomCopyFailure {
        let reverie::Error::Tool(inner) = failure.primary() else {
            panic!("wrong primary: {failure:?}")
        };
        inner.downcast_ref().expect("original RandomCopyFailure")
    }

    #[derive(Clone, Copy)]
    pub(super) enum Operation {
        Getrandom,
        Readv,
    }
    impl Operation {
        fn name(self) -> &'static str {
            match self {
                Self::Getrandom => "getrandom",
                Self::Readv => "readv",
            }
        }
    }

    /// Whether `test` must skip for want of a usable PMU timer: Reverie's own
    /// validation, which the first preemption timer also runs. An error names
    /// why retired-branch preemptions cannot fire here, so the required timer
    /// event never could; that is not a product failure. A set requirement
    /// hatch fails instead, for lanes that must cover the preemption.
    fn skip_without_pmu(test: &str, verdict: Result<(), String>, required: bool) -> bool {
        let Err(reason) = verdict else {
            return false;
        };
        assert!(
            !required,
            "HERMIT_REQUIRE_PMU is set, but this host cannot deliver the PMU timer {test} needs: {reason}."
        );
        eprintln!(
            "skipping {test}: this host cannot deliver the PMU timer it needs ({reason}); without retired-branch preemptions the required timer event can never fire, which is not a product failure."
        );
        true
    }

    fn pmu_unavailable(test: &str) -> bool {
        skip_without_pmu(
            test,
            reverie_ptrace::pmu_validation().map_err(|error| format!("{error}")),
            std::env::var_os("HERMIT_REQUIRE_PMU").is_some(),
        )
    }

    #[test]
    fn pmu_skip_runs_where_usable_and_honors_the_require_hatch() {
        assert!(!skip_without_pmu("t", Ok(()), false));
        assert!(!skip_without_pmu("t", Ok(()), true));
        assert!(skip_without_pmu("t", Err("no counters".to_string()), false));
        let failed = std::panic::catch_unwind(|| {
            skip_without_pmu("t", Err("no counters".to_string()), true)
        })
        .is_err();
        assert!(
            failed,
            "HERMIT_REQUIRE_PMU must fail a test its host cannot run"
        );
    }

    pub(super) fn case(
        name: &str,
        fatal: bool,
        trace_diagnostics: bool,
        operation: Operation,
        cpu_budget: Duration,
    ) {
        // These cases drive a Detcore session on the calling thread, and
        // a debug session overflows the test thread's default 2 MiB stack
        // under plain `cargo test`, so run the case on a thread with an
        // explicit stack.
        let name = name.to_owned();
        std::thread::Builder::new()
            .name(name.clone())
            .stack_size(16 << 20)
            .spawn(move || case_body(&name, fatal, trace_diagnostics, operation, cpu_budget))
            .unwrap()
            .join()
            .unwrap();
    }

    /// CPU budget for one fixture compile. Both fixtures measured
    /// 0.05-0.06 s CPU and ~26 MiB peak RSS locally (2026-11-05); the budget
    /// covers slower hosts while staying far below the former 10 s wall
    /// `timeout`, which donor job eb64ff5f showed firing on a descheduled
    /// `cc` at load ~980 (the wrapper SIGKILLed its own compile).
    const COMPILE_CPU_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);
    /// Hang backstop only: 8x the former 10 s wall limit.
    const COMPILE_WALL_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(80);
    /// Memory box for the compile (address-space rlimit in the child).
    const COMPILE_MEM_BYTES: u64 = 1024 * 1024 * 1024;
    /// Bounded, logged infrastructure retries for a compile that was
    /// signal-killed or timed out; a real compile error is never retried.
    const COMPILE_MAX_RETRIES: usize = 2;

    fn compile_cpu(pid: u32, clk_tck: u64) -> std::time::Duration {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return std::time::Duration::ZERO;
        };
        let Some(close) = stat.rfind(')') else {
            return std::time::Duration::ZERO;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        // After comm: utime, stime, cutime, cstime are fields 14-17, i.e.
        // indexes 11-14 here. The cc driver reaps each sub-tool, so the
        // waited-for-children terms carry cc1/as/ld CPU.
        let ticks: u64 = [11, 12, 13, 14]
            .iter()
            .filter_map(|&i| fields.get(i).and_then(|f| f.parse::<u64>().ok()))
            .sum();
        std::time::Duration::from_secs_f64(ticks as f64 / clk_tck as f64)
    }

    enum CompileOutcome {
        Built,
        /// Signal-killed or over budget: infrastructure, retryable.
        Infrastructure(String),
        /// The compiler ran and rejected the fixture: a real failure.
        Rejected(std::process::ExitStatus),
    }

    fn compile_once(source: &Path, binary: &Path, march: Option<&str>) -> CompileOutcome {
        use std::os::unix::process::CommandExt;
        use std::os::unix::process::ExitStatusExt;
        let mut command = Command::new("cc");
        command.args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror"]);
        if let Some(march) = march {
            command.arg(march);
        }
        command.arg(source).arg("-o").arg(binary).process_group(0);
        // SAFETY: the closure only lowers this child's own address-space
        // rlimit between fork and exec.
        unsafe {
            command.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: COMPILE_MEM_BYTES,
                    rlim_max: COMPILE_MEM_BYTES,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return CompileOutcome::Infrastructure(format!("spawn cc: {error}")),
        };
        let pid = child.id();
        let clk_tck = {
            let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if tck > 0 { tck as u64 } else { 100 }
        };
        let started = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return CompileOutcome::Built,
                Ok(Some(status)) if status.signal() == Some(libc::SIGKILL) => {
                    return CompileOutcome::Infrastructure(format!(
                        "compile signal-killed ({status}) after {:.1}s wall",
                        started.elapsed().as_secs_f64()
                    ));
                }
                Ok(Some(status)) => return CompileOutcome::Rejected(status),
                Ok(None) => {}
                Err(error) => {
                    return CompileOutcome::Infrastructure(format!("wait cc: {error}"));
                }
            }
            let cpu = compile_cpu(pid, clk_tck);
            if cpu >= COMPILE_CPU_BUDGET || started.elapsed() >= COMPILE_WALL_BACKSTOP {
                // SAFETY: pid is this child's own process-group id, unreaped.
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                let _ = child.wait();
                return CompileOutcome::Infrastructure(format!(
                    "compile over budget ({:.2}s CPU of {:.1}s, {:.1}s wall of {:.0}s)",
                    cpu.as_secs_f64(),
                    COMPILE_CPU_BUDGET.as_secs_f64(),
                    started.elapsed().as_secs_f64(),
                    COMPILE_WALL_BACKSTOP.as_secs_f64(),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn compile_fixture(name: &str, source: &Path, binary: &Path, march: Option<&str>) {
        for attempt in 0..=COMPILE_MAX_RETRIES {
            match compile_once(source, binary, march) {
                CompileOutcome::Built => return,
                CompileOutcome::Rejected(status) => {
                    panic!("{name} fixture compile failed: {status}");
                }
                CompileOutcome::Infrastructure(reason) => {
                    eprintln!(
                        "{name} fixture compile infrastructure failure (attempt {} of {}): {reason}",
                        attempt + 1,
                        COMPILE_MAX_RETRIES + 1,
                    );
                    assert!(
                        attempt < COMPILE_MAX_RETRIES,
                        "{name} fixture compile infrastructure exhausted after {} attempts: {reason}",
                        COMPILE_MAX_RETRIES + 1,
                    );
                }
            }
        }
    }

    /// The CPU profile `exercise` names for the guest, and the one
    /// `assert_guest_fits_profile` checks the guest against.
    const GUEST_PROFILE: detcore::CpuProfile = detcore::CpuProfile::X86_64V2;

    /// Fail the case at setup, naming the remedy, where the guest at
    /// `binary` (from HERMIT_RANDOM_FAILURE_GUEST where `overridden`, else
    /// compiled by the host `cc`) or its program interpreter declares more
    /// than the x86-64-v2 profile `exercise` names (`GUEST_PROFILE`).
    /// Detcore's per-exec ISA check would refuse that exec anyway, before any
    /// case could run, but only with its policy exit (122) from inside the
    /// isolated child. This reads the executable and the on-disk interpreter
    /// its PT_INTERP names, and evaluates their declarations as
    /// `exec_objects` and `first_needing_above` do, each declaration a lower
    /// bound, so it fails only where that check would refuse the exec,
    /// whenever CPUID is virtualized and intercepted, which these cases
    /// require. A
    /// guest whose interpreter cannot be read is left to the run to report.
    fn assert_guest_fits_profile(binary: &Path, overridden: bool) {
        use detcore::exec_record::IsaNeeds;
        let level = GUEST_PROFILE
            .x86_64_level()
            .expect("x86-64-v2 presents a fixed x86-64 level");
        let interpreter = detcore::exec_record::program_interpreter(binary)
            .ok()
            .flatten();
        let objects = detcore::exec_record::exec_objects(
            IsaNeeds::read_path(binary),
            interpreter.as_deref().map(IsaNeeds::read_path),
        );
        let Some((what, needed)) = detcore::exec_record::first_needing_above(level, &objects)
        else {
            return;
        };
        let what = match (what, &interpreter) {
            ("its program interpreter", Some(path)) => {
                format!("its program interpreter {}", path.display())
            }
            _ => what.to_owned(),
        };
        let guest = if overridden {
            format!("HERMIT_RANDOM_FAILURE_GUEST={}", binary.display())
        } else {
            format!(
                "the real_random guest {}, compiled by the host `cc`,",
                binary.display()
            )
        };
        panic!(
            "{guest} cannot run under these cases' x86-64-v2 CPU profile: {what} declares that \
             it needs {} (GNU_PROPERTY_X86_ISA_1_NEEDED), so Detcore's per-exec ISA check would \
             refuse its exec (exit 122) before any case ran. Set HERMIT_RANDOM_FAILURE_GUEST to \
             a path to tests/fixtures/random_copy_fatal.c built by a toolchain whose \
             executable and program interpreter declare at most x86-64-v2 (the Buck gated test \
             passes :random-copy-fatal-guest).",
            detcore::exec_record::x86_64_level_name(needed),
        );
    }

    fn case_body(
        name: &str,
        fatal: bool,
        trace_diagnostics: bool,
        operation: Operation,
        cpu_budget: Duration,
    ) {
        if pmu_unavailable(name) {
            return;
        }
        if std::env::var("HERMIT_OWNER_TEST_ROLE").as_deref() == Ok(name) {
            isolated_budgeted(name, cpu_budget, || {
                exercise(fatal, trace_diagnostics, operation)
            });
            return;
        }
        let parent_tid = unsafe { libc::syscall(libc::SYS_gettid) };
        let _parent = credentials(
            &format!("/proc/self/task/{parent_tid}"),
            "outer-before-isolation",
        );
        let fixture = tempfile::tempdir().unwrap();
        let compile = |name: &str, bytes: &[u8]| {
            let source = fixture.path().join(format!("{name}.c"));
            let binary = fixture.path().join(name);
            std::fs::write(&source, bytes).unwrap();
            // The guest runs under GUEST_PROFILE (x86-64-v2), so cap its
            // own objects there; a host toolchain defaulting higher would
            // otherwise build a guest the per-exec ISA check refuses. The
            // permission probe runs on the host, uncapped. Startup objects
            // and the interpreter can still declare more on some hosts;
            // assert_guest_fits_profile below remains the named setup
            // check for those, and Buck passes its prebuilt guest instead.
            let march = (name == "guest").then_some("-march=x86-64-v2");
            compile_fixture(name, &source, &binary, march);
            binary
        };
        let overridden = std::env::var_os("HERMIT_RANDOM_FAILURE_GUEST");
        let binary = match &overridden {
            Some(binary) => {
                // Buck's `$(location ...)` names the guest relative to the
                // project root, the test's working directory; the isolated
                // child and the guest command receive it absolute.
                let binary = std::fs::canonicalize(binary).unwrap_or_else(|error| {
                    panic!(
                        "HERMIT_RANDOM_FAILURE_GUEST={}: {error}",
                        Path::new(binary).display()
                    )
                });
                assert!(binary.is_absolute() && binary.is_file());
                binary
            }
            None => compile(
                "guest",
                include_bytes!("../tests/fixtures/random_copy_fatal.c"),
            ),
        };
        assert_guest_fits_profile(&binary, overridden.is_some());
        let probe = compile(
            "permission-probe",
            include_bytes!("../tests/fixtures/ptrace_copy_permission.c"),
        );
        isolated_with_child_setup_budgeted(
            name,
            &[
                ("HERMIT_RANDOM_FAILURE_GUEST", &binary),
                ("HERMIT_RANDOM_PERMISSION_PROBE", &probe),
            ],
            cpu_budget,
            restrict_ptrace_copy,
            || unreachable!(),
        );
    }

    fn exercise(fatal: bool, trace_diagnostics: bool, operation: Operation) {
        let deadline: u64 = std::env::var("HERMIT_OWNER_TEST_DEADLINE")
            .unwrap()
            .parse()
            .unwrap();
        let (original_tid, original_credentials) = restricted_thread_credentials("before-runtime");
        let probe = Command::new(std::env::var_os("HERMIT_RANDOM_PERMISSION_PROBE").unwrap())
            .status()
            .unwrap();
        assert!(
            probe.success(),
            "native copy-permission discriminator failed: {probe}"
        );
        assert!(
            monotonic_ns() < deadline,
            "native discriminator exceeded original deadline"
        );
        // This isolated process owns natural-parent waits after product facts
        // are sealed. It never creates a second ptrace waiter.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
        let storage = tempfile::tempdir().unwrap();
        let backing = tempfile::tempdir().unwrap();
        let backing_path = backing.path().to_path_buf();
        let shared_path = backing.path().join("shared");
        let gate_path = backing.path().join("gate");
        let gate_c = std::ffi::CString::new(gate_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(gate_c.as_ptr(), 0o600) }, 0);
        let mut gate = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&gate_path)
            .unwrap();
        let file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&shared_path)
            .unwrap();
        file.set_len(4096).unwrap();
        let mapping = Rc::new(Mapping::new(&file));
        let recording = storage.path().join("preemptions.json");
        let summary = storage.path().join("success-summary.json");
        let facts = Rc::new(RefCell::new(Facts::default()));
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_env_filter(if trace_diagnostics {
                "detcore=debug,reverie_ptrace=debug,detcore::tool_global=trace"
            } else {
                "detcore=debug,reverie_ptrace=debug"
            })
            .with_writer(move || writer.clone())
            .finish();
        let future_facts = facts.clone();
        let future_mapping = mapping.clone();
        let future_log = log.clone();
        let future_recording = recording.clone();
        let future_summary = summary.clone();
        let limit = Duration::from_nanos(deadline.saturating_sub(monotonic_ns()));
        let result = tracing::subscriber::with_default(subscriber, || {
            run(Some(limit), move |control| async move {
                let _guard = Guard {
                    directory: backing,
                    facts: future_facts.clone(),
                };
                let mut command = reverie::process::Command::new(
                    std::env::var_os("HERMIT_RANDOM_FAILURE_GUEST").unwrap(),
                );
                command
                    .arg(shared_path)
                    .arg(if fatal { "0" } else { "1" })
                    .arg(gate_path)
                    .arg(operation.name())
                    .stdout(reverie::process::Stdio::piped())
                    .stderr(reverie::process::Stdio::piped());
                let mut config = detcore::Config {
                    sequentialize_threads: true,
                    deterministic_io: true,
                    has_uts_namespace: false,
                    notice_host_network_abstract_binds: false,
                    standard_stream_aliases: None,
                    ordinary_standard_streams: None,
                    max_timeslice: NonZeroU64::new(1_000_000),
                    record_preemptions_to: Some(future_recording),
                    detlog_io_buffers: true,
                    // This case spawns the tracer directly, bypassing the
                    // library launch that resolves an unnamed `auto` CPU
                    // profile from the guest image, so it names x86-64-v2,
                    // the profile every launch of this guest ran under
                    // before the unnamed default became `auto`. Neither the
                    // guest nor its program interpreter may declare more:
                    // Detcore's per-exec ISA check would refuse the exec.
                    // That holds only where the toolchain builds the guest
                    // to declare at most x86-64-v2 and names an interpreter
                    // that does too, which a host `cc` declaring x86-64-v3
                    // does not; `assert_guest_fits_profile` checks the guest
                    // at setup and names HERMIT_RANDOM_FAILURE_GUEST, through
                    // which the Buck gated test passes its own build.
                    // Detcore's refusal of a genuinely unresolved `auto` is
                    // unchanged.
                    cpu_profile: GUEST_PROFILE,
                    ..Default::default()
                };
                config.validate();
                let config = crate::prepare_backend_config(config, crate::Backend::Ptrace);
                let tracer = hermit_run_ptrace::spawn_tracer(
                    command,
                    config,
                    None,
                    false,
                    reverie::BackendStatsRequest::DISABLED,
                )
                .await?;
                let root = tracer.guest_pid().as_raw();
                {
                    let mut facts = future_facts.borrow_mut();
                    facts.root = root;
                    facts.root_fd = Some(pidfd(root));
                }
                control.register(tracer.termination_handle());
                let observer = async {
                    let mut log_searched = 0usize;
                    loop {
                        if future_mapping.field(0).load(Ordering::SeqCst) == 1
                            && future_mapping.field(1).load(Ordering::SeqCst) == 1
                        {
                            let child = future_mapping.field(5).load(Ordering::SeqCst) as i32;
                            assert!(child > 0 && child != root);
                            let status =
                                std::fs::read_to_string(format!("/proc/{child}/status")).unwrap();
                            assert!(status.lines().any(|line| line == format!("PPid:\t{root}")));
                            let tracer_tid = unsafe { libc::syscall(libc::SYS_gettid) };
                            assert!(
                                status
                                    .lines()
                                    .any(|line| line == format!("TracerPid:\t{tracer_tid}"))
                            );
                            let event =
                                format!("[detcore, dtid {child}] inbound timer preemption event");
                            // Incremental search: cloning and scanning the
                            // whole log every 1 ms made this observer's CPU
                            // grow with wall time instead of guest work.
                            let (found, searched) =
                                future_log.find_from(log_searched, event.as_bytes());
                            log_searched = searched;
                            if found {
                                let (tid, observed) =
                                    restricted_thread_credentials("actual-tracer-before-gate");
                                assert_eq!(tid, original_tid);
                                assert_eq!(observed, original_credentials);
                                assert_tracee_credentials(root, tid, &observed);
                                assert_tracee_credentials(child, tid, &observed);
                                let mut facts = future_facts.borrow_mut();
                                facts.child = child;
                                facts.child_fd = Some(pidfd(child));
                                assert!(!ready(facts.root_fd.as_ref().unwrap()));
                                assert!(!ready(facts.child_fd.as_ref().unwrap()));
                                facts.released_after_timer = true;
                                future_mapping.field(2).store(1, Ordering::SeqCst);
                                gate.write_all(&[1]).unwrap();
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                let (outcome, ()) = tokio::join!(tracer.wait_with_output_completion(), observer);
                if let ToolRunOutcome::Complete(completion) = &outcome {
                    let mut facts = future_facts.borrow_mut();
                    facts.complete = true;
                    if let Err(failure) = &completion.result
                        && let reverie::Error::Tool(inner) = failure.primary()
                        && let Some(copy) =
                            inner.downcast_ref::<detcore::random::RandomCopyFailure>()
                    {
                        facts.primary_address = copy as *const _ as usize;
                    }
                }
                let (output, global) = consume(outcome, control).await?.into_finished().await?;
                global.clean_up(false, &Some(future_summary)).await?;
                Ok(output)
            })
        });
        let text = log.text();
        eprintln!("REAL_RANDOM_LOG fatal={fatal}\n{text}\nEND_REAL_RANDOM_LOG");
        // These observations precede any recovery or natural-parent reaping.
        let before = facts.borrow();
        eprintln!(
            "REAL_RANDOM_OBSERVATION fatal={fatal} result={result:?} root={} child={} complete={} timer={} drops={} retired_before_drop={} backing_exists={} after={}",
            before.root,
            before.child,
            before.complete,
            before.released_after_timer,
            before.drop_count,
            before.retired_before_drop,
            backing_path.exists(),
            mapping.field(4).load(Ordering::SeqCst)
        );
        drop(before);
        if let Err(error) = &result
            && let Some(pending) = error.downcast_ref::<HermitCleanupUnconfirmed>()
        {
            let rescue = Instant::now() + Duration::from_secs(2);
            let original = pending.clone();
            let rescued = original.resume::<reverie::process::Output>();
            eprintln!(
                "REAL_RANDOM separate rescue elapsed_within_2s={} result={rescued:?}",
                Instant::now() < rescue
            );
            panic!("original completion was pending; rescue is not qualification");
        }
        assert!(monotonic_ns() < deadline);
        assert!(
            !log.1.load(Ordering::SeqCst),
            "log overflow invalidates observations"
        );
        let facts = facts.borrow();
        assert!(facts.released_after_timer && facts.complete);
        assert_eq!(facts.drop_count, 1);
        assert!(facts.retired_before_drop && !backing_path.exists());
        assert_eq!(
            text.matches("thread exit hook, deregistering from scheduler.")
                .count(),
            2
        );
        // Read through the production decoder: the writer states the run's
        // RCB identity in the `rcb_history` envelope around the record.
        let recording =
            detcore::preemptions::boundary_recording::Recording::read(&recording).unwrap();
        assert!(
            recording.identity().is_some(),
            "the recording states its RCB identity"
        );
        let record = recording.into_legacy("real_random recording").unwrap();
        assert_eq!(
            record.extract_all().len(),
            2,
            "actual initialized thread recordings"
        );
        if trace_diagnostics {
            assert!(
                text.contains("next two instruction bytes Err(EIO)"),
                "actual failed optional memory observation must run under TRACE"
            );
        }
        if fatal {
            let failure = result
                .unwrap_err()
                .downcast::<HermitPtraceFailure>()
                .unwrap();
            let primary = copy_failure(failure.failure());
            assert_eq!(primary.errno(), reverie::Errno::EPERM);
            assert!(primary.to_string().contains("omit --no-namespace"));
            assert_eq!(primary as *const _ as usize, facts.primary_address);
            assert_eq!(failure.failure().origin().pid.as_raw(), facts.root);
            assert_eq!(failure.failure().origin().phase, "ptrace syscall callback");
            assert!(
                failure.cleanup().scheduler.is_ok(),
                "{:?}",
                failure.cleanup().scheduler
            );
            assert!(
                failure.cleanup().preemption_recording.is_ok(),
                "{:?}",
                failure.cleanup().preemption_recording
            );
            eprintln!(
                "REAL_RANDOM_FAILED_G scheduler={:?} preemption_recording={:?} primary_address={} errno={:?}",
                failure.cleanup().scheduler,
                failure.cleanup().preemption_recording,
                facts.primary_address,
                primary.errno()
            );
            assert!(!failure.timeout_during_cleanup());
            assert!(failure.failure().secondary().is_empty());
            assert!(failure.callback_diagnostics().is_empty());
            assert!(
                failure
                    .failure()
                    .captured_prefix()
                    .unwrap()
                    .stdout()
                    .is_empty()
            );
            assert_eq!(mapping.field(4).load(Ordering::SeqCst), 0);
            assert!(!summary.exists());
            let inbound = format!("inbound syscall: {}(", operation.name());
            let tail = text.rsplit_once(&inbound).unwrap().1;
            let arguments = tail
                .lines()
                .next()
                .unwrap()
                .split_once(" DETLOG_RECORD=")
                .unwrap()
                .0;
            match operation {
                Operation::Getrandom => assert!(arguments.contains(", 7, 0)")),
                Operation::Readv => {
                    let (fd, vector_and_count) = arguments.split_once(", ").unwrap();
                    assert!(fd.parse::<i32>().unwrap() >= 0);
                    let (vector, count) = vector_and_count.split_once(", ").unwrap();
                    assert!(
                        usize::from_str_radix(vector.strip_prefix("0x").unwrap(), 16).unwrap() > 0
                    );
                    assert_eq!(count, "1) = ?");
                }
            }
            assert!(tail.contains("backend failure"));
            assert!(!tail.lines().any(|line| line.contains("finish syscall #")
                && line.contains(&format!("{}(", operation.name()))));
            assert!(
                !tail
                    .lines()
                    .any(|line| line.contains("[iobuf]") && line.contains(operation.name()))
            );
            for pid in [facts.root, facts.child] {
                assert!(tail.contains(&format!(
                    "guest terminated by signal tid={pid} pid={pid} signal=SIGKILL"
                )));
            }
            // A terminal ptrace wait may leave the natural parent's zombie.
            // Retain the same child pidfd for that separate actual wait.
            let fd = facts.child_fd.as_ref().unwrap();
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let observed = unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    fd.as_raw_fd() as u32,
                    &mut status,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                )
            };
            let wait_errno = if observed < 0 {
                std::io::Error::last_os_error().raw_os_error()
            } else {
                None
            };
            let proc_present = std::path::Path::new(&format!("/proc/{}", facts.child))
                .try_exists()
                .unwrap();
            eprintln!(
                "REAL_RANDOM_NATURAL_WAIT rc={observed} immediate_errno={wait_errno:?} pid={} code={} status={} proc_present={proc_present} original_pidfd_ready={}",
                unsafe { status.si_pid() },
                status.si_code,
                unsafe { status.si_status() },
                ready(fd)
            );
            if observed == 0 {
                assert_eq!(unsafe { status.si_pid() }, facts.child);
                assert_eq!(status.si_code, libc::CLD_KILLED);
                assert_eq!(unsafe { status.si_status() }, libc::SIGKILL);
                assert_eq!(
                    unsafe {
                        libc::waitid(
                            libc::P_PIDFD,
                            fd.as_raw_fd() as u32,
                            &mut status,
                            libc::WEXITED | libc::WNOHANG,
                        )
                    },
                    0
                );
                assert_eq!(unsafe { status.si_pid() }, facts.child);
            } else {
                // The original notifier may already be both ptracer and natural
                // parent after reparenting. ECHILD alone is never proof: require
                // the already sealed Complete/hooks/original pidfd evidence AND
                // actual absence. A present zombie must take the wait branch.
                assert_eq!(wait_errno, Some(libc::ECHILD));
                assert!(!proc_present && ready(fd));
            }
            assert!(
                !std::path::Path::new(&format!("/proc/{}", facts.child))
                    .try_exists()
                    .unwrap()
            );
        } else {
            let output = result.unwrap();
            assert_eq!(output.status, reverie::ExitStatus::Exited(0));
            assert_eq!(
                output.stdout,
                b"AFTER_RANDOM result=7 errno=0 sentinel=165\nAFTER_CHILD status=1792\n"
            );
            assert_eq!(mapping.field(4).load(Ordering::SeqCst), 1);
            assert!(summary.exists());
        }
        assert!(monotonic_ns() < deadline);
        eprintln!("REAL_RANDOM_PREDICATES fatal={fatal} all=true before_original_deadline=true");
    }
}

#[test]
fn real_random_copy_failure_retires_initialized_sibling_and_timer() {
    real_random::case(
        "real_random_copy_failure_retires_initialized_sibling_and_timer",
        true,
        false,
        real_random::Operation::Getrandom,
        // Worst run: re-measured loaded n=20 max 1.480 s (prior loaded
        // 1.300 s, light 0.470 s) -> 2.3 s.
        // Sources: loaded dh-74hbms-ccdcd578607, light dh-74hbms-c16418f641d, combined dh-74hbms-c3f8ae4dea3, re-measure dh-74hbms-c6bbd55ac68.
        Duration::from_millis(2300),
    );
}
#[test]
fn real_random_live_copy_preserves_sibling_and_timer_success() {
    real_random::case(
        "real_random_live_copy_preserves_sibling_and_timer_success",
        false,
        false,
        real_random::Operation::Getrandom,
        // Worst run: re-measured loaded n=20 max 1.690 s (prior loaded
        // 1.320 s, light 0.490 s) -> 2.6 s.
        // Sources: loaded dh-74hbms-ccdcd578607, light dh-74hbms-c16418f641d, combined dh-74hbms-c3f8ae4dea3, re-measure dh-74hbms-c6bbd55ac68.
        Duration::from_millis(2600),
    );
}

#[test]
fn real_random_copy_failure_with_trace_diagnostics() {
    real_random::case(
        "real_random_copy_failure_with_trace_diagnostics",
        true,
        true,
        real_random::Operation::Getrandom,
        // Worst run: re-measured loaded n=20 max 1.550 s (equals prior
        // loaded max; light 0.540 s) -> 2.4 s.
        // Sources: loaded dh-74hbms-ccdcd578607, light dh-74hbms-c16418f641d, combined dh-74hbms-c3f8ae4dea3, re-measure dh-74hbms-c6bbd55ac68.
        Duration::from_millis(2400),
    );
}

#[test]
fn real_random_readv_import_failure_retires_initialized_sibling_and_timer() {
    real_random::case(
        "real_random_readv_import_failure_retires_initialized_sibling_and_timer",
        true,
        false,
        real_random::Operation::Readv,
        // Worst run: re-measured loaded n=20 max 1.760 s (prior loaded
        // 1.460 s, light 0.510 s) -> 2.7 s.
        // Sources: loaded dh-74hbms-ccdcd578607, light dh-74hbms-c16418f641d, combined dh-74hbms-c3f8ae4dea3, re-measure dh-74hbms-c6bbd55ac68.
        Duration::from_millis(2700),
    );
}

#[test]
fn real_random_readv_live_import_preserves_sibling_and_timer_success() {
    real_random::case(
        "real_random_readv_live_import_preserves_sibling_and_timer_success",
        false,
        false,
        real_random::Operation::Readv,
        // Worst run: re-measured loaded n=20 max 1.910 s (prior loaded
        // 1.260 s, light 0.580 s), plus a pair run killed at the former
        // 1.9 s budget -> 2.9 s.
        // Sources: loaded dh-74hbms-ccdcd578607, light dh-74hbms-c16418f641d, combined dh-74hbms-c3f8ae4dea3, re-measure dh-74hbms-cb289d91ad5.
        Duration::from_millis(2900),
    );
}
