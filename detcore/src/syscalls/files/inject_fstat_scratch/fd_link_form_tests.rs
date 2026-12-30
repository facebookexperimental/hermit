/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What an executor beneath the injection (KVM's) is given for `access` and
//! the `stat` calls whose path leads through a descriptor link of the
//! guest's (`Detcore::procfs_translated_call`). The guest runs in this
//! process, so a descriptor it holds has the same number here, and Linux's
//! own answer to the guest's spelling is the one each call is held to. The
//! executor refuses a descriptor link it meets on a walk, so a call left as
//! it was spelled is refused, never resolved.

use std::ffi::CStr;
use std::ffi::CString;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use reverie::syscalls::SyscallInfo;

use super::*;

/// The call an executor is given in place of the guest's.
#[derive(Debug, PartialEq, Eq)]
struct Staged {
    sysno: Sysno,
    directory: RawFd,
    path: Vec<u8>,
    /// Its answer here; an open is not made.
    answer: Result<i64, Errno>,
}

/// How a guest spells its own descriptor links.
const SPELLED: [&str; 4] = [
    "/proc/self/fd/",
    "/proc/thread-self/fd/",
    "/dev/fd/",
    "//proc/./self/fd/",
];

/// A guest beside a directory of its own symbolic links.
struct LinkGuest {
    guest: ScriptedGuest,
    /// Its stack, below whose pointer a respelled path is staged.
    _stack: Box<[u8; 8192]>,
    links: tempfile::TempDir,
}

impl LinkGuest {
    fn new(backend: reverie::BackendCapabilities) -> Self {
        let (_, mut guest) = ScriptedGuest::<crate::SeededMode>::new(true, false);
        guest.config.backend = backend;
        guest.unscripted_real = true;
        let mut stack = Box::new([0_u8; 8192]);
        guest.rsp = Some(stack.as_mut_ptr() as usize + stack.len());
        Self {
            guest,
            _stack: stack,
            links: tempfile::tempdir().unwrap(),
        }
    }

    fn kvm() -> Self {
        Self::new(reverie::BackendCapabilities::KVM)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.links.path().join(name)
    }

    fn link(&self, name: &str, target: impl AsRef<std::path::Path>) {
        std::os::unix::fs::symlink(target, self.path(name)).unwrap();
    }

    /// `path` opened by the guest, as `flags` open it.
    fn opens(&mut self, path: &std::path::Path, flags: i32) -> OwnedFd {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path, and a descriptor only this owns.
        let fd = unsafe {
            let fd = libc::open(path.as_ptr(), flags | libc::O_CLOEXEC);
            assert!(fd >= 0, "{path:?}: {}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        };
        self.holds(fd.as_raw_fd());
        fd
    }

    /// The guest's descriptor table holds `fd`, with what the tool and the
    /// backend know of its object.
    fn holds(&mut self, fd: RawFd) {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is open here, and the call fills `stat`.
        let stat = unsafe {
            assert_eq!(libc::fstat(fd, stat.as_mut_ptr()), 0);
            stat.assume_init()
        };
        self.guest
            .thread
            .add_fd(
                fd,
                OFlag::O_PATH,
                FdType::Regular,
                Some(DetStat::from(&stat)),
            )
            .unwrap();
        let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
        self.guest.link_paths.insert(fd, path);
    }

    /// Runs each injected call's result through `answers`.
    fn answers(
        &mut self,
        answers: impl FnMut(Sysno, [usize; 6], Result<i64, Errno>) -> Result<i64, Errno>
        + Send
        + Sync
        + 'static,
    ) {
        self.guest.answers = Some(Box::new(answers));
    }

    /// `length` links, `<name>1` to `target` and each other to the one before.
    fn chain(&self, name: &str, target: &str, length: usize) {
        self.link(&format!("{name}1"), target);
        let last = name.rsplit('/').next().unwrap();
        for link in 2..=length {
            self.link(&format!("{name}{link}"), format!("{last}{}", link - 1));
        }
    }

    /// A directory `device` holding the file `vendor` and a link `alias` to
    /// it, which the guest has open.
    fn device(&mut self) -> OwnedFd {
        let device = self.path("device");
        std::fs::create_dir(&device).unwrap();
        std::fs::write(device.join("vendor"), "0x8086\n").unwrap();
        std::os::unix::fs::symlink("vendor", device.join("alias")).unwrap();
        self.opens(&device, libc::O_PATH | libc::O_DIRECTORY)
    }

    /// What the executor is given for the call, `None` where it is the
    /// guest's call as it was spelled, or the answer Detcore gives itself.
    async fn staged(&mut self, sysno: Sysno, values: [usize; 6]) -> Result<Option<Staged>, Errno> {
        let args = reverie::syscalls::SyscallArgs::new(
            values[0], values[1], values[2], values[3], values[4], values[5],
        );
        let call = Syscall::from_raw(sysno, args);
        let translated = Detcore::procfs_translated_call(&mut self.guest, &call).await;
        self.asks_what_the_executor_answers();
        let Some(translated) = translated? else {
            self.is_not_resolved_as_spelled(sysno, values);
            return Ok(None);
        };
        let (sysno, args) = translated.call.into_parts();
        let path = PathPtr::from_ptr(args.arg1 as *const libc::c_char).unwrap();
        let path: PathBuf = path.read(&self.guest.memory()).unwrap();
        let staged = Staged {
            sysno,
            directory: args.arg0 as RawFd,
            path: path.into_os_string().into_vec(),
            answer: match sysno {
                Sysno::openat => Ok(0),
                _ => self.guest.inject(translated.call).await,
            },
        };
        Detcore::finish_translated_call(&mut self.guest, translated).await;
        Ok(Some(staged))
    }

    /// KVM's executor resolves a path below a descriptor link the guest
    /// spells itself, by the host's rules, so none is left to it as it is
    /// spelled, but for one longer than a path, which it refuses.
    fn is_not_resolved_as_spelled(&self, sysno: Sysno, values: [usize; 6]) {
        let config = &self.guest.config;
        if !config.backend.provides_process_signal_control || config.recordreplay_modes {
            return;
        }
        let without_a_directory = matches!(sysno, Sysno::access | Sysno::stat | Sysno::lstat);
        let path = path_at(values[usize::from(!without_a_directory)]);
        let below = SPELLED.iter().any(|links| {
            path.strip_prefix(links.as_bytes())
                .is_some_and(|rest| rest.contains(&b'/'))
        });
        assert!(
            !below || path.len() >= libc::PATH_MAX as usize,
            "{:?} is left to an executor that resolves it",
            String::from_utf8_lossy(&path[..path.len().min(80)])
        );
    }

    /// Every injected call is one KVM's executor forwards. This process
    /// answers any other as well, where that executor answers `ENOSYS`, as it
    /// does the calls Detcore decides (`geteuid`).
    fn asks_what_the_executor_answers(&self) {
        for call in &self.guest.injected {
            assert!(
                matches!(
                    call,
                    Sysno::mmap
                        | Sysno::munmap
                        | Sysno::readlinkat
                        | Sysno::newfstatat
                        | Sysno::statfs
                        | Sysno::faccessat
                        | Sysno::faccessat2
                ),
                "{call} was injected"
            );
        }
    }

    /// `access(path, mode)`, as glibc makes it.
    async fn access(&mut self, path: &str, mode: i32) -> Result<Option<Staged>, Errno> {
        let path = self.spelled(path);
        self.staged(
            Sysno::access,
            [path.as_ptr() as usize, mode as usize, 0, 0, 0, 0],
        )
        .await
    }

    /// `stat(path)`, whose answer is not looked at but for its errno.
    async fn stat(&mut self, path: &str) -> Result<Option<Staged>, Errno> {
        let path = self.spelled(path);
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let buffer = stat.as_mut_ptr() as usize;
        self.staged(Sysno::stat, [path.as_ptr() as usize, buffer, 0, 0, 0, 0])
            .await
    }

    /// `name` below the links' directory, byte for byte; an absolute one as
    /// it is.
    fn spelled(&self, name: &str) -> CString {
        if name.starts_with('/') {
            return CString::new(name).unwrap();
        }
        let mut path = self.links.path().as_os_str().as_bytes().to_vec();
        path.push(b'/');
        path.extend_from_slice(name.as_bytes());
        CString::new(path).unwrap()
    }

    /// Linux's own answer to `access(path, mode)` here.
    fn linux(&self, path: &str, mode: i32) -> Result<i64, Errno> {
        let path = self.spelled(path);
        // SAFETY: a NUL-terminated path, alive for the call.
        Errno::result(unsafe { libc::syscall(libc::SYS_access, path.as_ptr(), mode) })
    }

    /// `access(path, F_OK)` answers here as Linux answers it, and `linux`
    /// says how. Not for a path with exactly as many links as Linux follows:
    /// a lookup that restarts, as one does where another task changes a
    /// directory at the wrong moment, counts the links it had followed again
    /// (`filename_lookup`, fs/namei.c), and Linux then answers `ELOOP`.
    async fn answers_as_linux(&mut self, path: &str, linux: Result<i64, Errno>) {
        let shown = &path[..path.len().min(80)];
        assert_eq!(self.linux(path, libc::F_OK), linux, "Linux: {shown}");
        self.answers_with(path, linux).await;
    }

    /// `access(path, F_OK)` answers with `answer`, without the executor
    /// meeting a descriptor link on a walk.
    async fn answers_with(&mut self, path: &str, answer: Result<i64, Errno>) {
        let shown = &path[..path.len().min(80)];
        let answered = match self.access(path, libc::F_OK).await {
            Ok(Some(staged)) => {
                staged.is_for_the_executor(shown);
                staged.answer
            }
            Ok(None) => panic!("{shown} is left to the executor's refusal"),
            Err(errno) => Err(errno),
        };
        assert_eq!(answered, answer, "{shown}");
    }
}

impl Staged {
    /// The executor is given a guest descriptor and a relative path, or, for
    /// a descriptor link that ends the guest's path in a `/`, that link alone,
    /// which it resolves in the caller's own table.
    fn is_for_the_executor(&self, path: &str) {
        assert_eq!(self.sysno, Sysno::faccessat, "{path}");
        if self.directory == libc::AT_FDCWD {
            let number = self.path.strip_prefix(b"/proc/thread-self/fd/");
            let number = number.unwrap_or_else(|| panic!("{path}: {:?}", self.path));
            assert!(number.iter().all(u8::is_ascii_digit), "{path}");
        } else {
            assert!(!self.path.starts_with(b"/"), "{path}");
        }
    }
}

/// The path an injected call was given at `address`.
fn path_at(address: usize) -> Vec<u8> {
    // SAFETY: the seam stages a NUL-terminated path in this process.
    unsafe { CStr::from_ptr(address as *const libc::c_char) }
        .to_bytes()
        .to_vec()
}

/// glibc makes `stat` as `newfstatat`, which has a directory argument, and
/// `access` as `access`, which has none. Every form reaches the executor at
/// the guest descriptor all the same, one without the argument as the call
/// that has it, and a call that leads through no descriptor link stays the
/// guest's own.
#[tokio::test]
async fn a_call_without_a_directory_argument_is_given_the_guests_descriptor() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.link("link", format!("/proc/self/fd/{fd}/vendor"));
    guest.link("plain", "device/vendor");
    let link = guest.spelled("link");
    let plain = guest.spelled("plain");
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let buffer = stat.as_mut_ptr() as usize;
    let cwd = libc::AT_FDCWD as usize;
    for (sysno, as_given, directory_form) in [
        (Sysno::access, false, Sysno::faccessat),
        (Sysno::faccessat, true, Sysno::faccessat),
        (Sysno::faccessat2, true, Sysno::faccessat2),
        (Sysno::stat, false, Sysno::newfstatat),
        (Sysno::newfstatat, true, Sysno::newfstatat),
    ] {
        let second = if matches!(sysno, Sysno::stat | Sysno::newfstatat) {
            buffer
        } else {
            libc::F_OK as usize
        };
        let values = |path: &CString| {
            let path = path.as_ptr() as usize;
            if as_given {
                [cwd, path, second, 0, 0, 0]
            } else {
                [path, second, 0, 0, 0, 0]
            }
        };
        assert_eq!(
            guest.staged(sysno, values(&link)).await,
            Ok(Some(Staged {
                sysno: directory_form,
                directory: fd,
                path: b"vendor".to_vec(),
                answer: Ok(0),
            })),
            "{sysno}"
        );
        assert_eq!(
            guest.staged(sysno, values(&plain)).await,
            Ok(None),
            "{sysno}"
        );
    }
    // The link itself, which `lstat` does not follow, is the guest's own; a
    // final `/` follows it.
    let lstat = |path: &CString| [path.as_ptr() as usize, buffer, 0, 0, 0, 0];
    assert_eq!(guest.staged(Sysno::lstat, lstat(&link)).await, Ok(None));
    guest.link("directory", format!("/proc/self/fd/{fd}"));
    let followed = guest.spelled("directory/");
    assert_eq!(
        guest.staged(Sysno::lstat, lstat(&followed)).await,
        Ok(Some(Staged {
            sysno: Sysno::newfstatat,
            directory: libc::AT_FDCWD,
            path: format!("/proc/thread-self/fd/{fd}").into_bytes(),
            answer: Ok(0),
        }))
    );
    // SAFETY: the call above filled it.
    let stat = unsafe { stat.assume_init() };
    assert_eq!(stat.st_mode & libc::S_IFMT, libc::S_IFDIR);
}

/// However the links and the call's own spelling share out the descriptor
/// link, and whatever lies below it, `access` answers as Linux answers the
/// guest's spelling here: a target holding all of it, some of it or only the
/// way to it, one that asks for a directory, and one below a descriptor that
/// is no directory, a held symbolic link among them.
#[tokio::test]
async fn access_through_a_descriptor_link_answers_as_linux() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    let file = guest.opens(&guest.path("device/vendor"), libc::O_RDONLY);
    let file = file.as_raw_fd();
    guest.link("held", "device");
    let held = guest.opens(&guest.path("held"), libc::O_PATH | libc::O_NOFOLLOW);
    let held = held.as_raw_fd();
    for (name, target) in [
        ("whole", format!("/proc/self/fd/{fd}/vendor")),
        ("missing", format!("/proc/self/fd/{fd}/missing")),
        ("alias", format!("/proc/self/fd/{fd}/alias")),
        ("thread", format!("/proc/thread-self/fd/{fd}/vendor")),
        ("exact", format!("/proc/self/fd/{fd}")),
        ("chain", "exact".to_owned()),
        ("fds", "/proc/self/fd".to_owned()),
        ("devfd", "/dev/fd".to_owned()),
        ("self", "/proc/self".to_owned()),
        ("proc", "/proc".to_owned()),
        ("zero", format!("/proc/self/fd/0{fd}/vendor")),
        ("slash", format!("/proc/self/fd/{fd}/vendor/")),
        ("dot", format!("/proc/self/fd/{fd}/vendor/.")),
        ("directory", format!("/proc/self/fd/{fd}/")),
        ("file", format!("/proc/self/fd/{file}/vendor")),
        ("link", format!("/proc/self/fd/{held}/vendor")),
        ("notdir", format!("/proc/self/fd/{file}")),
    ] {
        guest.link(name, target);
    }
    for (path, linux) in [
        ("whole".to_owned(), Ok(0)),
        ("missing".to_owned(), Err(Errno::ENOENT)),
        ("alias".to_owned(), Ok(0)),
        ("thread".to_owned(), Ok(0)),
        ("exact/vendor".to_owned(), Ok(0)),
        ("chain/vendor".to_owned(), Ok(0)),
        (format!("fds/{fd}/vendor"), Ok(0)),
        (format!("devfd/{fd}/vendor"), Ok(0)),
        (format!("self/fd/{fd}/vendor"), Ok(0)),
        (format!("proc/self/fd/{fd}/vendor"), Ok(0)),
        ("zero".to_owned(), Err(Errno::ENOENT)),
        ("slash".to_owned(), Err(Errno::ENOTDIR)),
        ("dot".to_owned(), Err(Errno::ENOTDIR)),
        ("directory".to_owned(), Ok(0)),
        ("exact/".to_owned(), Ok(0)),
        ("file".to_owned(), Err(Errno::ENOTDIR)),
        ("link".to_owned(), Err(Errno::ENOTDIR)),
        ("notdir/".to_owned(), Err(Errno::ENOTDIR)),
        ("notdir/.".to_owned(), Err(Errno::ENOTDIR)),
    ] {
        guest.answers_as_linux(&path, linux).await;
    }
}

/// What the caller's descriptor links do not name stays as it was spelled,
/// for the executor to refuse: the other links of its `/proc` directory,
/// another task's descriptors, and a link whose target is the descriptor
/// link itself.
#[tokio::test]
async fn a_link_that_names_no_descriptor_of_the_caller_is_left_to_be_refused() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    for (name, target) in [
        ("cwd", "/proc/self/cwd/vendor".to_owned()),
        ("exe", "/proc/self/exe".to_owned()),
        ("other", format!("/proc/{}/fd/{fd}/vendor", i32::MAX)),
        ("exact", format!("/proc/self/fd/{fd}")),
    ] {
        guest.link(name, target);
        assert_eq!(guest.access(name, libc::F_OK).await, Ok(None), "{name}");
    }
}

/// A link below the descriptor whose target is absolute leads out of it. The
/// executor follows it as in a call at the descriptor itself, whether a link
/// or the call's own spelling led there, and what lies past it still counts:
/// its links, a name the machine does not have, and another descriptor link.
/// (A target in `/proc` is given to it too. This process answers for its own
/// `/proc`, where KVM's executor refuses.)
#[tokio::test]
async fn an_absolute_target_below_the_descriptor_is_the_executors_to_follow() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    let vendor = guest.path("device/vendor");
    // 40 links with `self` and the descriptor link: 36 below the descriptor,
    // the first of them absolute, and 2 past it.
    guest.chain("out", vendor.to_str().unwrap(), 2);
    let out = guest.path("out2");
    guest.chain("device/in", out.to_str().unwrap(), 37);
    for (name, target) in [
        ("file", vendor.clone()),
        ("way", guest.path("device")),
        ("node", "/sys/devices/system/cpu/../node".into()),
        ("below", format!("/proc/self/fd/{fd}/vendor").into()),
        ("null", "/dev/null".into()),
        ("version", "/proc/version".into()),
    ] {
        guest.link(&format!("device/{name}"), target);
    }
    for (rest, given, linux) in [
        ("file", "file", Ok(0)),
        ("in36", "in1", Ok(0)),
        ("in37", "", Err(Errno::ELOOP)),
        ("way/vendor", "way/vendor", Ok(0)),
        ("way/way/missing", "way/way/missing", Err(Errno::ENOENT)),
        ("way/below", "vendor", Ok(0)),
        ("null", "null", Ok(0)),
        ("version", "version", Ok(0)),
        (
            "node",
            "/sys/devices/system/cpu/../----",
            Err(Errno::ENOENT),
        ),
    ] {
        let spelled = format!("/proc/self/fd/{fd}/{rest}");
        if !matches!(rest, "node" | "in36") {
            assert_eq!(guest.linux(&spelled, libc::F_OK), linux, "Linux: {rest}");
        }
        let expected = if given.is_empty() {
            Err(linux.unwrap_err())
        } else {
            Ok(Some(Staged {
                sysno: Sysno::faccessat,
                directory: fd,
                path: given.into(),
                answer: linux,
            }))
        };
        assert_eq!(guest.access(&spelled, libc::F_OK).await, expected, "{rest}");
        // One link more is one too many for the longest.
        if rest != "in36" {
            let link = format!("to-{}", rest.replace('/', "-"));
            guest.link(&link, &spelled);
            assert_eq!(guest.access(&link, libc::F_OK).await, expected, "{link}");
        }
    }
}

/// An open's own flags say what it does with a link that is its last name, so
/// the executor is given that name as it is: at the descriptor, where the
/// walk got there, and otherwise in the guest's own path.
#[tokio::test]
async fn an_open_keeps_its_last_name() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.link("way", format!("/proc/self/fd/{fd}"));
    guest.link("whole", format!("/proc/self/fd/{fd}/vendor"));
    for (path, given) in [
        ("way/vendor".to_owned(), Some("vendor")),
        ("way/alias".to_owned(), Some("alias")),
        (format!("/proc/self/fd/{fd}/alias"), Some("alias")),
        ("whole".to_owned(), None),
    ] {
        let spelled = guest.spelled(&path);
        let cwd = libc::AT_FDCWD as usize;
        let flags = (libc::O_RDONLY | libc::O_CLOEXEC) as usize;
        let values = [cwd, spelled.as_ptr() as usize, flags, 0, 0, 0];
        let given = given.map(|given| Staged {
            sysno: Sysno::openat,
            directory: fd,
            path: given.into(),
            answer: Ok(0),
        });
        assert_eq!(
            guest.staged(Sysno::openat, values).await,
            Ok(given),
            "{path}"
        );
    }
}

/// The executor is given the guest's number whatever this process, whose
/// `/proc/self/fd` a host walk would read, holds there: nothing, a directory
/// that has the name, or one that has not. A number only this process holds
/// is no descriptor of the guest's.
#[tokio::test]
async fn a_descriptor_of_this_process_is_never_the_guests() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let decoy = tempfile::tempdir().unwrap();
    let decoy = std::fs::File::open(decoy.path()).unwrap();
    let held_here = |file: RawFd| {
        // SAFETY: a new descriptor, at a number no other test asks for,
        // that only this owns.
        unsafe {
            let fd = libc::fcntl(file, libc::F_DUPFD_CLOEXEC, 700);
            assert!(fd >= 700, "{}", std::io::Error::last_os_error());
            OwnedFd::from_raw_fd(fd)
        }
    };
    let guests = held_here(device.as_raw_fd());
    let number = guests.as_raw_fd();
    guest.link("link", format!("/proc/self/fd/{number}/vendor"));
    assert_eq!(
        guest.access("link", libc::F_OK).await,
        Err(Errno::ENOENT),
        "held here alone"
    );
    assert_eq!(guest.linux("link", libc::F_OK), Ok(0));

    guest.holds(number);
    let mut answers = Vec::new();
    let mut given = |staged: Result<Option<Staged>, Errno>| {
        let staged = staged.unwrap().expect("the guest's descriptor");
        assert_eq!(
            (staged.sysno, staged.directory, staged.path.as_slice()),
            (Sysno::faccessat, number, b"vendor".as_slice())
        );
        answers.push(staged.answer);
    };
    given(guest.access("link", libc::F_OK).await);
    // SAFETY: `number` is this test's own, and stays open throughout.
    let elsewhere = unsafe { libc::dup3(decoy.as_raw_fd(), number, libc::O_CLOEXEC) };
    assert_eq!(elsewhere, number);
    given(guest.access("link", libc::F_OK).await);
    drop(guests);
    given(guest.access("link", libc::F_OK).await);
    // The answers differ, so the three states here were really different.
    assert_eq!(answers, [Ok(0), Err(Errno::ENOENT), Err(Errno::EBADF)]);
}

/// Linux follows 40 links in one lookup, `self` and the descriptor link
/// among them, and an absolute target below the descriptor gives none back.
#[tokio::test]
async fn access_counts_every_link_to_and_past_a_descriptor() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.link("device/again", format!("/proc/self/fd/{fd}/vendor"));
    for (chain, name, last) in [("whole", "vendor", 38), ("again", "again", 35)] {
        guest.chain(chain, &format!("/proc/self/fd/{fd}/{name}"), last + 1);
        let within = format!("{chain}{last}");
        let staged = guest.access(&within, libc::F_OK).await.unwrap().unwrap();
        assert_eq!(
            (staged.directory, staged.path.as_slice(), staged.answer),
            (fd, b"vendor".as_slice(), Ok(0)),
            "{within}"
        );
        let past = format!("{chain}{}", last + 1);
        assert_eq!(
            guest.linux(&past, libc::F_OK),
            Err(Errno::ELOOP),
            "Linux: {past}"
        );
        assert_eq!(
            guest.access(&past, libc::F_OK).await,
            Err(Errno::ELOOP),
            "{past}"
        );
    }
}

/// `access` searches the directories on the way with the real IDs'
/// capabilities, which the executor's `readlinkat` does not have to share.
/// So each link followed is first reached as the call reaches it, and a
/// directory the call may not search ends it there, before the links past it
/// are counted. A `stat` walks as the caller does and asks nothing more.
#[tokio::test]
async fn access_ends_where_its_own_credentials_may_not_search() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.chain("link", &format!("/proc/self/fd/{fd}/vendor"), 39);
    let checks = |guest: &LinkGuest| {
        let injected = &guest.guest.injected;
        injected
            .iter()
            .filter(|call| **call == Sysno::faccessat2)
            .count()
    };
    assert!(guest.access("link2", libc::F_OK).await.unwrap().is_some());
    assert_eq!(checks(&guest), 2);
    for path in ["link1", "link2", "link39"] {
        let mut refused = false;
        guest.answers(move |call, _, answer| {
            if call == Sysno::faccessat2 && !std::mem::replace(&mut refused, true) {
                return Err(Errno::EACCES);
            }
            answer
        });
        assert_eq!(
            guest.access(path, libc::F_OK).await,
            Err(Errno::EACCES),
            "{path}"
        );
    }
    guest.guest.answers = None;
    let checked = checks(&guest);
    assert!(guest.stat("link2").await.unwrap().is_some());
    assert_eq!(checks(&guest), checked);
}

/// Linux refuses a mode `access` does not have before it walks, so the
/// answer the walk would end with never comes first.
#[tokio::test]
async fn access_checks_its_mode_before_the_walk() {
    let mut guest = LinkGuest::kvm();
    guest.link("closed", format!("/proc/self/fd/{}/vendor", i32::MAX));
    for (mode, linux) in [(libc::F_OK, Err(Errno::ENOENT)), (0o10, Err(Errno::EINVAL))] {
        assert_eq!(guest.linux("closed", mode), linux, "Linux: {mode:#o}");
        assert_eq!(
            guest.access("closed", mode).await,
            linux.map(|_| None),
            "{mode:#o}"
        );
    }
}

/// The guest's kernel resolves a descriptor link the call spells itself
/// (ptrace), at the descriptor all the same, and the arguments still come
/// first there.
#[tokio::test]
async fn a_spelled_descriptor_checks_the_mode_first_on_every_backend() {
    let path = CString::new(format!("/proc/self/fd/{}/vendor", i32::MAX)).unwrap();
    for backend in [
        reverie::BackendCapabilities::PTRACE,
        reverie::BackendCapabilities::KVM,
    ] {
        let mut guest = LinkGuest::new(backend);
        for (mode, linux) in [(libc::F_OK, Errno::ENOENT), (0o10, Errno::EINVAL)] {
            let cwd = libc::AT_FDCWD as usize;
            let values = [cwd, path.as_ptr() as usize, mode as usize, 0, 0, 0];
            assert_eq!(
                guest.staged(Sysno::faccessat, values).await,
                Err(linux),
                "{mode:#o}"
            );
        }
    }
}

/// `fs.protected_symlinks`: in a sticky directory every user may write, the
/// link a lookup ends at is followed only if it is the directory's owner's
/// or the caller's, and a call given the guest's descriptor instead of the
/// link would never be refused. So one Linux may refuse stays as it was
/// spelled, for the kernel to refuse. A link on the way to another name, or
/// one anywhere else, is not looked at.
#[tokio::test]
async fn a_link_linux_may_refuse_to_follow_is_left_to_the_kernel() {
    const UNMAPPED: u32 = 65534;
    // SAFETY: the call cannot fail.
    let callers = unsafe { libc::getuid() };
    let (directorys, anothers) = if callers < 3 { (3, 4) } else { (1, 2) };
    // Where this user itself reads as the overflow ID, so might anyone.
    let told_apart = callers != UNMAPPED;
    let protected = std::fs::read_to_string("/proc/sys/fs/protected_symlinks");
    let protected = protected.map_or(true, |on| on.trim() != "0");
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    for (directory, mode) in [("shared", 0o1777), ("own", 0o1755), ("open", 0o777)] {
        let path = guest.path(directory);
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        guest.link(
            &format!("{directory}/link"),
            format!("/proc/self/fd/{fd}/vendor"),
        );
        guest.link(&format!("{directory}/way"), format!("/proc/self/fd/{fd}"));
    }
    guest.link("to-shared", "shared/link");
    for (path, link, directory, followed) in [
        ("shared/link", directorys, directorys, true),
        ("shared/link", callers, directorys, told_apart || !protected),
        ("shared/link", anothers, directorys, !protected),
        ("shared/link", UNMAPPED, UNMAPPED, !protected),
        ("to-shared", anothers, directorys, !protected),
        ("shared/way/vendor", anothers, directorys, true),
        ("own/link", anothers, directorys, true),
        ("open/link", anothers, directorys, true),
    ] {
        guest.answers(move |call, values, answer| {
            if call == Sysno::newfstatat && answer.is_ok() {
                let owner = if values[3] as i32 & libc::AT_SYMLINK_NOFOLLOW != 0 {
                    link
                } else {
                    directory
                };
                // SAFETY: the call filled the `stat` at its third argument.
                unsafe { (*(values[2] as *mut libc::stat)).st_uid = owner };
            }
            answer
        });
        let shown = format!("{path}, {link} in {directory}'s");
        match guest.access(path, libc::F_OK).await {
            Ok(Some(staged)) => {
                assert!(followed, "{shown}");
                assert_eq!((staged.directory, staged.answer), (fd, Ok(0)), "{shown}");
            }
            left => {
                assert_eq!(left, Ok(None), "{shown}");
                assert!(!followed, "{shown}");
            }
        }
        // A `stat` follows the link by the same rule.
        let staged = guest.stat(path).await.unwrap();
        assert_eq!(staged.is_some(), followed, "stat: {shown}");
    }
}

/// Below the descriptor, a link Linux does not let the call follow stays in the
/// path the executor is given, for the kernel to refuse; one whose owner
/// cannot be told refuses the whole call, since the kernel might follow it
/// past what is looked at here.
#[tokio::test]
async fn a_link_below_the_descriptor_stays_for_the_kernel_to_refuse() {
    let protected = std::fs::read_to_string("/proc/sys/fs/protected_symlinks");
    let protected = protected.map_or(true, |on| on.trim() != "0");
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    let below = guest.path("device/shared");
    std::fs::create_dir(&below).unwrap();
    std::fs::set_permissions(&below, std::fs::Permissions::from_mode(0o1777)).unwrap();
    guest.link("device/shared/link", "../vendor");
    // SAFETY: the call cannot fail.
    let callers = unsafe { libc::getuid() };
    let (directorys, anothers) = if callers < 3 { (3, 4) } else { (1, 2) };
    for (link, directory, given) in [
        (directorys, directorys, Ok("shared/../vendor")),
        (anothers, directorys, Ok("shared/link")),
        (65534, 65534, Err(Errno::ELOOP)),
    ] {
        guest.answers(move |call, values, answer| {
            if call == Sysno::newfstatat && answer.is_ok() {
                let nofollow = values[3] as i32 & libc::AT_SYMLINK_NOFOLLOW != 0;
                // SAFETY: the call filled the `stat` at its third argument.
                unsafe {
                    (*(values[2] as *mut libc::stat)).st_uid =
                        if nofollow { link } else { directory }
                };
            }
            answer
        });
        let path = format!("/proc/self/fd/{fd}/shared/link");
        let staged = guest.access(&path, libc::F_OK).await;
        let staged = staged.map(|staged| staged.map(|staged| (staged.directory, staged.path)));
        let given = if protected {
            given
        } else {
            Ok("shared/../vendor")
        };
        let given = given.map(|given| Some((fd, given.as_bytes().to_vec())));
        assert_eq!(staged, given, "{link} in {directory}'s");
    }
}

/// A `nosymfollow` mount refuses every link on it, the ones on the way too.
/// One before the descriptor leaves the call as it was spelled, and one
/// below it stays in the path the executor is given.
#[tokio::test]
async fn a_link_on_a_nosymfollow_mount_is_left_to_the_kernel() {
    /// Where `f_flags` is in the kernel's `struct statfs`, and the flag.
    const FLAGS: usize = 80;
    const NOSYMFOLLOW: u64 = 0x2000;
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.link("whole", format!("/proc/self/fd/{fd}/vendor"));
    guest.link("alias", format!("/proc/self/fd/{fd}/alias"));
    guest.link("way", format!("/proc/self/fd/{fd}"));
    let below = format!("/proc/thread-self/fd/{fd}/");
    for (path, on_the_mount, given) in [
        ("whole", "", None),
        ("way/vendor", "", None),
        ("whole", below.as_str(), Some("vendor")),
        ("alias", "/no/mount", Some("vendor")),
        ("alias", below.as_str(), Some("alias")),
    ] {
        let on_the_mount = on_the_mount.as_bytes().to_vec();
        guest.answers(move |call, values, answer| {
            if call == Sysno::statfs && path_at(values[0]).starts_with(&on_the_mount) {
                assert_eq!(answer, Ok(0));
                // SAFETY: the call filled the `statfs` at its second argument.
                unsafe { *((values[1] + FLAGS) as *mut u64) |= NOSYMFOLLOW };
            }
            answer
        });
        let staged = guest.access(path, libc::F_OK).await.unwrap();
        let staged = staged.map(|staged| (staged.directory, staged.path));
        let given = given.map(|given| (fd, given.as_bytes().to_vec()));
        assert_eq!(staged, given, "{path}");
    }
}

/// A name the presented machine does not have in sysfs is missing where the
/// walk reaches it: below a file it is `ENOTDIR`, as Linux has it, and past a
/// missing name or an absent one the walk never gets there. The directory is
/// the one the walk is in, through sysfs's own links and up a `..`, whichever
/// directory's descriptor it started from.
#[tokio::test]
async fn a_name_sysfs_does_not_present_is_missing_where_the_walk_reaches_it() {
    let mut guest = LinkGuest::kvm();
    let system = guest.opens(
        std::path::Path::new("/sys/devices/system"),
        libc::O_PATH | libc::O_DIRECTORY,
    );
    let bus = guest.opens(
        std::path::Path::new("/sys/bus"),
        libc::O_PATH | libc::O_DIRECTORY,
    );
    let root = guest.opens(std::path::Path::new("/"), libc::O_PATH | libc::O_DIRECTORY);
    let device = guest.device();
    let up = "../".repeat(guest.path("device").components().count() - 1);
    guest.link(
        "device/climbs",
        format!("{up}sys/devices/system/cpu/../node"),
    );
    guest.link("root", format!("/proc/self/fd/{}", root.as_raw_fd()));
    guest.link("device-fd", format!("/proc/self/fd/{}", device.as_raw_fd()));
    let climb = format!("device-fd/{up}sys/devices/system");
    let (climbs_to_node, climbs_to_cpu) = (format!("{climb}/node"), format!("{climb}/cpu"));
    let (system, bus) = (system.as_raw_fd(), bus.as_raw_fd());
    guest.link("system", format!("/proc/self/fd/{system}"));
    guest.link("bus", format!("/proc/self/fd/{bus}"));
    for (path, answer) in [
        ("system/node", Err(Errno::ENOENT)),
        ("system/node/", Err(Errno::ENOENT)),
        ("system/node/../cpu", Err(Errno::ENOENT)),
        ("system/cpu/../node", Err(Errno::ENOENT)),
        ("system/cpu/./online", Ok(0)),
        ("system/cpu/online/../../node", Err(Errno::ENOTDIR)),
        ("system/cpu/online/node", Err(Errno::ENOTDIR)),
        ("system/missing/../node", Err(Errno::ENOENT)),
        ("system/cpu/cpu0/node0", Err(Errno::ENOENT)),
        ("system/cpu/cpu0", Ok(0)),
        ("bus/node", Err(Errno::ENOENT)),
        ("bus/cpu/devices/cpu0/node0", Err(Errno::ENOENT)),
        ("bus/cpu/devices/cpu0/../../node", Err(Errno::ENOENT)),
        ("bus/cpu/devices/cpu0/../../cpu", Ok(0)),
        ("root/sys/devices/system/node", Err(Errno::ENOENT)),
        ("root/sys/devices/system/node/node0", Err(Errno::ENOENT)),
        ("root/sys/devices/system/cpu", Ok(0)),
        (&climbs_to_node, Err(Errno::ENOENT)),
        (&climbs_to_cpu, Ok(0)),
        ("device-fd/climbs", Err(Errno::ENOENT)),
    ] {
        for staged in [guest.access(path, libc::F_OK).await, guest.stat(path).await] {
            let answered = match staged {
                Ok(Some(staged)) => staged.answer,
                Ok(None) => panic!("{path} is left to the executor's refusal"),
                Err(errno) => Err(errno),
            };
            assert_eq!(answered, answer, "{path}");
        }
        if answer != Err(Errno::ENOENT) {
            assert_eq!(guest.linux(path, libc::F_OK), answer, "Linux: {path}");
        }
    }
    // Below a descriptor of any directory the name is replaced, whether or
    // not this host has it.
    for (path, directory, given) in [
        (
            "root/sys/devices/system/node".to_owned(),
            root.as_raw_fd(),
            "sys/devices/system/----".to_owned(),
        ),
        (
            climbs_to_node,
            device.as_raw_fd(),
            format!("{up}sys/devices/system/----"),
        ),
    ] {
        let staged = guest.access(&path, libc::F_OK).await.unwrap().unwrap();
        assert_eq!((staged.directory, staged.path), (directory, given.into()));
    }
    // A directory on the way that may not be searched comes first.
    let closed = guest.path("device/closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let through = format!("device-fd/closed/../{up}sys/devices/system/node");
    let searched = match guest.linux(&through, libc::F_OK) {
        Err(Errno::EACCES) => Err(Errno::EACCES),
        // This user's capabilities search any directory.
        _ => Err(Errno::ENOENT),
    };
    guest.answers_with(&through, searched).await;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    // The kernel is given a name sysfs has not, so that it says what a lookup
    // of a missing name is there, for a call that would make it too.
    guest.link("node", format!("/proc/self/fd/{system}/node"));
    let staged = guest.access("node", libc::F_OK).await.unwrap().unwrap();
    assert_eq!((staged.directory, &staged.path[..]), (system, &b"----"[..]));
    let makes = (libc::O_CREAT | libc::O_WRONLY) as usize;
    let node = guest.spelled("system/node");
    let values = [
        libc::AT_FDCWD as usize,
        node.as_ptr() as usize,
        makes,
        0,
        0,
        0,
    ];
    let staged = guest.staged(Sysno::openat, values).await.unwrap().unwrap();
    assert_eq!((staged.directory, &staged.path[..]), (system, &b"----"[..]));
    // A directory of the guest's own mounted there has what it holds.
    guest.answers(|call, values, answer| {
        if call == Sysno::newfstatat && answer.is_ok() {
            // SAFETY: the call filled the `stat` at its third argument.
            unsafe { (*(values[2] as *mut libc::stat)).st_dev += 1 };
        }
        answer
    });
    let staged = guest.access("node", libc::F_OK).await.unwrap().unwrap();
    assert_eq!((staged.directory, &staged.path[..]), (system, &b"node"[..]));
}

/// Which names are below a directory whose path the backend does not say
/// cannot be told, so the call is refused, however the descriptor is spelled.
/// Below a file there are none, and the kernel says so.
#[tokio::test]
async fn a_path_below_a_directory_of_unknown_path_is_refused() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let file = guest.opens(&guest.path("device/vendor"), libc::O_RDONLY);
    guest.link(
        "directory",
        format!("/proc/self/fd/{}/vendor", device.as_raw_fd()),
    );
    guest.link("file", format!("/proc/self/fd/{}/vendor", file.as_raw_fd()));
    guest.guest.link_paths.clear();
    let spelled = SPELLED.map(|links| format!("{links}{}/vendor", device.as_raw_fd()));
    for path in ["directory".to_owned()].into_iter().chain(spelled) {
        assert_eq!(guest.linux(&path, libc::F_OK), Ok(0), "Linux: {path}");
        assert_eq!(
            guest.access(&path, libc::F_OK).await,
            Err(Errno::ELOOP),
            "{path}"
        );
    }
    guest.answers_as_linux("file", Err(Errno::ENOTDIR)).await;
}

/// Once the walk has met a descriptor, a question that cannot be asked
/// refuses the call, whichever it is: the executor would answer a descriptor
/// the guest spells itself ([`LinkGuest::is_not_resolved_as_spelled`]).
#[tokio::test]
async fn a_walk_that_loses_its_page_is_refused_past_a_descriptor() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let system = guest.opens(
        std::path::Path::new("/sys/devices/system"),
        libc::O_PATH | libc::O_DIRECTORY,
    );
    let fd = device.as_raw_fd();
    guest.link("way", format!("/proc/self/fd/{fd}"));
    for path in [
        format!("/proc/self/fd/{fd}/alias"),
        format!("/proc/self/fd/{fd}/"),
        format!("/proc/self/fd/{}/node", system.as_raw_fd()),
    ] {
        guest.guest.answers = None;
        let whole = guest.access(&path, libc::F_OK).await;
        assert!(matches!(whole, Ok(Some(_))), "{path}: {whole:?}");
        // Without the page of each question in turn, up to the last.
        for lost in 0.. {
            let mut pages = 0;
            let was_lost = Arc::new(AtomicBool::new(false));
            let loses = was_lost.clone();
            guest.answers(move |call, values, answer| {
                if call != Sysno::mmap {
                    return answer;
                }
                pages += 1;
                if pages != lost + 1 {
                    return answer;
                }
                loses.store(true, Ordering::SeqCst);
                // SAFETY: the page the call just mapped, which nothing has.
                unsafe { libc::munmap(answer.unwrap() as *mut _, values[1]) };
                Err(Errno::ENOMEM)
            });
            let answer = guest.access(&path, libc::F_OK).await;
            if !was_lost.load(Ordering::SeqCst) {
                assert!(lost > 0, "{path} asks nothing");
                assert_eq!(answer, whole, "{path}");
                break;
            }
            assert_eq!(answer, Err(Errno::ELOOP), "{path}, question {lost}");
        }
    }
    // Before the descriptor nothing is decided, and the executor refuses the
    // descriptor link behind the ordinary one.
    guest.answers(|call, _, answer| {
        if call == Sysno::readlinkat {
            return Err(Errno::EIO);
        }
        answer
    });
    assert_eq!(guest.access("way/vendor", libc::F_OK).await, Ok(None));
}

/// One count of 40 covers the lookup, whichever way it is spelled: the links
/// below a descriptor the call spells itself, a last link behind names too
/// long for a small buffer, and a link whose target is.
#[tokio::test]
async fn every_spelling_shares_one_count_of_links() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.chain("device/chain", "vendor", 39);
    guest
        .answers_with(&format!("/proc/self/fd/{fd}/chain38"), Ok(0))
        .await;
    guest
        .answers_as_linux(&format!("/proc/self/fd/{fd}/chain39"), Err(Errno::ELOOP))
        .await;
    let long = ["a", "b", "c"].map(|name| name.repeat(200)).join("/");
    std::fs::create_dir_all(guest.path("device").join(&long)).unwrap();
    guest.link(&format!("device/{long}/last"), "../../../vendor");
    guest.chain("prefix", &format!("/proc/self/fd/{fd}/{long}/last"), 38);
    guest.answers_with("prefix37", Ok(0)).await;
    guest.answers_as_linux("prefix38", Err(Errno::ELOOP)).await;
    let target = format!("/proc/self/fd/{fd}/{}vendor", "./".repeat(1500));
    guest.chain("target", &target, 39);
    guest.answers_with("target38", Ok(0)).await;
    guest.answers_as_linux("target39", Err(Errno::ELOOP)).await;
}

/// Linux follows `self`, looks the descriptor's name up, and only then
/// follows it: with the count already spent a name that is not there is
/// `ENOENT`, and past the count `self` ends the walk before it.
#[tokio::test]
async fn a_missing_descriptor_is_looked_up_before_its_link_counts() {
    let mut guest = LinkGuest::kvm();
    for (name, number) in [
        ("closed", i32::MAX.to_string()),
        ("malformed", "0777".to_owned()),
    ] {
        guest.chain(name, &format!("/proc/self/fd/{number}/vendor"), 40);
        for (links, linux) in [(1, Errno::ENOENT), (40, Errno::ELOOP)] {
            guest
                .answers_as_linux(&format!("{name}{links}"), Err(linux))
                .await;
        }
        guest
            .answers_with(&format!("{name}39"), Err(Errno::ENOENT))
            .await;
    }
}

/// The walk starts in the directory the call names, not at a path to it:
/// one the guest holds may be under a directory it may not search, or have
/// left its name to another.
#[tokio::test]
async fn a_relative_path_starts_at_the_directory_the_guest_holds() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    let holder = guest.path("holder");
    std::fs::create_dir_all(holder.join("child")).unwrap();
    guest.link("holder/child/alias", format!("/proc/self/fd/{fd}/vendor"));
    let child = guest.opens(&holder.join("child"), libc::O_PATH | libc::O_DIRECTORY);
    let from_child = [
        child.as_raw_fd() as usize,
        c"alias".as_ptr() as usize,
        libc::F_OK as usize,
        0,
        0,
        0,
    ];
    let staged = Ok(Some(Staged {
        sysno: Sysno::faccessat,
        directory: fd,
        path: b"vendor".to_vec(),
        answer: Ok(0),
    }));
    std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unsearchable = guest.staged(Sysno::faccessat, from_child).await;
    std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(unsearchable, staged);
    std::fs::rename(holder.join("child"), holder.join("moved")).unwrap();
    std::fs::create_dir(holder.join("child")).unwrap();
    guest.link("holder/child/alias", format!("/proc/self/fd/{fd}/missing"));
    assert_eq!(guest.staged(Sysno::faccessat, from_child).await, staged);
}

/// A `/` after a descriptor link asks for a directory and searches none; a
/// `/.` looks `.` up in it. The two differ for a caller who may not.
#[tokio::test]
async fn a_final_slash_does_not_search_the_descriptors_directory() {
    let mut guest = LinkGuest::kvm();
    let closed = guest.path("closed");
    std::fs::create_dir(&closed).unwrap();
    let held = guest.opens(&closed, libc::O_PATH | libc::O_DIRECTORY);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let fd = held.as_raw_fd();
    guest.link("slash", format!("/proc/self/fd/{fd}/"));
    guest.link("dot", format!("/proc/self/fd/{fd}/."));
    guest.link("exact", format!("/proc/self/fd/{fd}"));
    for path in ["slash", "slash/", "exact/", "exact//"] {
        guest.answers_as_linux(path, Ok(0)).await;
    }
    // `EACCES`, except for a caller whose capabilities search any directory.
    let searched = guest.linux("dot", libc::F_OK);
    for path in ["dot", "exact/."] {
        guest.answers_as_linux(path, searched).await;
    }
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A handler's own `lstat` of a path it was given sees what the guest's
/// does: a final `/` follows the descriptor link to the directory.
#[tokio::test]
async fn an_auxiliary_lstat_follows_a_final_slash() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    guest.link("exact", format!("/proc/self/fd/{}", device.as_raw_fd()));
    guest.link(
        "whole",
        format!("/proc/self/fd/{}/alias", device.as_raw_fd()),
    );
    for (path, kind) in [
        ("exact/", libc::S_IFDIR),
        ("whole", libc::S_IFLNK),
        ("exact/alias", libc::S_IFLNK),
        ("exact/vendor", libc::S_IFREG),
    ] {
        let spelled = guest.spelled(path);
        let spelled = PathPtr::from_ptr(spelled.as_ptr()).unwrap();
        let inputs = [Some(spelled), None];
        let stat = Detcore::inject_lstatat(&mut guest.guest, libc::AT_FDCWD, spelled, inputs);
        let stat = stat.await.unwrap();
        assert_eq!(stat.st_mode & libc::S_IFMT, kind, "{path}");
    }
}

/// Linux bounds the path a call gives and each link's target, not the walk
/// they make together. Names that change nothing never count here either. A
/// walk through more names than a path holds is refused past a descriptor,
/// however it is spelled: the executor would go on where the walk could not,
/// to a name the machine does not have, say. A path the guest itself gave too
/// long is left to the backend, which answers after the call's own arguments.
#[tokio::test]
async fn a_walk_may_be_longer_than_a_path() {
    let mut guest = LinkGuest::kvm();
    let device = guest.device();
    let fd = device.as_raw_fd();
    guest.link(
        "noisy",
        format!("{}/proc/self/fd/{fd}/vendor", "/.".repeat(2000)),
    );
    guest.link("again", format!("{}noisy", "./".repeat(2000)));
    let spelled = format!("{}again", "./".repeat(900));
    guest.answers_as_linux(&spelled, Ok(0)).await;

    let long = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"]
        .map(|name| name.repeat(200))
        .join("/");
    std::fs::create_dir_all(guest.path("device").join(&long)).unwrap();
    let back = format!("{}{long}/../../vendor", "../".repeat(11));
    guest.link(&format!("device/{long}/back"), &back);
    guest.link(
        &format!("device/{}/vendor", &long[..long.len() - 402]),
        "/dev/null",
    );
    let up = "../".repeat(10 + guest.path("device").components().count());
    let again = format!("{}{long}/{up}sys/devices/system", "../".repeat(11));
    guest.link(&format!("device/{long}/node"), format!("{again}/node"));
    guest.link(&format!("device/{long}/cpu"), format!("{again}/cpu"));
    guest.link(
        &format!("device/{long}/file"),
        format!("{}vendor/{long}", "../".repeat(11)),
    );
    guest.link("way", format!("/proc/self/fd/{fd}"));
    let spelled = format!("/proc/self/fd/{fd}");
    for (name, linux) in [
        ("back", Some(Ok(0))),
        ("cpu", Some(Ok(0))),
        ("node", None),
        ("file", Some(Err(Errno::ENOTDIR))),
    ] {
        for path in ["way", &spelled].map(|way| format!("{way}/{long}/{name}")) {
            if let Some(linux) = linux {
                assert_eq!(guest.linux(&path, libc::F_OK), linux, "Linux: {name}");
            }
            assert_eq!(
                guest.access(&path, libc::F_OK).await,
                Err(Errno::ELOOP),
                "{name}"
            );
        }
    }

    let too_long = format!("/proc/self/fd/{fd}/{}vendor", "./".repeat(2100));
    for (mode, linux) in [(libc::F_OK, Errno::ENAMETOOLONG), (0o10, Errno::EINVAL)] {
        assert_eq!(guest.linux(&too_long, mode), Err(linux), "Linux: {mode:#o}");
        assert_eq!(guest.access(&too_long, mode).await, Ok(None), "{mode:#o}");
    }
}

/// Where the guest's kernel resolves the caller's links itself (ptrace),
/// `access` stays the guest's call however it spells the link, and no link is
/// read; so it does in a recording, which holds the call the guest made.
#[tokio::test]
async fn access_is_left_to_a_kernel_that_resolves_the_callers_links() {
    for (backend, recording) in [
        (reverie::BackendCapabilities::PTRACE, false),
        (reverie::BackendCapabilities::KVM, true),
    ] {
        let mut guest = LinkGuest::new(backend);
        guest.guest.config.recordreplay_modes = recording;
        let device = guest.device();
        let target = format!("/proc/self/fd/{}/vendor", device.as_raw_fd());
        guest.link("link", &target);
        for path in [guest.spelled("link"), CString::new(target).unwrap()] {
            let values = [path.as_ptr() as usize, libc::F_OK as usize, 0, 0, 0, 0];
            assert_eq!(
                guest.staged(Sysno::access, values).await,
                Ok(None),
                "{path:?}, recording: {recording}"
            );
        }
        assert!(guest.guest.injected.is_empty(), "a link was read");
    }
}
