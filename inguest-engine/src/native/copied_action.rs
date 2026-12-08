//! The existing closed-copy policy used by the real provenance-checked native entry.
//! No Tool, registry, lifecycle admission or scheduler is constructed here.

use reverie::syscalls::Sysno;

/// One declarative list for every copied-syscall action. This macro
/// declares the Rust constants and, in tests, the complete inventory
/// used for the C/Rust comparison. Reserved actions may be unused by
/// the gate until a paired client handles them.
macro_rules! declare_copied_actions {
    ($(($name:ident, $value:literal)),* $(,)?) => {
        $(
            #[allow(dead_code)]
            pub(super) const $name: i32 = $value;
        )*
        #[cfg(test)]
        const ALL_COPIED_ACTIONS: &[(&str, i32)] = &[$((stringify!($name), $name)),*];
    };
}

declare_copied_actions!(
    (COPIED_ACTION_EXECUTE_NATIVELY, 0),
    (COPIED_ACTION_FAIL_CLOSED, 1),
    (COPIED_ACTION_REPORT_AND_EXECUTE, 2),
    (COPIED_ACTION_POLICY_REFUSAL, 3),
);

fn copied_child_flock_action(operation: Option<i32>) -> i32 {
    let Some(operation) = operation else {
        return -libc::ENOLCK;
    };
    let known_flags = libc::LOCK_SH | libc::LOCK_EX | libc::LOCK_UN | libc::LOCK_NB;
    let base = operation & !libc::LOCK_NB;
    let valid = operation & !known_flags == 0
        && matches!(base, libc::LOCK_SH | libc::LOCK_EX | libc::LOCK_UN);
    if !valid || base == libc::LOCK_UN || operation & libc::LOCK_NB != 0 {
        COPIED_ACTION_EXECUTE_NATIVELY
    } else {
        -libc::ENOLCK
    }
}

/// Whether a copied child's `fcntl` with these arguments sets or clears an OFD
/// lock (`F_OFD_SETLK`, `F_OFD_SETLKW`, whatever the lock type). Missing
/// arguments count as a change, so the strict refusal fails closed.
fn copied_child_fcntl_changes_ofd_lock(args: *const u64) -> bool {
    if args.is_null() {
        return true;
    }
    // SAFETY: Reverie's DYNAMORIO client passes its live six-element syscall
    // argument array for the duration of this callback.
    let command = unsafe { args.add(1).read() } as i32;
    matches!(command, libc::F_OFD_SETLK | libc::F_OFD_SETLKW)
}

/// Whether `sysno` reads the clock or a resource limit, which the DYNAMORIO client no
/// longer answers from a table of its own (Reverie A8 step 2) and which a copied
/// child cannot take to Detcore. A relative `clock_nanosleep` on a wall or
/// monotonic clock only waits and reads nothing; the client's table passed it
/// to the kernel too, so it is not counted here.
fn copied_child_reads_clock_or_limit(sysno: Sysno, args: *const u64) -> bool {
    match sysno {
        Sysno::clock_gettime
        | Sysno::clock_getres
        | Sysno::clock_settime
        | Sysno::gettimeofday
        | Sysno::time
        | Sysno::getrlimit
        | Sysno::setrlimit
        | Sysno::prlimit64 => true,
        Sysno::clock_nanosleep => {
            if args.is_null() {
                return true;
            }
            // SAFETY: Reverie's DYNAMORIO client passes its live six-element syscall
            // argument array for the duration of this callback.
            let (clock, flags) = unsafe { (args.read() as i32, args.add(1).read() as i32) };
            let cpu_clock = clock < 0
                || clock == libc::CLOCK_PROCESS_CPUTIME_ID
                || clock == libc::CLOCK_THREAD_CPUTIME_ID;
            flags != 0 || cpu_clock
        }
        _ => false,
    }
}

/// The descriptor a call that reads a file's bytes reads from, from its
/// argument array: `read`, `readv`, `pread64`, `preadv` and `preadv2` read
/// their first argument, `sendfile` its second, and `splice` and
/// `copy_file_range` their first (the input descriptor; procfs's sysctl
/// files implement `splice_read`). `None` for every other call, and for a
/// missing array. `tee` and `vmsplice` move only pipe buffers.
fn copied_child_read_descriptor(sysno: Sysno, args: *const u64) -> Option<i32> {
    let index = match sysno {
        Sysno::read | Sysno::readv | Sysno::pread64 | Sysno::preadv | Sysno::preadv2 => 0,
        Sysno::sendfile => 1,
        Sysno::splice | Sysno::copy_file_range => 0,
        _ => return None,
    };
    if args.is_null() {
        return None;
    }
    // SAFETY: Reverie's DYNAMORIO client passes its live six-element syscall
    // argument array for the duration of this callback.
    Some(unsafe { args.add(index).read() } as i32)
}

/// procfs's `statfs` magic number (`PROC_SUPER_MAGIC`).
const PROC_SUPER_MAGIC: i64 = 0x9fa0;

/// Whether descriptor `fd` is a procfs `sys/kernel/hostname` or
/// `sys/kernel/domainname`, wherever that procfs is mounted: the kernel's
/// link for it ends with that path, and `fstatfs` says procfs. Raw calls on
/// stack buffers only, as everything this gate runs in a copied child. A
/// descriptor either call fails for is not one.
fn copied_child_descriptor_is_uts_name_file(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut path = [0_u8; 32];
    let prefix = b"/proc/self/fd/";
    path[..prefix.len()].copy_from_slice(prefix);
    let mut digits = [0_u8; 10];
    let mut count = 0;
    let mut value = fd as u32;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for index in 0..count {
        path[prefix.len() + index] = digits[count - 1 - index];
    }
    let mut target = [0_u8; 256];
    // SAFETY: a NUL-terminated path and a writable buffer, both on this
    // stack for the duration of the call.
    let length = unsafe {
        libc::syscall(
            libc::SYS_readlinkat,
            libc::AT_FDCWD,
            path.as_ptr(),
            target.as_mut_ptr(),
            target.len(),
        )
    };
    if length <= 0 || length as usize >= target.len() {
        return false;
    }
    let link = &target[..length as usize];
    if !(link.ends_with(b"/sys/kernel/hostname") || link.ends_with(b"/sys/kernel/domainname")) {
        return false;
    }
    // SAFETY: a zeroed statfs on this stack, written by the kernel.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let status = unsafe { libc::syscall(libc::SYS_fstatfs, fd, &raw mut fs) };
    status == 0 && fs.f_type as i64 == PROC_SUPER_MAGIC
}

pub(super) unsafe fn copied_action(
    sysnum: i64,
    args: *const u64,
    strict: bool,
    report_fd: i32,
    emit: fn(&[u8]),
) -> i32 {
    let sysno = Sysno::from(sysnum as i32);
    // Bash probes the foreground process group in a copied child before
    // running a background shell function. Hermit's captured stderr is not a
    // terminal, so the instrumented root observes ENOTTY for the same request.
    // Emulate that result instead of either exposing a host terminal's process
    // group or aborting an otherwise deterministic child.
    //
    // Every other ioctl remains fail-closed: copied children still cannot enter
    // the Rust Detcore Tool, and the ABI has no guest-memory channel for safely
    // handling socket timestamps or arbitrary device operations.
    if sysno == Sysno::ioctl && strict {
        let request = if args.is_null() {
            None
        } else {
            // SAFETY: Reverie's DYNAMORIO client passes its live six-element syscall
            // argument array for the duration of this callback.
            Some(unsafe { args.add(1).read() })
        };
        if request == Some(libc::TIOCGPGRP) {
            return -libc::ENOTTY;
        }
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // TODO-HUMAN-REVIEW(PR-981): Copied DYNAMORIO children cannot enter the Rust
    // Detcore Tool. Strict mode therefore fails closed for receive syscalls that
    // can expose native socket timestamps. Non-strict mode retained native
    // behavior until the descriptor-import arm below, which now answers
    // recvmsg and recvmmsg with EPERM there.
    // TODO-HUMAN-REVIEW(PR-972): readlink identity canonicalization also requires
    // Detcore mediation. This ABI has neither syscall arguments nor a memory
    // writer, so a copied child must fail closed rather than expose native
    // pipe/socket inode identities.
    // A copied pre-exec child has no Detcore Tool. Preserve kernel handling
    // for malformed operations, nonblocking locks, and unlock; only blocking
    // acquisitions can strand the child behind a parent that is waiting for it.
    if sysno == Sysno::flock {
        let operation = (!args.is_null()).then(|| unsafe { args.add(1).read() as i32 });
        return copied_child_flock_action(operation);
    }
    // The open family NEVER RUNS NATIVELY IN A COPIED CHILD. Outside that
    // window, Detcore's shared open handling serializes lookup, answers
    // rendered files from its model, coordinates blocking FIFO opens, and
    // reclassifies random devices. A copied pre-exec child cannot enter that
    // handling, so a native open/openat/creat would instead expose host
    // filesystem state and timing in exactly the posix_spawn and shell
    // redirection window. The refusal does not depend on the
    // unsupported-syscall policy: under the default fail-closed policy the
    // named policy refusal ends the isolated run; under the
    // --allow-unsupported-syscalls opt-out it answers EPERM without executing,
    // which posix_spawn and shells already handle as an ordinary file-action
    // failure. It is a policy refusal, not an unsupported-syscall result.
    let open_family_refusal: Option<&[u8]> = match sysno {
        Sysno::open => Some(
            b"detcore-dynamorio: policy refusal: refusing open in copied child: native execution would bypass Detcore's shared open handling\n",
        ),
        Sysno::openat => Some(
            b"detcore-dynamorio: policy refusal: refusing openat in copied child: native execution would bypass Detcore's shared open handling\n",
        ),
        Sysno::creat => Some(
            b"detcore-dynamorio: policy refusal: refusing creat in copied child: native execution would bypass Detcore's shared open handling\n",
        ),
        _ => None,
    };
    if let Some(refusal) = open_family_refusal {
        emit(refusal);
        return if strict {
            COPIED_ACTION_FAIL_CLOSED
        } else {
            -libc::EPERM
        };
    }
    // pidfd_getfd NEVER RUNS NATIVELY IN A COPIED CHILD because it is the one native
    // route by which a copied child can reach an open file description that
    // ANOTHER guest process holds a Detcore claim about. A sibling that took
    // LOCK_SH through Detcore holds a known mode for its description; a
    // copied child that duplicates that description with pidfd_getfd and
    // runs LOCK_UN natively (the flock arm above lets unlock through) makes
    // the sibling's claim stale, and its next refused blocking upgrade would
    // "restore" a lock it no longer holds. The instrumented root mediates
    // pidfd_getfd (self only); a copied child cannot enter that handler.
    // Evidence capture refuses this call too, but only in verify runs. The
    // protection does not depend on the unsupported-syscall policy: a stale
    // claim corrupts flock semantics (a "restored" lock the guest released),
    // not only determinism, and before copied children could be admitted
    // after a fork the up-front vfork guard, which is not policy-gated,
    // refused this shape under --allow-unsupported-syscalls too. Only the
    // form of the refusal follows the policy: the default fail-closed policy
    // ends the run by name; the --allow-unsupported-syscalls opt-out
    // answers EPERM without executing the call (the errno Linux gives when
    // ptrace access to the target is denied), as the root answers an
    // unserviceable call with an errno under that opt-out. Ending the run
    // there is not an option: a copied child's fail-closed exit under the
    // opt-out left the run hung (measured: the vfork parent stayed in
    // kernel_clone and the tree never ended). SCM_RIGHTS reception, the
    // other import route, is refused by the recvmsg arm below the same way.
    if sysno == Sysno::pidfd_getfd {
        emit(b"detcore-dynamorio: refusing pidfd_getfd in copied child: a native duplicate of another process's open file description could change a lock that process's Detcore state holds a claim about\n");
        return if strict {
            COPIED_ACTION_FAIL_CLOSED
        } else {
            -libc::EPERM
        };
    }
    // An OFD lock change NEVER RUNS NATIVELY IN A COPIED CHILD because the
    // `/proc/locks` ledger in Detcore's global state records which OFD locks
    // each description holds, and a copied child's native F_OFD_SETLK or
    // F_OFD_SETLKW (an unlock included) changes the kernel's lock without
    // updating that record. An OFD row prints owner -1 in every PID
    // namespace, and the ledger keeps such a row by field match, so a stale
    // entry admits a host process's identical lock into the guest's
    // /proc/locks. The parent's up-front OFD vfork guard cannot see a lock a
    // sibling took through its own split copy of the description's model, so
    // the refusal belongs at the call. F_OFD_GETLK changes nothing and stays
    // native, as in the root, where it also sees host locks. POSIX
    // F_SETLK/F_SETLKW stay native: POSIX rows are not in the ledger (it
    // keeps OFD and flock rows only) and are kept by their owner pid, and
    // Detcore caches no POSIX lock state. The protection does not depend on
    // the unsupported-syscall policy, for the reason the pidfd_getfd arm
    // gives: the up-front OFD and flock vfork guards it stands in for are not
    // policy-gated. Under the --allow-unsupported-syscalls opt-out the call
    // is answered ENOLCK without executing, as a copied child's blocking
    // flock is (`copied_child_flock_action`), so the kernel's lock and the
    // ledger's record stay in agreement.
    if sysno == Sysno::fcntl && copied_child_fcntl_changes_ofd_lock(args) {
        emit(b"detcore-dynamorio: refusing fcntl F_OFD_SETLK/F_OFD_SETLKW in copied child: a native OFD lock change would leave the /proc/locks ledger's record of that description stale\n");
        return if strict {
            COPIED_ACTION_FAIL_CLOSED
        } else {
            -libc::ENOLCK
        };
    }
    // recvmsg and recvmmsg NEVER RUN NATIVELY IN A COPIED CHILD, under any
    // policy, because an SCM_RIGHTS message is the other native route by
    // which a copied child can import an open file description another guest
    // process holds a Detcore claim about. A sibling's promoted description
    // (OpenFileState::Shared) keeps its canonical known mode across the
    // sender's sendmsg; a copied child that receives it and runs LOCK_UN
    // natively makes that claim stale, as with pidfd_getfd above. Whether a
    // call carries a control buffer cannot be told here: the msghdr is guest
    // memory and this ABI has no reader (a fault in the runtime would take
    // the place of the guest's EFAULT), so every call is refused, including
    // one without a control buffer that would import nothing. Strict
    // execution already refused both for native socket timestamps. Under the
    // default fail-closed policy the run ends by name; under the
    // --allow-unsupported-syscalls opt-out the call answers EPERM without
    // executing (a security module can refuse a receive with it), for the
    // reason the pidfd_getfd arm gives.
    if matches!(sysno, Sysno::recvmsg | Sysno::recvmmsg) {
        emit(b"detcore-dynamorio: refusing recvmsg/recvmmsg in copied child: an SCM_RIGHTS message could import an open file description another process's Detcore state holds a claim about\n");
        return if strict {
            COPIED_ACTION_FAIL_CLOSED
        } else {
            -libc::EPERM
        };
    }
    if matches!(sysno, Sysno::readlink | Sysno::readlinkat) && strict {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // setpgid FAILS CLOSED IN STRICT MODE BECAUSE THE COPIED CHILD CAN PERFORM
    // IT BUT CANNOT RECORD IT.
    //
    // `handle_setpgid` in the instrumented root does two things: it injects the
    // call, so the KERNEL really moves the process group, and then it mirrors
    // that move into Detcore's model with `set_process_group`, "so
    // group-selecting waits do not consult host /proc state". A copied child has
    // no Detcore Tool, so it performs the first half and silently skips the
    // second: the kernel's process groups and Detcore's model diverge, and the
    // next `wait` with a negative pgid selects against a model that is now
    // wrong. That is the machinery hermit#bc9d178 reclassified setpgid to
    // determinize in the first place.
    //
    // ⚠️ AND A FIXED ERRNO IS THE WRONG SHAPE HERE, WHICH IS WHY THIS IS NOT
    // `-EPERM`. The ioctl arm above emulates ENOTTY because the instrumented
    // root observes ENOTTY too -- that is faithful. The root observes setpgid
    // SUCCEEDING, so no errno we return is faithful, and the choice is between
    // two divergences. EPERM is the quiet one: setpgid's return is widely
    // ignored, so a child would carry on believing it leads a process group it
    // does not lead. Failing closed is the loud one, and a wrong answer about
    // process-group identity is worse than no answer.
    //
    // Strict-only, matching the receive/readlink arms directly above: non-strict
    // copied children keep native behaviour, and only strict execution -- which
    // is where determinism is actually claimed -- refuses.
    if sysno == Sysno::setpgid && strict {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // getpgrp, getpgid and getsid FAIL CLOSED IN STRICT MODE BECAUSE THE
    // KERNEL'S ANSWER IS NOT DETCORE'S.
    //
    // The instrumented root is answered from Detcore's model (slice B3a-4c of
    // https://github.com/rrnewton/hermit/issues/4266): a group or session
    // inherited from outside the container's PID namespace reads 0, as Linux
    // shows it. In a copied child the call would run natively, and the kernel
    // answers for the process group the DYNAMORIO launcher made for the run, whose
    // id is the root's pid. A child would read a different group from its
    // parent's. As with setpgid above, no fixed errno is faithful (the root's
    // calls succeed), and a wrong answer about process-group identity is
    // worse than no answer.
    if matches!(sysno, Sysno::getpgrp | Sysno::getpgid | Sysno::getsid) && strict {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // Detcore answers ordinary scheduling-policy queries with SCHED_OTHER.
    // A copied child cannot enter the Tool and may inherit a different native
    // policy. Refuse that strict escape without inventing a second answer.
    if sysno == Sysno::sched_getscheduler && strict {
        // The emitter is installed before READY and inherited by copied
        // children. Use its raw write path, without an allocating/locking
        // stderr fallback on the copied runtime stack.
        emit(b"detcore-dynamorio: unsupported syscall sched_getscheduler (145) in copied child\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // Ordinary scheduler parameters are written by Detcore's shared Tool.
    // A copied child cannot enter that Tool or write its modeled output through
    // this ABI. Refuse the strict escape without a second parameter policy.
    if sysno == Sysno::sched_getparam && strict {
        emit(b"detcore-dynamorio: unsupported syscall sched_getparam (143) in copied child\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // Detcore's shared Tool owns affinity masks. A copied child cannot
    // enter that Tool to write its modeled CPU set; refuse the strict native
    // escape without installing another affinity policy here.
    if sysno == Sysno::sched_getaffinity && strict {
        emit(b"detcore-dynamorio: unsupported syscall sched_getaffinity (204) in copied child\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // Ordinary priority queries belong to Detcore's shared policy. A copied
    // child cannot enter that Tool, so strict execution must refuse the native
    // answer rather than install a second priority model here.
    if sysno == Sysno::getpriority && strict {
        emit(b"detcore-dynamorio: unsupported syscall getpriority (140) in copied child\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // A copied child's clock and resource-limit reads have no deterministic
    // answer here: the DYNAMORIO client keeps no table of its own any more, and
    // Detcore, which answers them in the root and in forked children, cannot
    // be entered from a copied child. Strict mode refuses them by name rather
    // than let a vfork child read host time or host limits; non-strict keeps
    // native behaviour, as the arms above do.
    if strict && copied_child_reads_clock_or_limit(sysno, args) {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // uname FAILS CLOSED IN STRICT MODE BECAUSE DETCORE ANSWERS IT FROM ITS
    // RECORD, NOT THE KERNEL. The UTS namespace is Detcore's alone on every
    // backend: the root and forked children read the node and domain names
    // of their UTS namespace from Detcore's record, which a guest's unshare
    // or sethostname changes and the kernel never sees. A copied child
    // cannot enter Detcore, so its native uname would read the kernel's
    // names, its container's, where its parent reads the record's (cold
    // review of 98cefe1d, item 8 finding 2; the setters below were closed
    // before). No fixed errno is faithful, since uname succeeds in the
    // root. The same names in procfs: a copied child cannot open
    // sys/kernel/hostname or domainname (the open family never runs
    // natively here), but it can read a descriptor its parent opened, which
    // names the kernel's file, whose bytes Detcore replaces only in a call
    // it handles. Strict-only, as the reads of Detcore's state above. A splice
    // or copy_file_range from such a descriptor is named the same way, before
    // the zero-copy and copy refusals below would refuse it without a reason
    // (seat A review of 5a89de11, finding 8).
    if strict && detcore::is_detcore_kept_state_read_syscall(sysno) {
        emit(b"detcore-dynamorio: refusing uname in copied child: Detcore answers it from its record of the UTS namespace, which a copied child cannot reach\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    if strict
        && copied_child_read_descriptor(sysno, args)
            .is_some_and(copied_child_descriptor_is_uts_name_file)
    {
        emit(b"detcore-dynamorio: refusing a read of procfs sys/kernel/hostname or domainname in copied child: Detcore answers it from its record of the UTS namespace, which a copied child cannot reach\n");
        return COPIED_ACTION_FAIL_CLOSED;
    }
    if detcore::is_deterministically_refused_syscall(sysno)
        && (strict || !detcore::is_strict_only_deterministic_refusal_syscall(sysno))
    {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    // Detcore performs these on state it keeps itself (the UTS namespace's
    // host and domain names), which a copied child cannot reach: a native
    // call would change the kernel's names while uname answers from Detcore's
    // record. Fail closed under either policy, as the copied child did while
    // Detcore refused them with a fixed errno. (uname itself is refused above,
    // in strict mode.)
    if detcore::is_detcore_kept_state_syscall(sysno) {
        return COPIED_ACTION_FAIL_CLOSED;
    }
    if !detcore::is_unsupported_syscall(sysno) {
        return COPIED_ACTION_EXECUTE_NATIVELY;
    }
    if strict {
        COPIED_ACTION_FAIL_CLOSED
    } else {
        append_copied_syscall_record(sysnum, report_fd);
        COPIED_ACTION_EXECUTE_NATIVELY
    }
}

fn append_copied_syscall_record(sysnum: i64, report_fd: i32) {
    if report_fd == -1 {
        return;
    }
    let mut buffer = [0_u8; 24];
    let mut index = buffer.len() - 1;
    buffer[index] = b'\n';
    let mut value = sysnum as u64;
    loop {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    index -= 1;
    buffer[index] = b'@';
    let _ = unsafe {
        libc::write(
            report_fd,
            buffer[index..].as_ptr().cast(),
            buffer.len() - index,
        )
    };
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use super::*;

    // Test inputs for the same private gate; production obtains these only
    // from the admitted bootstrap policy. No callback/ready/Tool is fabricated.
    static COPIED_PANIC_ON_UNSUPPORTED: AtomicBool = AtomicBool::new(true);
    static COPIED_CHILD_POLICY_TEST_LOCK: Mutex<()> = Mutex::new(());
    static DIAGNOSTICS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    fn capture_diagnostic(bytes: &[u8]) {
        DIAGNOSTICS.lock().unwrap().extend_from_slice(bytes);
    }

    fn take_diagnostics() -> String {
        let bytes = std::mem::take(&mut *DIAGNOSTICS.lock().unwrap());
        String::from_utf8(bytes).unwrap()
    }

    fn run_c_compiler(header: &str, args: &[&str]) -> Result<std::process::Output, String> {
        use std::io::Write;
        use std::process::Command;
        use std::process::Stdio;

        let compiler = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let mut child = Command::new(&compiler)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("launch C compiler {:?}: {error}", compiler))?;
        child
            .stdin
            .take()
            .expect("piped C compiler stdin")
            .write_all(header.as_bytes())
            .map_err(|error| format!("write header to C compiler: {error}"))?;
        child
            .wait_with_output()
            .map_err(|error| format!("wait for C compiler: {error}"))
    }

    fn c_copied_actions_result(header: &str) -> Result<Vec<(String, String)>, String> {
        // First let the C compiler type-check the header so its
        // _Static_assert X-list/define ties are actually evaluated.
        // Preprocessing alone would not evaluate them. Then let the
        // preprocessor decide the effective macro set; this handles
        // conditionals, #undef, spaced directives and line splices
        // exactly as a C client sees them.
        let syntax = run_c_compiler(header, &["-std=c11", "-fsyntax-only", "-x", "c", "-"])?;
        if !syntax.status.success() {
            return Err(format!(
                "C compiler rejected header syntax with {}:\n{}",
                syntax.status,
                String::from_utf8_lossy(&syntax.stderr)
            ));
        }
        let output = run_c_compiler(header, &["-E", "-dM", "-x", "c", "-"])?;
        if !output.status.success() {
            return Err(format!(
                "C compiler rejected header with {}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let dump = String::from_utf8(output.stdout)
            .map_err(|error| format!("C macro dump was not UTF-8: {error}"))?;
        let mut actions: Vec<(String, String)> = dump
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("#define ")?;
                let (name_token, value) = rest.split_once(char::is_whitespace)?;
                let name = name_token.split('(').next()?.to_owned();
                if !name.starts_with("HERMIT_COPIED_ACTION_") {
                    return None;
                }
                let value = if name_token.contains('(') {
                    "<function-like macro>".to_owned()
                } else {
                    value.trim().to_owned()
                };
                Some((name, value))
            })
            .collect();
        actions.sort();
        Ok(actions)
    }

    fn c_copied_actions(header: &str) -> Vec<(String, String)> {
        c_copied_actions_result(header).expect("C compiler must accept the native header")
    }

    fn strip_rust_comments_and_literals(source: &str) -> String {
        let bytes = source.as_bytes();
        let mut stripped = Vec::with_capacity(bytes.len());
        let mut index = 0;
        let mut block_depth = 0usize;
        let mut in_line_comment = false;
        let mut in_string = false;
        let mut in_character = false;
        let mut raw_string_hashes: Option<usize> = None;
        let mut escaped = false;

        while index < bytes.len() {
            let byte = bytes[index];
            if in_line_comment {
                stripped.push(if byte == b'\n' { b'\n' } else { b' ' });
                if byte == b'\n' {
                    in_line_comment = false;
                }
                index += 1;
                continue;
            }
            if block_depth > 0 {
                if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    stripped.extend_from_slice(b"  ");
                    index += 2;
                    block_depth += 1;
                } else if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    stripped.extend_from_slice(b"  ");
                    index += 2;
                    block_depth -= 1;
                } else {
                    stripped.push(if byte == b'\n' { b'\n' } else { b' ' });
                    index += 1;
                }
                continue;
            }
            if let Some(hashes) = raw_string_hashes {
                if byte == b'"'
                    && bytes
                        .get(index + 1..index + 1 + hashes)
                        .is_some_and(|tail| tail.iter().all(|&b| b == b'#'))
                {
                    stripped.push(b'"');
                    stripped.extend(std::iter::repeat_n(b'#', hashes));
                    index += 1 + hashes;
                    raw_string_hashes = None;
                } else {
                    stripped.push(if byte == b'\n' { b'\n' } else { b' ' });
                    index += 1;
                }
                continue;
            }
            if in_string || in_character {
                let terminator = if in_string { b'"' } else { b'\'' };
                if escaped {
                    stripped.push(b' ');
                    escaped = false;
                } else if byte == b'\\' {
                    stripped.push(b' ');
                    escaped = true;
                } else if byte == terminator {
                    stripped.push(byte);
                    in_string = false;
                    in_character = false;
                } else {
                    stripped.push(if byte == b'\n' { b'\n' } else { b' ' });
                }
                index += 1;
                continue;
            }
            if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
                stripped.extend_from_slice(b"  ");
                index += 2;
                in_line_comment = true;
            } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                stripped.extend_from_slice(b"  ");
                index += 2;
                block_depth = 1;
            } else if byte == b'r'
                && (index == 0
                    || !(bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_'))
                && {
                    let mut end = index + 1;
                    while bytes.get(end) == Some(&b'#') {
                        end += 1;
                    }
                    bytes.get(end) == Some(&b'"')
                }
            {
                let hashes = bytes[index + 1..]
                    .iter()
                    .take_while(|&&b| b == b'#')
                    .count();
                stripped.push(b'r');
                stripped.extend(std::iter::repeat_n(b'#', hashes));
                stripped.push(b'"');
                index += 1 + hashes + 1;
                raw_string_hashes = Some(hashes);
            } else if byte == b'"' {
                stripped.push(byte);
                index += 1;
                in_string = true;
            } else if byte == b'\''
                && (bytes.get(index + 1) == Some(&b'\\')
                    || (bytes.get(index + 1).is_some_and(|&next| next != b'\'')
                        && bytes.get(index + 2) == Some(&b'\'')))
            {
                stripped.push(byte);
                index += 1;
                in_character = true;
            } else {
                stripped.push(byte);
                index += 1;
            }
        }

        String::from_utf8(stripped).unwrap()
    }

    fn find_rust_word(source: &str, word: &str) -> Option<usize> {
        let bytes = source.as_bytes();
        let needle = word.as_bytes();
        let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let mut start = 0;
        while let Some(offset) = source[start..].find(word) {
            let index = start + offset;
            let before_ok = index == 0 || !is_ident(bytes[index - 1]);
            let after = index + needle.len();
            let after_ok = bytes
                .get(after)
                .is_some_and(|&byte| byte.is_ascii_whitespace());
            if before_ok && after_ok {
                return Some(index);
            }
            start = index + needle.len();
        }
        None
    }

    fn rust_copied_actions() -> Vec<(String, String)> {
        // The inventory is generated by declare_copied_actions! from
        // the same list that declares the constants; it is not parsed
        // from source text or hand-maintained here.
        let mut actions: Vec<(String, String)> = ALL_COPIED_ACTIONS
            .iter()
            .map(|(name, value)| (format!("HERMIT_{name}"), value.to_string()))
            .collect();
        actions.sort();
        actions
    }

    fn forbidden_copied_action_declarations(source: &str) -> Vec<String> {
        // Narrow guard only: copied actions may be declared solely by
        // declare_copied_actions!. Reject any const/static copied-action
        // declaration elsewhere, including after the test module. This
        // does not derive the inventory or values.
        let stripped = strip_rust_comments_and_literals(source);
        let mut forbidden = Vec::new();
        let mut rest = stripped.as_str();
        while let Some((keyword, start)) = ["const", "static"]
            .into_iter()
            .filter_map(|keyword| find_rust_word(rest, keyword).map(|start| (keyword, start)))
            .min_by_key(|(_, start)| *start)
        {
            let after_keyword = &rest[start + keyword.len()..];
            let mut declaration = after_keyword.trim_start();
            let after_mut = (keyword == "static")
                .then_some(declaration)
                .and_then(|text| text.strip_prefix("mut"))
                .filter(|text| text.chars().next().is_some_and(char::is_whitespace));
            if let Some(after_mut) = after_mut {
                declaration = after_mut.trim_start();
            }
            if let Some(raw_declaration) = declaration.strip_prefix("r#") {
                declaration = raw_declaration;
            }
            if let Some(name) = declaration.strip_prefix("COPIED_ACTION_") {
                let ident_end = name
                    .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(name.len());
                forbidden.push(format!("COPIED_ACTION_{}", &name[..ident_end]));
            }
            rest = after_keyword;
        }
        forbidden.sort();
        forbidden
    }

    fn unknown_copied_action_identifiers(source: &str) -> Vec<String> {
        // Identifier inventory guard: after stripping comments and
        // literal contents, every COPIED_ACTION_* identifier in the
        // file must be one of the macro-generated actions. This also
        // catches actions introduced through another macro, whose
        // invocation names the identifier without a const/static
        // declaration in the source.
        let stripped = strip_rust_comments_and_literals(source);
        let known: Vec<String> = ALL_COPIED_ACTIONS
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect();
        let mut unknown = Vec::new();
        let bytes = stripped.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if !(bytes[index].is_ascii_alphabetic() || bytes[index] == b'_') {
                index += 1;
                continue;
            }
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let mut ident = &stripped[start..index];
            if ident == "r" && bytes.get(index) == Some(&b'#') {
                // Raw identifier: evaluate the following identifier.
                index += 1;
                let raw_start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                ident = &stripped[raw_start..index];
            }
            if ident.starts_with("COPIED_ACTION_") && !known.iter().any(|known| known == ident) {
                unknown.push(ident.to_owned());
            }
        }
        unknown.sort();
        unknown.dedup();
        unknown
    }

    #[test]
    fn copied_action_constants_match_native_header() {
        const HEADER: &str = include_str!("../../include/hermit-engine-native-v1.h");
        const RUST_SOURCE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/native/copied_action.rs"
        ));

        assert_eq!(COPIED_ACTION_EXECUTE_NATIVELY, 0);
        assert_eq!(COPIED_ACTION_FAIL_CLOSED, 1);
        assert_eq!(COPIED_ACTION_REPORT_AND_EXECUTE, 2);
        assert_eq!(COPIED_ACTION_POLICY_REFUSAL, 3);
        assert_ne!(COPIED_ACTION_POLICY_REFUSAL, COPIED_ACTION_FAIL_CLOSED);
        assert_ne!(COPIED_ACTION_POLICY_REFUSAL, COPIED_ACTION_EXECUTE_NATIVELY);
        assert_ne!(
            COPIED_ACTION_POLICY_REFUSAL,
            COPIED_ACTION_REPORT_AND_EXECUTE
        );

        // The cross-check is bidirectional: the complete effective
        // HERMIT_COPIED_ACTION_* set from the C preprocessor must
        // equal the macro-generated Rust set, with no extras in
        // either direction.
        let expected_actions: Vec<(String, String)> = [
            ("HERMIT_COPIED_ACTION_EXECUTE_NATIVELY", "0"),
            ("HERMIT_COPIED_ACTION_FAIL_CLOSED", "1"),
            ("HERMIT_COPIED_ACTION_POLICY_REFUSAL", "3"),
            ("HERMIT_COPIED_ACTION_REPORT_AND_EXECUTE", "2"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        assert_eq!(rust_copied_actions(), expected_actions);
        assert_eq!(c_copied_actions(HEADER), rust_copied_actions());
        let extra_action = format!("{HEADER}\n#define HERMIT_COPIED_ACTION_FUTURE 4\n");
        assert_ne!(
            c_copied_actions_result(&extra_action),
            Ok(expected_actions.clone())
        );
        let commented_extra = format!("/* #define HERMIT_COPIED_ACTION_FUTURE 4 */\n{HEADER}");
        assert_eq!(c_copied_actions(&commented_extra), expected_actions);

        // Negative controls: the C preprocessor decides effective
        // values, so complete-token changes, conflicts and inactive
        // commented text follow C semantics rather than this test's
        // textual expectations.
        let policy_name = "HERMIT_COPIED_ACTION_POLICY_REFUSAL";
        let exact = format!("#define {policy_name} 3");
        for mutant_value in ["30", "31", "4"] {
            let mutant =
                HEADER.replacen(&exact, &format!("#define {policy_name} {mutant_value}"), 1);
            assert_ne!(
                c_copied_actions_result(&mutant),
                Ok(expected_actions.clone()),
                "C mutant {mutant_value} must not equal the Rust copied-action set"
            );
        }
        let x_list_only_mutant = HEADER.replacen(
            "X(HERMIT_COPIED_ACTION_POLICY_REFUSAL, 3)",
            "X(HERMIT_COPIED_ACTION_POLICY_REFUSAL, 30)",
            1,
        );
        assert_ne!(
            c_copied_actions_result(&x_list_only_mutant),
            Ok(expected_actions.clone()),
            "C syntax check must evaluate the X-list static assertions"
        );
        let fail_closed_mutant = HEADER.replacen(
            "#define HERMIT_COPIED_ACTION_FAIL_CLOSED 1",
            "#define HERMIT_COPIED_ACTION_FAIL_CLOSED 10",
            1,
        );
        assert_ne!(
            c_copied_actions_result(&fail_closed_mutant),
            Ok(expected_actions.clone())
        );
        let decoys =
            format!("/* #define {policy_name} 30 */\n{HEADER}\n// #define {policy_name} 4\n");
        assert_eq!(c_copied_actions(&decoys), expected_actions);
        let conflict = format!("{HEADER}\n#define {policy_name} 4\n");
        assert_ne!(
            c_copied_actions_result(&conflict),
            Ok(expected_actions.clone())
        );

        // The preprocessor likewise decides spaced directives,
        // #undef/redefine, conditionals and line splices.
        let spaced_extra = format!("{HEADER}\n# define HERMIT_COPIED_ACTION_FUTURE 4\n");
        assert_ne!(
            c_copied_actions_result(&spaced_extra),
            Ok(expected_actions.clone())
        );
        let undef_redefine = format!("{HEADER}\n#undef {policy_name}\n# define {policy_name} 30\n");
        assert_ne!(
            c_copied_actions_result(&undef_redefine),
            Ok(expected_actions.clone())
        );
        let conditional_define = HEADER.replacen(&exact, &format!("#if 0\n{exact}\n#endif"), 1);
        assert_ne!(
            c_copied_actions_result(&conditional_define),
            Ok(expected_actions.clone())
        );
        let spliced_extra = format!("{HEADER}\n#define HERMIT_COPIED_\\\nACTION_FUTURE 4\n");
        assert_ne!(
            c_copied_actions_result(&spliced_extra),
            Ok(expected_actions.clone())
        );

        // Copied actions may be declared only by the declarative
        // macro. This guard rejects out-of-macro const/static
        // declarations anywhere in the file, including after the
        // test module; it does not derive the inventory.
        assert!(forbidden_copied_action_declarations(RUST_SOURCE).is_empty());
        assert!(unknown_copied_action_identifiers(RUST_SOURCE).is_empty());
        let other_macro_extra = format!(
            "macro_rules! declare_other_action {{ ($name:ident) => {{ pub(super) const $name: i32 = 4; }}; }}\ndeclare_other_action!(COPIED_ACTION_FUTURE);\n{RUST_SOURCE}"
        );
        assert_eq!(
            unknown_copied_action_identifiers(&other_macro_extra),
            vec!["COPIED_ACTION_FUTURE".to_owned()]
        );
        for rust_extra in [
            format!("pub(super) const COPIED_ACTION_FUTURE: i32 = 4;\n{RUST_SOURCE}"),
            format!("pub(super) static\tCOPIED_ACTION_FUTURE: i32 = 4;\n{RUST_SOURCE}"),
            format!("pub(super) static mut COPIED_ACTION_FUTURE: i32 = 4;\n{RUST_SOURCE}"),
            format!("pub(super) const r#COPIED_ACTION_FUTURE: i32 = 4;\n{RUST_SOURCE}"),
            format!(
                "/*\n#[cfg(test)]\n*/\npub(super) const COPIED_ACTION_FUTURE: i32 = 4;\n{RUST_SOURCE}"
            ),
            format!("{RUST_SOURCE}\npub(super) const COPIED_ACTION_FUTURE: i32 = 4;\n"),
        ] {
            assert_eq!(
                forbidden_copied_action_declarations(&rust_extra),
                vec!["COPIED_ACTION_FUTURE".to_owned()]
            );
        }
        let normalized_header = HEADER
            .replace('*', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for contract in [
            "must handle it exactly as HERMIT_COPIED_ACTION_FAIL_CLOSED",
            "must neither execute the guest syscall nor answer it with an errno",
            "these values are not hermit_native_answer_v1.action",
        ] {
            assert!(
                normalized_header.contains(contract),
                "header must state copied-action contract: {contract}"
            );
        }
    }

    unsafe fn copied_gate_for_test(sysnum: i64, args: *const u64) -> i32 {
        unsafe {
            copied_action(
                sysnum,
                args,
                COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire),
                -1,
                capture_diagnostic,
            )
        }
    }

    fn copied_child_action(sysnum: i64) -> i32 {
        copied_child_action_with_args(sysnum, [0; 6])
    }

    fn copied_child_action_with_args(sysnum: i64, args: [u64; 6]) -> i32 {
        // SAFETY: The real gate reads this live six-word argument array only
        // for this synchronous invocation, exactly as the native owner does.
        unsafe { copied_gate_for_test(sysnum, args.as_ptr()) }
    }

    const ACKNOWLEDGED_STRICT_COPIED_CHILD_ESCAPES: &[&str] = &[
        "accept",
        "accept4",
        "adjtimex",
        "alarm",
        "arch_prctl",
        "bind",
        "chown",
        "clock_adjtime",
        "clock_nanosleep",
        "clone",
        "clone3",
        "close",
        "close_range",
        "connect",
        "dup",
        "dup2",
        "dup3",
        "epoll_create",
        "epoll_create1",
        "epoll_ctl",
        "epoll_pwait",
        "epoll_pwait2",
        "epoll_wait",
        "epoll_wait_old",
        "eventfd",
        "eventfd2",
        "execve",
        "execveat",
        "exit",
        "exit_group",
        "fadvise64",
        "fchown",
        "fchownat",
        "fcntl",
        "flock",
        "fork",
        "fstat",
        "fstatfs",
        "futex",
        "getcpu",
        "getdents",
        "getdents64",
        "getegid",
        "geteuid",
        "getgid",
        "getitimer",
        "getpeername",
        "getpid",
        "getrandom",
        "getresgid",
        "getresuid",
        "getrusage",
        "getsockname",
        "getsockopt",
        "gettid",
        "getuid",
        "inotify_add_watch",
        "inotify_init",
        "inotify_init1",
        "inotify_rm_watch",
        "ioprio_get",
        "ioprio_set",
        "kill",
        "lchown",
        "listen",
        "lseek",
        "lstat",
        "madvise",
        "membarrier",
        "memfd_create",
        "mincore",
        "mmap",
        "mremap",
        "munmap",
        "nanosleep",
        "newfstatat",
        "pause",
        "pidfd_open",
        "pidfd_send_signal",
        "pipe",
        "pipe2",
        "poll",
        "ppoll",
        "prctl",
        "pread64",
        "preadv",
        "preadv2",
        "process_madvise",
        "pselect6",
        "pwrite64",
        "pwritev",
        "pwritev2",
        "read",
        "readv",
        "recvfrom",
        "rt_sigaction",
        "rt_sigpending",
        "rt_sigprocmask",
        "rt_sigqueueinfo",
        "rt_sigsuspend",
        "rt_sigtimedwait",
        "rt_tgsigqueueinfo",
        "sched_getattr",
        "sched_rr_get_interval",
        "sched_setaffinity",
        "sched_setattr",
        "sched_setparam",
        "sched_setscheduler",
        "sched_yield",
        "seccomp",
        "select",
        "sendfile",
        "sendmmsg",
        "sendmsg",
        "sendto",
        "setfsgid",
        "setfsuid",
        "setgid",
        "setgroups",
        "setitimer",
        "setpriority",
        "setregid",
        "setresgid",
        "setresuid",
        "setreuid",
        "setsid",
        "setsockopt",
        "setuid",
        "shutdown",
        "signalfd",
        "signalfd4",
        "socket",
        "socketpair",
        "stat",
        "statfs",
        "statx",
        "sysinfo",
        "syslog",
        "tgkill",
        "timer_create",
        "timer_delete",
        "timer_getoverrun",
        "timer_gettime",
        "timer_settime",
        "timerfd_create",
        "timerfd_gettime",
        "timerfd_settime",
        "times",
        "tkill",
        "userfaultfd",
        "utime",
        "utimensat",
        "utimes",
        "vfork",
        "wait4",
        "waitid",
        "write",
        "writev",
    ];

    #[test]
    fn copied_child_disposition_of_the_covered_reviewer_findings() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        COPIED_PANIC_ON_UNSUPPORTED.store(true, Ordering::Release);

        // Refused before reaching the host.
        for sysno in [Sysno::perf_event_open, Sysno::remap_file_pages] {
            assert!(detcore::is_determinized_syscall(sysno));
            assert_eq!(
                copied_child_action(sysno.id() as i64),
                1,
                "{sysno} must not reach the host from a strict copied child"
            );
        }

        // Still diverging: emulated on the ptrace path, native here.
        for sysno in [Sysno::ioprio_get, Sysno::ioprio_set] {
            assert!(detcore::is_determinized_syscall(sysno));
            assert!(!detcore::is_deterministically_refused_syscall(sysno));
            assert_eq!(
                copied_child_action(sysno.id() as i64),
                0,
                "{sysno} disposition changed; update this test and issue #1793"
            );
        }

        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_open_family_under_every_policy() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);

        for sysno in [Sysno::open, Sysno::openat, Sysno::creat] {
            assert!(detcore::is_determinized_syscall(sysno));
        }

        for (strict, expected) in [(true, 1), (false, -libc::EPERM)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            for sysno in [Sysno::open, Sysno::openat, Sysno::creat] {
                let _ = take_diagnostics();
                assert_eq!(
                    copied_child_action(sysno.id() as i64),
                    expected,
                    "{sysno} in a copied child, strict={strict}"
                );
                let diagnostic = take_diagnostics();
                assert!(
                    diagnostic
                        .contains(&format!("policy refusal: refusing {sysno} in copied child")),
                    "{sysno} diagnostic must name the policy refusal: {diagnostic:?}"
                );
                assert!(
                    !diagnostic.contains("unsupported syscall"),
                    "{sysno} must not be reported as unsupported: {diagnostic:?}"
                );
            }

            let _ = take_diagnostics();
            assert_eq!(
                copied_child_action(Sysno::getpid.id() as i64),
                0,
                "ordinary syscall in a copied child, strict={strict}"
            );
            assert!(take_diagnostics().is_empty());
        }

        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    /// uname fails closed in a strict copied child: Detcore answers it from
    /// its record of the UTS namespace, which a copied child cannot reach,
    /// and a native uname would read the kernel's names, which a guest
    /// never changes (cold review of 98cefe1d, item 8 finding 2). Non-strict
    /// keeps native behaviour, as for the other reads of Detcore's state.
    #[test]
    fn copied_child_refuses_uname_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        assert!(detcore::is_determinized_syscall(Sysno::uname));
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            let _ = take_diagnostics();
            assert_eq!(
                copied_child_action(Sysno::uname.id() as i64),
                expected,
                "uname in a copied child, strict={strict}"
            );
            let diagnostic = take_diagnostics();
            assert_eq!(
                diagnostic.contains("refusing uname in copied child"),
                strict,
                "strict={strict}: {diagnostic:?}"
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    /// A strict copied child cannot open procfs's sys/kernel/hostname or
    /// domainname, but it can read a descriptor for one its parent opened,
    /// which names the kernel's file: such a read fails closed, through
    /// read, readv, pread64, preadv, preadv2 and sendfile, while a read of
    /// any other descriptor stays native. A descriptor the call does not
    /// name (here the test's standard input in a copied read's first
    /// argument slot) is not one either.
    #[test]
    fn copied_child_refuses_a_read_of_a_uts_name_file_in_strict_mode() {
        use std::os::fd::AsRawFd;
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        let hostname = std::fs::File::open("/proc/sys/kernel/hostname").unwrap();
        let domainname = std::fs::File::open("/proc/sys/kernel/domainname").unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        let ostype = std::fs::File::open("/proc/sys/kernel/ostype").unwrap();
        let reads = [
            (Sysno::read, 0),
            (Sysno::readv, 0),
            (Sysno::pread64, 0),
            (Sysno::preadv, 0),
            (Sysno::preadv2, 0),
            (Sysno::sendfile, 1),
        ];
        for (strict, refused) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            for (sysno, slot) in reads {
                for (file, expected) in [
                    (&hostname, refused),
                    (&domainname, refused),
                    (&null, 0),
                    (&ostype, 0),
                ] {
                    let mut args = [u64::MAX; 6];
                    args[slot] = file.as_raw_fd() as u64;
                    let _ = take_diagnostics();
                    assert_eq!(
                        copied_child_action_with_args(sysno.id() as i64, args),
                        expected,
                        "{sysno} of descriptor {} in a copied child, strict={strict}",
                        file.as_raw_fd()
                    );
                    assert_eq!(
                        take_diagnostics().contains("refusing a read of procfs"),
                        expected == 1,
                        "{sysno}, strict={strict}"
                    );
                }
            }
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    /// A splice or copy_file_range out of a descriptor its parent opened on
    /// procfs's sys/kernel/hostname or domainname is refused in a strict
    /// copied child with the same named diagnostic as a read of it: procfs's
    /// sysctl files implement splice_read, so the call would move the kernel's
    /// name into a pipe or file. Of any other descriptor, both stay refused as
    /// before (the zero-copy pipe refusal and the copy refusal), with no
    /// such diagnostic. Non-strict: a splice runs natively, as a read does,
    /// and copy_file_range stays refused under either policy.
    #[test]
    fn copied_child_names_a_splice_or_copy_of_a_uts_name_file_in_strict_mode() {
        use std::os::fd::AsRawFd;
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        let hostname = std::fs::File::open("/proc/sys/kernel/hostname").unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        for (strict, sysno, file, expected, named) in [
            (true, Sysno::splice, &hostname, 1, true),
            (true, Sysno::copy_file_range, &hostname, 1, true),
            (true, Sysno::splice, &null, 1, false),
            (true, Sysno::copy_file_range, &null, 1, false),
            (false, Sysno::splice, &hostname, 0, false),
            (false, Sysno::copy_file_range, &hostname, 1, false),
        ] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            let mut args = [u64::MAX; 6];
            args[0] = file.as_raw_fd() as u64;
            let _ = take_diagnostics();
            assert_eq!(
                copied_child_action_with_args(sysno.id() as i64, args),
                expected,
                "{sysno} of descriptor {}, strict={strict}",
                file.as_raw_fd()
            );
            assert_eq!(
                take_diagnostics().contains("refusing a read of procfs"),
                named,
                "{sysno} of descriptor {}, strict={strict}",
                file.as_raw_fd()
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_group_and_session_getters_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            for sysno in [Sysno::getpgrp, Sysno::getpgid, Sysno::getsid] {
                assert!(detcore::is_determinized_syscall(sysno));
                assert_eq!(
                    copied_child_action(sysno.id() as i64),
                    expected,
                    "{sysno} in a copied child, strict={strict}"
                );
            }
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_scheduler_policy_queries_only_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        assert!(detcore::is_determinized_syscall(Sysno::sched_getscheduler));
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            assert_eq!(
                copied_child_action(Sysno::sched_getscheduler.id() as i64),
                expected,
                "sched_getscheduler in a copied child, strict={strict}"
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_scheduler_parameter_queries_only_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        assert!(detcore::is_determinized_syscall(Sysno::sched_getparam));
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            assert_eq!(
                copied_child_action(Sysno::sched_getparam.id() as i64),
                expected,
                "sched_getparam in a copied child, strict={strict}"
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_affinity_queries_only_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        assert!(detcore::is_determinized_syscall(Sysno::sched_getaffinity));
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            assert_eq!(
                copied_child_action(Sysno::sched_getaffinity.id() as i64),
                expected,
                "sched_getaffinity in a copied child, strict={strict}"
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_priority_queries_only_in_strict_mode() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        assert!(detcore::is_determinized_syscall(Sysno::getpriority));
        for (strict, expected) in [(true, 1), (false, 0)] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            assert_eq!(
                copied_child_action(Sysno::getpriority.id() as i64),
                expected,
                "getpriority in a copied child, strict={strict}"
            );
        }
        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn no_new_determinized_syscall_silently_escapes_the_copied_child() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);
        COPIED_PANIC_ON_UNSUPPORTED.store(true, Ordering::Release);

        let observed: Vec<String> = detcore::all_pinned_syscalls()
            .filter(|sysno| detcore::is_determinized_syscall(*sysno))
            .filter(|sysno| copied_child_action(sysno.id() as i64) == 0)
            .map(|sysno| sysno.to_string())
            .collect();

        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);

        let expected: Vec<String> = ACKNOWLEDGED_STRICT_COPIED_CHILD_ESCAPES
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let added: Vec<&String> = observed.iter().filter(|s| !expected.contains(s)).collect();
        let removed: Vec<&String> = expected.iter().filter(|s| !observed.contains(s)).collect();

        assert!(
            added.is_empty(),
            "these Determinized syscalls newly run NATIVELY in a strict copied child, \
             bypassing Detcore: {added:?}. Give each one a copied-child policy \
             (fixed errno or fail-closed), or add it to \
             ACKNOWLEDGED_STRICT_COPIED_CHILD_ESCAPES with a stated reason."
        );
        assert!(
            removed.is_empty(),
            "these syscalls no longer escape — remove them from \
             ACKNOWLEDGED_STRICT_COPIED_CHILD_ESCAPES so the register stays exact: {removed:?}"
        );
    }

    #[test]
    fn census_determinized_syscalls_reaching_the_copied_child_gate() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);

        for strict in [true, false] {
            COPIED_PANIC_ON_UNSUPPORTED.store(strict, Ordering::Release);
            let mut determinized = 0usize;
            let mut stopped = 0usize;
            let mut escaping: Vec<String> = Vec::new();
            for sysno in detcore::all_pinned_syscalls() {
                if !detcore::is_determinized_syscall(sysno) {
                    continue;
                }
                determinized += 1;
                if copied_child_action(sysno.id() as i64) == 0 {
                    escaping.push(sysno.to_string());
                } else {
                    stopped += 1;
                }
            }
            println!(
                "copied-child strict={strict}: {stopped}/{determinized} Determinized syscalls \
                 stopped before the host; {} run natively",
                escaping.len()
            );
            println!("  escaping: {}", escaping.join(" "));
        }

        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_refuses_keyring_syscalls_under_strict() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);

        // Strict (panic-on-unsupported): keyring syscalls are refused so the
        // copied child cannot mutate host keyrings or trigger request-key
        // upcalls. `1` tells the native client to exit the isolated runtime
        // tree (fail closed), matching the pre-848 Unsupported behavior.
        COPIED_PANIC_ON_UNSUPPORTED.store(true, Ordering::Release);
        assert_eq!(copied_child_action(libc::SYS_keyctl), 1);
        assert_eq!(copied_child_action(libc::SYS_add_key), 1);
        assert_eq!(copied_child_action(libc::SYS_request_key), 1);
        // A supported syscall still runs natively even under strict mode.
        assert_eq!(copied_child_action(libc::SYS_getpid), 0);

        // Non-strict: keyring syscalls fall through to native pass-through,
        // matching the root process's non-strict keyring behavior.
        COPIED_PANIC_ON_UNSUPPORTED.store(false, Ordering::Release);
        assert_eq!(copied_child_action(libc::SYS_keyctl), 0);
        assert_eq!(copied_child_action(libc::SYS_add_key), 0);
        assert_eq!(copied_child_action(libc::SYS_request_key), 0);

        COPIED_PANIC_ON_UNSUPPORTED.store(saved, Ordering::Release);
    }

    #[test]
    fn copied_child_gate_refuses_deterministic_refusal_families_in_strict() {
        let _guard = COPIED_CHILD_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The copied pre-exec child runs natively with no Detcore tool. Under
        // strict mode the gate must fail-close (return 1) not only for the
        // classic Unsupported set but for the full deterministic-refusal
        // boundary (splice/tee/vmsplice, perf_event_open, the keyring family),
        // otherwise strict guests execute those syscalls natively against the
        // host. Report fd is left at its -1 default so `append_copied_syscall_record`
        // is a no-op and the non-strict branch has no observable side effect.
        let previous = COPIED_PANIC_ON_UNSUPPORTED.load(Ordering::Acquire);

        // Every family member must be recognized by the shared predicate.
        for sysno in [
            Sysno::splice,
            Sysno::tee,
            Sysno::vmsplice,
            Sysno::perf_event_open,
            Sysno::keyctl,
            Sysno::add_key,
            Sysno::request_key,
        ] {
            assert!(
                detcore::is_deterministically_refused_syscall(sysno),
                "{sysno:?} should be in Detcore's deterministic-refusal boundary"
            );
        }

        // Strict: refused families and Unsupported syscalls fail-close (1);
        // ordinary passthrough syscalls continue natively (0).
        COPIED_PANIC_ON_UNSUPPORTED.store(true, Ordering::Release);
        for sysnum in [
            libc::SYS_splice,
            libc::SYS_tee,
            libc::SYS_vmsplice,
            libc::SYS_perf_event_open,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_ioctl,
            libc::SYS_recvmsg,
            libc::SYS_recvmmsg,
            libc::SYS_readlink,
            libc::SYS_readlinkat,
        ] {
            assert_eq!(
                copied_child_action(sysnum),
                1,
                "strict copied child must refuse syscall {sysnum}"
            );
        }
        let mut ioctl_args = [0; 6];
        ioctl_args[1] = libc::TIOCGPGRP;
        assert_eq!(
            copied_child_action_with_args(libc::SYS_ioctl, ioctl_args),
            -libc::ENOTTY,
            "TIOCGPGRP must receive the deterministic non-terminal result"
        );
        ioctl_args[1] = 0x8906; // SIOCGSTAMP_OLD
        assert_eq!(
            copied_child_action_with_args(libc::SYS_ioctl, ioctl_args),
            1,
            "socket timestamp ioctls must remain fail-closed"
        );
        // SAFETY: A null argument vector is an explicit fail-closed ABI test;
        // the callback checks it before dereferencing.
        assert_eq!(
            unsafe { copied_gate_for_test(libc::SYS_ioctl, std::ptr::null()) },
            1,
            "missing ioctl arguments must fail closed"
        );
        for sysnum in [libc::SYS_read, libc::SYS_write, libc::SYS_getpid] {
            assert_eq!(
                copied_child_action(sysnum),
                0,
                "strict copied child must allow ordinary syscall {sysnum}"
            );
        }

        // Non-strict: strict-only compatibility families continue natively,
        // while unconditional fixed-error families still fail closed because
        // the copied-child ABI cannot inject their deterministic errno.
        COPIED_PANIC_ON_UNSUPPORTED.store(false, Ordering::Release);
        for sysnum in [
            libc::SYS_splice,
            libc::SYS_keyctl,
            libc::SYS_ioctl,
            libc::SYS_read,
            libc::SYS_readlink,
            libc::SYS_readlinkat,
        ] {
            assert_eq!(
                copied_child_action(sysnum),
                0,
                "non-strict copied child must allow syscall {sysnum}"
            );
        }
        // recvmsg and recvmmsg never run natively in a copied child: an
        // SCM_RIGHTS message could import another process's description. Under
        // the non-strict policy the call does not run and answers EPERM.
        for sysnum in [libc::SYS_recvmsg, libc::SYS_recvmmsg] {
            assert_eq!(
                copied_child_action(sysnum),
                -libc::EPERM,
                "non-strict copied child must answer EPERM for syscall {sysnum}"
            );
        }
        for sysnum in [
            libc::SYS_perf_event_open,
            libc::SYS_openat2,
            libc::SYS_io_uring_setup,
        ] {
            assert_eq!(
                copied_child_action(sysnum),
                1,
                "unconditional refusal must fail closed for syscall {sysnum}"
            );
        }

        for operation in [libc::LOCK_SH, libc::LOCK_EX] {
            let mut args = [0; 6];
            args[1] = operation as u64;
            assert_eq!(
                copied_child_action_with_args(libc::SYS_flock, args),
                -libc::ENOLCK,
                "a copied child must not enter a blocking flock operation",
            );
        }
        for operation in [
            0,
            libc::LOCK_SH | libc::LOCK_EX,
            libc::LOCK_SH | libc::LOCK_NB,
            libc::LOCK_EX | libc::LOCK_NB,
            libc::LOCK_UN,
            libc::LOCK_UN | libc::LOCK_NB,
        ] {
            let mut args = [0; 6];
            args[1] = operation as u64;
            assert_eq!(
                copied_child_action_with_args(libc::SYS_flock, args),
                0,
                "operation {operation} must retain kernel validation or safe nonblocking behavior",
            );
        }
        assert_eq!(
            unsafe { copied_gate_for_test(libc::SYS_flock, std::ptr::null()) },
            -libc::ENOLCK,
            "missing copied-child flock arguments must fail closed",
        );

        COPIED_PANIC_ON_UNSUPPORTED.store(previous, Ordering::Release);
    }
}
