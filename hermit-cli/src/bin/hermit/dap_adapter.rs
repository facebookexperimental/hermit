/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Starting `hermit-dap`, the Debug Adapter Protocol adapter that is built
//! beside `hermit`, for `run --dap-listen` and `replay --dap-listen`.

use std::ffi::CString;
use std::io::Read;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use hermit::Context;
use hermit::Error;

/// How long a finished run waits for its adapter to end on its own, as it does
/// once the DAP client has seen the program exit and disconnected, before
/// stopping it.
const ADAPTER_EXIT_GRACE: Duration = Duration::from_secs(5);

/// The descriptor the adapter receives its listening socket on.
const LISTEN_FD: i32 = 3;

/// The `hermit-dap` beside this `hermit` executable.
pub fn hermit_dap_beside_hermit() -> Result<PathBuf, Error> {
    let adapter = std::env::current_exe()
        .context("Failed to locate hermit")?
        .with_file_name("hermit-dap");
    if !adapter.is_file() {
        anyhow::bail!(
            "--dap-listen needs hermit-dap beside hermit, and {} does not exist; \
             build it with `cargo build -p hermit-run --bin hermit --bin hermit-dap`",
            adapter.display()
        );
    }
    Ok(adapter)
}

/// The line that tells the user what a DAP client's attach request must name.
pub fn attach_hint(program: &Path, gdbserver_port: u16) -> String {
    format!(
        "its attach request needs \"program\": {:?} and \"target\": \"127.0.0.1:{gdbserver_port}\"",
        program.display().to_string()
    )
}

/// The environment variable that tells each `hermit replay --serve-only`
/// that hermit-dap's managed replay starts on `--gdbserver-port=0` where to
/// report the port the system picked: `PID:TOKEN` (see
/// [`dap_supervisor_socket_name`]). hermit-dap's replay extension sets it.
pub const REPLAY_REPORT_ENV: &str = "HERMIT_DAP_REPLAY_REPORT";

/// The abstract Unix socket that a process waiting for a gdbserver port
/// report holds: `hermit-dap-listen/PID/TOKEN`, PID the holder's process ID
/// and TOKEN random. The holder names PID and TOKEN, as `PID:TOKEN`, to the
/// process that reports: a supervising `hermit run --dap-listen` to its run,
/// and hermit-dap's managed replay to each `hermit replay --serve-only` it
/// starts ([`REPLAY_REPORT_ENV`]). The socket itself, unlike a passed
/// descriptor, survives a run's start (which closes every inherited
/// descriptor above 2), and nothing but its holder can make the kernel list
/// it.
pub fn dap_supervisor_socket_name(pid: u32, token: &str) -> String {
    format!("hermit-dap-listen/{pid}/{token}")
}

/// Reports `port`, the gdbserver port the system picked and this process
/// bound, to the holder of the socket that `owner`, the value of the
/// environment variable `variable` (`PID:TOKEN`), names (see
/// [`dap_supervisor_socket_name`]): the port in decimal, then the end of the
/// stream. The holder reads a report only from the process it started.
pub fn report_gdbserver_port(
    variable: &str,
    owner: &std::ffi::OsStr,
    port: u16,
) -> Result<(), Error> {
    use std::os::linux::net::SocketAddrExt;
    let (pid, token) = owner
        .to_str()
        .and_then(|owner| owner.split_once(':'))
        .and_then(|(pid, token)| Some((pid.parse::<u32>().ok()?, token)))
        .with_context(|| format!("{variable}={owner:?} names no socket to report to"))?;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(
        dap_supervisor_socket_name(pid, token).as_bytes(),
    )
    .context("Failed to name the socket to report the gdbserver port to")?;
    let mut stream = UnixStream::connect_addr(&address)
        .context("Failed to reach the process waiting for the gdbserver port")?;
    std::io::Write::write_all(&mut stream, port.to_string().as_bytes())
        .context("Failed to report the gdbserver port")
}

/// Binds `--dap-listen`'s `[HOST:]PORT` (`PORT` alone means loopback), so an
/// address that does not parse or cannot be listened on is refused here,
/// before the run starts, and the adapter is handed a socket already
/// listening.
pub fn bind(argument: &str) -> Result<TcpListener, Error> {
    let (host, port) = argument.rsplit_once(':').unwrap_or(("127.0.0.1", argument));
    let port: u16 = port.parse().map_err(|_| {
        anyhow::anyhow!("--dap-listen {argument:?} needs a port from 0 to 65535, as [HOST:]PORT")
    })?;
    anyhow::ensure!(
        !host.is_empty(),
        "--dap-listen {argument:?} needs a host before ':', or just a port"
    );
    let address = format!("{host}:{port}");
    TcpListener::bind(&address).map_err(|error| {
        anyhow::anyhow!(
            "--dap-listen cannot listen on {address}: {error}; pass another port, or port 0 \
             to let the system pick a free one"
        )
    })
}

/// `command` started so that it dies with this process: SIGKILL when this
/// process exits, armed before exec, and refused if this process had already
/// died before it was armed.
pub fn spawn_owned(command: &mut Command) -> std::io::Result<Child> {
    // SAFETY: getpid has no arguments; read before fork, compared after.
    let parent = unsafe { libc::getpid() };
    // SAFETY: only async-signal-safe calls (prctl, getppid) between fork and
    // exec; they touch no memory of the parent.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // A parent that died before the line above never sends the
            // signal: the child was already reparented. Notice that here.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Whether anything in this network namespace listens on TCP `port`, read
/// from /proc so as not to use up a gdbserver's one connection.
fn tcp_port_is_listening(port: u16) -> bool {
    let wanted = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|table| {
        std::fs::read_to_string(table).is_ok_and(|text| {
            text.lines().skip(1).any(|row| {
                let fields: Vec<&str> = row.split_whitespace().collect();
                fields.len() > 3 && fields[1].ends_with(&wanted) && fields[3] == "0A"
            })
        })
    })
}

/// How often [`supervise`] looks at its two children.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long a run that is being ended may take to exit after SIGTERM before
/// it is killed.
const RUN_STOP_GRACE: Duration = Duration::from_secs(10);

/// The process of `run` that its gdbserver serves: its one traced
/// descendant, which waits, stopped, for the debugger before it executes the
/// guest program, already inside the guest's namespaces.
fn traced_descendant(run: u32) -> Option<i32> {
    // Each process's parent, from /proc/PID/stat ("PID (COMM) STATE PPID ...").
    let parents: Vec<(i32, i32)> = std::fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| {
            let pid: i32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (_, rest) = stat.rsplit_once(") ")?;
            Some((pid, rest.split_whitespace().nth(1)?.parse().ok()?))
        })
        .collect();
    let mut family = vec![run as i32];
    let mut index = 0;
    while index < family.len() {
        let parent = family[index];
        family.extend(
            parents
                .iter()
                .filter(|(_, ppid)| *ppid == parent)
                .map(|(pid, _)| *pid),
        );
        index += 1;
    }
    let mut traced = family.into_iter().skip(1).filter(|pid| {
        std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("TracerPid:"))
                .is_some_and(|tracer| tracer.trim() != "0")
        })
    });
    let first = traced.next()?;
    traced.next().is_none().then_some(first)
}

/// `openat2(dir, path, flags, RESOLVE_IN_ROOT)`: `path` resolved as if `dir`
/// were the root, so absolute symbolic links and `..` stay inside it.
fn open_in_root(dir: &OwnedFd, path: &Path, flags: i32) -> std::io::Result<OwnedFd> {
    let relative = path.strip_prefix("/").unwrap_or(path);
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    let path = CString::new(relative.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `open_how` holds only integers, and zero is the value the
    // kernel requires of every field this call does not set.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: `path` is NUL-terminated, and `how` is an `open_how` of the
    // size passed. glibc has no wrapper for openat2.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            path.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// `path` with every symbolic link resolved as the guest whose root is `root`
/// sees it, the way exec resolves it: absolute links lead from that root.
fn canonical_in_root(root: &OwnedFd, path: &Path) -> std::io::Result<PathBuf> {
    let mut pending: std::collections::VecDeque<std::ffi::OsString> = path
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(component) = pending.pop_front() {
        match component.as_bytes() {
            b"/" | b"." => continue,
            b".." => {
                resolved.pop();
                continue;
            }
            _ => {}
        }
        let candidate = resolved.join(&component);
        let fd = open_in_root(root, &candidate, libc::O_PATH | libc::O_NOFOLLOW)?;
        let metadata = std::fs::File::from(fd.try_clone()?).metadata()?;
        if !metadata.file_type().is_symlink() {
            resolved = candidate;
            continue;
        }
        links += 1;
        if links > 40 {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        let mut target = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: an empty path reads the link `fd` itself names, which an
        // O_PATH | O_NOFOLLOW descriptor allows, into `target`'s bytes.
        let length = unsafe {
            libc::readlinkat(
                fd.as_raw_fd(),
                c"".as_ptr(),
                target.as_mut_ptr().cast(),
                target.len(),
            )
        };
        if length < 0 {
            return Err(std::io::Error::last_os_error());
        }
        target.truncate(length as usize);
        let target = PathBuf::from(std::ffi::OsString::from_vec(target));
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        for component in target.components().rev() {
            pending.push_front(component.as_os_str().to_owned());
        }
    }
    Ok(resolved)
}

/// Where the guest finds its program: a path it names (`Named`), or the
/// candidates of a `PATH` search, in order (`Search`), of which the guest runs
/// the first that is a regular file with an execute bit.
#[derive(Debug)]
pub enum GuestProgram {
    Named(PathBuf),
    Search(Vec<PathBuf>),
}

/// Whether `path`, followed as the guest sees it, is a regular file with an
/// execute bit: the test the run's own `PATH` search applies.
fn executable_in_root(root: &OwnedFd, path: &Path) -> bool {
    canonical_in_root(root, path)
        .and_then(|canonical| open_in_root(root, &canonical, libc::O_PATH))
        .and_then(|fd| std::fs::File::from(fd).metadata())
        .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
}

/// The host file a debugger must load for the program the guest of process
/// `guest_pid` is about to execute, `guest_program`, with `to_host` mapping a
/// guest path without symbolic links to the host file the run's mounts make
/// it. Both steps happen in the guest's own view, through its root: the
/// `PATH` search, so a mount that makes an earlier candidate executable
/// selects it there as it does for the guest, and the symbolic links of the
/// selected path. The answer is then checked: the file the guest opens there
/// must be that same host file (device and inode), readable, and an ELF
/// executable, since a debugger can load nothing else. Anything else is
/// refused with the reason, before any hint is given.
pub fn identify_debuggee(
    guest_pid: i32,
    guest_program: &GuestProgram,
    to_host: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<PathBuf, Error> {
    let root = std::fs::File::open(format!("/proc/{guest_pid}/root"))
        .map(OwnedFd::from)
        .with_context(|| format!("Failed to open the root of the guest's process {guest_pid}"))?;
    let guest_program = match guest_program {
        GuestProgram::Named(path) => path.as_path(),
        GuestProgram::Search(candidates) => candidates
            .iter()
            .find(|candidate| executable_in_root(&root, candidate))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "--dap-listen finds no executable among the guest's PATH candidates {:?}",
                    candidates
                )
            })?,
    };
    let canonical = canonical_in_root(&root, guest_program).with_context(|| {
        format!(
            "--dap-listen cannot follow {} through the guest's file system",
            guest_program.display()
        )
    })?;
    let host = to_host(&canonical).ok_or_else(|| {
        anyhow::anyhow!(
            "--dap-listen cannot tell the debugger which host file is the guest's {} ({}): \
             no mount of this run maps it to one",
            guest_program.display(),
            canonical.display()
        )
    })?;
    let guest_file = match open_in_root(&root, &canonical, libc::O_RDONLY) {
        Ok(fd) => std::fs::File::from(fd),
        Err(error) if error.raw_os_error() == Some(libc::EACCES) => anyhow::bail!(
            "--dap-listen cannot read {}, so a debugger could not load it either; \
             make it readable",
            guest_program.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "--dap-listen cannot open the guest's {}",
                    guest_program.display()
                )
            });
        }
    };
    let mut magic = [0u8; 4];
    let read = std::io::Read::read(&mut (&guest_file), &mut magic).unwrap_or(0);
    if magic.starts_with(b"#!") {
        anyhow::bail!(
            "--dap-listen debugs an executable, and the guest's {} is a #! script; to debug \
             its interpreter, run the interpreter with the script as its argument, for \
             example hermit run --dap-listen=ADDRESS -- /bin/sh {}",
            guest_program.display(),
            guest_program.display()
        );
    }
    anyhow::ensure!(
        read == magic.len() && &magic == b"\x7fELF",
        "--dap-listen debugs an ELF executable, and the guest's {} is not one",
        guest_program.display()
    );
    let guest_metadata = guest_file
        .metadata()
        .context("Failed to stat the guest's program")?;
    let host_metadata =
        std::fs::metadata(&host).with_context(|| format!("Failed to stat {}", host.display()))?;
    anyhow::ensure!(
        (guest_metadata.dev(), guest_metadata.ino()) == (host_metadata.dev(), host_metadata.ino()),
        "--dap-listen cannot tell the debugger which host file the guest runs: the guest's {} \
         ({}) is not the host's {}",
        guest_program.display(),
        canonical.display(),
        host.display()
    );
    Ok(host)
}

/// Where [`supervise`] learns its run's gdbserver port.
#[derive(Debug)]
pub enum GdbserverPort<'a> {
    /// A port given on the command line, which the run binds.
    Fixed(u16),
    /// The port the system picks for the run (`--gdbserver-port=0`). Only the
    /// run knows it: once bound, the run reports it over this supervisor
    /// socket, the decimal port and then the end of the stream.
    Reported(&'a UnixListener),
}

/// How long [`supervise`] waits for a run on a port the system picks to
/// report that port, counted from the start of the supervision, before it
/// ends the run and fails. The run binds its port before its container
/// exists, so its report comes early; this bound only stops a run that lives
/// but never reports from being waited on forever. hermit-dap's managed
/// replay waits as long for each replay's report.
const PORT_REPORT_TIMEOUT: Duration = Duration::from_secs(60);

/// The run's one report of the gdbserver port the system picked for it
/// ([`GdbserverPort::Reported`]), read without blocking the loop that also
/// watches the run.
struct PortReport<'a> {
    socket: &'a UnixListener,
    from_run: Option<(UnixStream, Vec<u8>)>,
    deadline: Instant,
}

impl<'a> PortReport<'a> {
    /// Waits on `socket`, without blocking, for a report that must be
    /// complete by `deadline`.
    fn new(socket: &'a UnixListener, deadline: Instant) -> Result<Self, Error> {
        socket
            .set_nonblocking(true)
            .context("Failed to wait for the run's port report")?;
        Ok(Self {
            socket,
            from_run: None,
            deadline,
        })
    }

    /// The reported port once the run has written it and closed its end of
    /// the stream; `None` until then. Fails, naming why, when another
    /// process connects, when the report names no port, or when no complete
    /// report has come by the deadline.
    fn poll(&mut self, run: u32) -> Result<Option<u16>, Error> {
        if self.from_run.is_none() {
            self.from_run = self.accept_from(run)?;
        }
        let reported = match self.from_run.as_mut() {
            Some((stream, text)) => Self::read(stream, text)?,
            None => None,
        };
        anyhow::ensure!(
            reported.is_some() || Instant::now() < self.deadline,
            "the run (pid {run}) reported no gdbserver port within {} s",
            PORT_REPORT_TIMEOUT.as_secs()
        );
        Ok(reported)
    }

    /// The port that `stream`, the run's connection, reports, read into
    /// `text`, once the run has closed its end; `None` while more may come.
    fn read(stream: &mut UnixStream, text: &mut Vec<u8>) -> Result<Option<u16>, Error> {
        let mut chunk = [0u8; 8];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => text.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("Failed to read the run's port report"),
            }
            // "65535" is the longest port.
            anyhow::ensure!(
                text.len() <= 5,
                "the run's gdbserver port report is longer than any port"
            );
        }
        let text = String::from_utf8_lossy(text);
        let port = text.parse::<u16>().ok().filter(|port| *port != 0);
        port.map(Some)
            .with_context(|| format!("the run reported {text:?}, which is not a gdbserver port"))
    }

    /// The waiting connection from the run itself, if one waits. Anyone in
    /// this network namespace can see the socket's name in /proc/net/unix,
    /// so a connection from any other process fails the wait, naming that
    /// process, rather than being dropped while the wait goes on.
    fn accept_from(&self, run: u32) -> Result<Option<(UnixStream, Vec<u8>)>, Error> {
        let stream = match self.socket.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error).context("Failed to accept the run's port report"),
        };
        match peer_pid(&stream) {
            Some(pid) if u32::try_from(pid) == Ok(run) => {}
            Some(pid) => anyhow::bail!(
                "a gdbserver port report came from pid {pid}, not from the run (pid {run})"
            ),
            None => anyhow::bail!(
                "a gdbserver port report came from a process the kernel does not name, not \
                 from the run (pid {run})"
            ),
        }
        stream
            .set_nonblocking(true)
            .context("Failed to read the run's port report")?;
        Ok(Some((stream, Vec::new())))
    }
}

/// The process that connected `stream`, as the kernel recorded it.
fn peer_pid(stream: &UnixStream) -> Option<libc::pid_t> {
    nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .ok()
        .map(|credentials| credentials.pid())
}

/// Supervises `run`, a `hermit run --gdbserver` whose gdbserver port is
/// `gdbserver_port`: fixed, or the one the system picked, once the run
/// reports it. Once its gdbserver listens and its guest process is waiting,
/// names the host file the debugger must load with `identify` (given that
/// process), then starts `hermit-dap` on `listener` and prints the attach
/// hint. Returns the run's status when it ends, also before any report. If
/// the adapter ends, for any reason, while the gdbserver still waits for its
/// one connection, no debugger can ever attach, so this ends the run and
/// fails; so does a refusal of `identify`, a missing `hermit-dap`, or a
/// refused port report: one from another process, one that names no port,
/// or none within [`PORT_REPORT_TIMEOUT`]. An adapter whose debugger
/// connected and later left is
/// <https://github.com/rrnewton/hermit/issues/4313>.
pub fn supervise(
    mut run: Child,
    listener: TcpListener,
    gdbserver_port: GdbserverPort<'_>,
    identify: impl Fn(i32) -> Result<PathBuf, Error>,
    gdb: Option<&Path>,
) -> Result<reverie::process::ExitStatus, Error> {
    let (mut port, mut report) = match gdbserver_port {
        GdbserverPort::Fixed(port) => (Some(port), None),
        GdbserverPort::Reported(socket) => {
            let report = PortReport::new(socket, Instant::now() + PORT_REPORT_TIMEOUT)?;
            (None, Some(report))
        }
    };
    let mut listener = Some(listener);
    let mut adapter: Option<ListeningAdapter> = None;
    let mut connected = false;
    loop {
        if let Some(status) = run.try_wait().context("Failed to poll the run")? {
            // Gives a connected client its grace period to finish.
            drop(adapter);
            return Ok(status.into());
        }
        if let (None, Some(report)) = (port, report.as_mut()) {
            match report.poll(run.id()) {
                Ok(reported) => port = reported,
                Err(error) => {
                    end_run(&mut run);
                    return Err(error);
                }
            }
        }
        // Nothing can listen on a port the run has not reported yet.
        let Some(gdbserver_port) = port else {
            std::thread::sleep(POLL_INTERVAL);
            continue;
        };
        let listening = tcp_port_is_listening(gdbserver_port);
        match adapter.as_mut() {
            None if listening => {
                let Some(guest) = traced_descendant(run.id()) else {
                    std::thread::sleep(POLL_INTERVAL);
                    continue;
                };
                let started = hermit_dap_beside_hermit().and_then(|path| {
                    let program = identify(guest)?;
                    // Said in one write before hermit-dap shares this stderr,
                    // so its own lines never land in the middle of this one.
                    let line = format!(
                        "hermit run: starting hermit-dap to serve this run to one DAP client; {}\n",
                        attach_hint(&program, gdbserver_port)
                    );
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
                    let listener = listener
                        .take()
                        .context("the DAP listener was already used")?;
                    ListeningAdapter::spawn(&path, listener, gdb)
                });
                match started {
                    Ok(started) => adapter = Some(started),
                    Err(error) => {
                        end_run(&mut run);
                        return Err(error);
                    }
                }
            }
            Some(started) if !connected => {
                if !listening {
                    // The gdbserver took its one connection.
                    connected = true;
                } else if let Some(status) = started
                    .child
                    .try_wait()
                    .context("Failed to poll hermit-dap")?
                {
                    end_run(&mut run);
                    anyhow::bail!(
                        "hermit-dap ended ({status}) before a debugger connected to this run's \
                         gdbserver on port {gdbserver_port}, so none can attach; ended the run \
                         rather than leave it waiting"
                    );
                }
            }
            _ => {}
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Ends `run` with SIGTERM, then SIGKILL after [`RUN_STOP_GRACE`], and reaps it.
fn end_run(run: &mut Child) {
    // SAFETY: kill has no pointer arguments.
    unsafe {
        libc::kill(run.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + RUN_STOP_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = run.try_wait() {
            return;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    let _ = run.kill();
    let _ = run.wait();
}

/// A `hermit-dap --listen-fd` serving a `hermit run --gdbserver`. It runs
/// outside the guest's namespaces, as the GDB client of a plain
/// `--gdbserver` run does, and is stopped when this value is dropped: at once
/// if no client ever connected, or after [`ADAPTER_EXIT_GRACE`] if its
/// session has not ended by then. It also dies with this process.
#[derive(Debug)]
pub struct ListeningAdapter {
    child: Child,
}

impl ListeningAdapter {
    /// Starts `adapter` on `listener`, which it inherits as [`LISTEN_FD`],
    /// running `gdb` if given.
    pub fn spawn(adapter: &Path, listener: TcpListener, gdb: Option<&Path>) -> Result<Self, Error> {
        let listener_fd = listener.as_raw_fd();
        let mut command = Command::new(adapter);
        command
            .arg("--listen-fd")
            .arg(LISTEN_FD.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if let Some(gdb) = gdb {
            command.arg("--gdb").arg(gdb);
        }
        // SAFETY: only async-signal-safe calls (fcntl, dup2) between fork and
        // exec; they touch no memory of the parent.
        unsafe {
            command.pre_exec(move || {
                // dup2 clears close-on-exec on the copy; a socket already at
                // LISTEN_FD needs it cleared by hand.
                if listener_fd == LISTEN_FD {
                    if libc::fcntl(LISTEN_FD, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(listener_fd, LISTEN_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = spawn_owned(&mut command)
            .with_context(|| format!("Failed to start {}", adapter.display()))?;
        // The adapter owns the socket now; this process's copy closes here.
        drop(listener);
        Ok(Self { child })
    }

    /// Whether the adapter is still waiting for its client. `hermit-dap`
    /// becomes GDB, by `exec`, once a client connects.
    fn still_waiting_for_a_client(&self) -> bool {
        std::fs::read_to_string(format!("/proc/{}/comm", self.child.id()))
            .is_ok_and(|comm| comm.trim_end() == "hermit-dap")
    }
}

impl Drop for ListeningAdapter {
    fn drop(&mut self) {
        let grace = if self.still_waiting_for_a_client() {
            Duration::ZERO
        } else {
            ADAPTER_EXIT_GRACE
        };
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;

    use super::*;

    /// An hour: only the test of the deadline reaches its deadline.
    const AN_HOUR: Duration = Duration::from_secs(3600);

    /// This test process, the reporter in every test here.
    fn me() -> u32 {
        std::process::id()
    }

    /// One poll, as the run `run`, of a report socket to which this process
    /// has reported `report` (if any) and closed its end, with `deadline` to
    /// go. Each socket is abstract and named for this process and `test`, so
    /// the tests of one binary never share one.
    fn poll_once(
        test: &str,
        report: Option<&str>,
        run: u32,
        deadline: Duration,
    ) -> Result<Option<u16>, Error> {
        let address =
            SocketAddr::from_abstract_name(format!("hermit-dap-test/{}/{test}", me()).as_bytes())
                .expect("failed to name the test's report socket");
        let socket =
            UnixListener::bind_addr(&address).expect("failed to bind the test's report socket");
        if let Some(report) = report {
            let mut stream =
                UnixStream::connect_addr(&address).expect("failed to connect to the report socket");
            stream
                .write_all(report.as_bytes())
                .expect("failed to write the report");
        }
        let mut waiting = PortReport::new(&socket, Instant::now() + deadline)
            .expect("failed to wait on the test's report socket");
        waiting.poll(run)
    }

    /// The refusal that `result` must be, as `{:#}` shows it; panics, naming
    /// `case`, on anything else.
    fn refusal(case: &str, result: Result<Option<u16>, Error>) -> String {
        match result {
            Err(error) => format!("{error:#}"),
            Ok(reported) => panic!("{case}: the wait must refuse it, but it gave Ok({reported:?})"),
        }
    }

    /// The report `report`, from the run itself, is refused, saying `reason`.
    fn assert_report_refused(test: &str, report: &str, reason: &str) {
        let refused = refusal(
            &format!("the report {report:?}"),
            poll_once(test, Some(report), me(), AN_HOUR),
        );
        assert!(
            refused.contains(reason),
            "the refusal of the report {report:?} must say {reason:?}; it says {refused:?}"
        );
    }

    /// The run's own report of a port is that port.
    #[test]
    fn the_runs_own_report_of_a_port_is_that_port() {
        match poll_once("own", Some("4242"), me(), AN_HOUR) {
            Ok(Some(4242)) => {}
            other => panic!("the run's own report \"4242\" must give port 4242, not {other:?}"),
        }
    }

    /// A report from any process but the run is refused, naming both, rather
    /// than dropped while the wait goes on.
    #[test]
    fn a_report_from_another_process_is_refused_naming_both() {
        let run = me().wrapping_add(1);
        let refused = refusal(
            "a report from another process",
            poll_once("another-process", Some("4242"), run, AN_HOUR),
        );
        let named = format!(
            "a gdbserver port report came from pid {}, not from the run (pid {run})",
            me()
        );
        assert!(
            refused.contains(&named),
            "the refusal must say {named:?}; it says {refused:?}"
        );
    }

    #[test]
    fn an_empty_report_is_refused_by_name() {
        assert_report_refused(
            "empty",
            "",
            "the run reported \"\", which is not a gdbserver port",
        );
    }

    #[test]
    fn a_report_of_port_0_is_refused_by_name() {
        assert_report_refused(
            "zero",
            "0",
            "the run reported \"0\", which is not a gdbserver port",
        );
    }

    #[test]
    fn a_report_above_the_highest_port_is_refused_by_name() {
        assert_report_refused(
            "above",
            "70000",
            "the run reported \"70000\", which is not a gdbserver port",
        );
    }

    #[test]
    fn a_report_longer_than_any_port_is_refused_by_name() {
        assert_report_refused(
            "longer",
            "123456",
            "the run's gdbserver port report is longer than any port",
        );
    }

    /// "not-a-port" is refused at its sixth byte, before any parse.
    #[test]
    fn a_report_that_is_no_number_is_refused_by_name() {
        assert_report_refused(
            "no-number",
            "not-a-port",
            "the run's gdbserver port report is longer than any port",
        );
    }

    /// With no report by the deadline the wait is refused, naming the run and
    /// the bound, rather than going on while the run lives.
    #[test]
    fn no_report_by_the_deadline_is_refused_by_name() {
        let refused = refusal(
            "no report by the deadline",
            poll_once("deadline", None, me(), Duration::ZERO),
        );
        let named = format!(
            "the run (pid {}) reported no gdbserver port within {} s",
            me(),
            PORT_REPORT_TIMEOUT.as_secs()
        );
        assert!(
            refused.contains(&named),
            "the refusal must say {named:?}; it says {refused:?}"
        );
    }

    /// A fixed `--gdbserver-port` keeps the attach hint that `hermit run
    /// --dap-listen` and `hermit replay --dap-listen` print, byte for byte.
    /// The CLI tests run those commands on ports the system picks, so this
    /// pins the fixed-port text without binding any port.
    #[test]
    fn a_fixed_port_keeps_the_attach_hint_byte_for_byte() {
        assert_eq!(
            attach_hint(Path::new("/home/user/squares"), 1234),
            "its attach request needs \"program\": \"/home/user/squares\" and \"target\": \
             \"127.0.0.1:1234\""
        );
    }
}
