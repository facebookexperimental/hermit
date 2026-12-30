/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Expensive one-time host qualifications, cached so that a later run
//! reuses the verdict instead of measuring the host again
//! (<https://github.com/rrnewton/hermit/issues/4515>). A whole
//! qualification cached through [`default_path`] goes in the user's cache
//! directory (`$XDG_CACHE_HOME/hermit/`, by default `~/.cache/hermit/`);
//! the xstate probe's per-boot files, its calibration sub-result included,
//! live beside its lock in the coordination directory instead
//! ([`calibration_cache_path`]).
//!
//! Each qualification is one file holding one verdict and the key it was
//! measured under: the kernel release, the boot, the CPU (vendor, family,
//! model, stepping, microcode), the Hermit binary that measured it, this
//! cache's schema and the qualification's own inputs. A reboot, a kernel or
//! CPU change, a microcode update, a rebuilt or reinstalled Hermit, or new
//! inputs miss and measure again, apart from the probe's two
//! code-version-guarded files below. Only verdicts that depend on the host alone
//! belong here: nothing in the key can tell a chroot or container from the
//! host, so a check whose answer depends on the caller's sandbox (namespaces,
//! ptrace, seccomp) must run every time instead. Each qualification decides
//! which of its verdicts are stable facts of the key and so may be stored;
//! a verdict host load or timing can change is never one of them. The cache
//! is best effort: a missing, unreadable, oversized,
//! non-regular, corrupt or unwritable file is a miss, never a failure.

use std::fs;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Bumped whenever what a cached verdict means changes, which discards every
/// older file.
const SCHEMA: u32 = 1;

/// The largest cache file read; a larger one is a miss.
const MAX_FILE_BYTES: u64 = 1 << 20;

/// The host facts a cached verdict holds for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostKey {
    pub(crate) kernel_release: String,
    pub(crate) boot_id: String,
    pub(crate) cpu: String,
    pub(crate) microcode: String,
    /// The running Hermit binary's GNU build ID (or, without one, its
    /// device, inode, size and modification time): a qualification's own
    /// code is part of what it certifies, so a verdict measured by another
    /// build is never reused, even one copied in place with its mtime kept.
    /// Two xstate probe files are the exceptions: its calibration cache
    /// and its stored refusal, both host properties guarded instead by
    /// their own keys and the probe code version
    /// (`xstate_probe::CalibrationKey`).
    pub(crate) hermit_binary: String,
}

fn read_trimmed(path: &str) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

impl HostKey {
    /// This host's key: `uname`, the boot id, CPUID and the microcode
    /// revision, a few constant-time reads.
    pub(crate) fn current() -> Self {
        Self {
            kernel_release: nix::sys::utsname::uname()
                .map(|uts| uts.release().to_string_lossy().into_owned())
                .unwrap_or_default(),
            boot_id: read_trimmed("/proc/sys/kernel/random/boot_id"),
            cpu: cpu_signature(),
            microcode: read_trimmed("/sys/devices/system/cpu/cpu0/microcode/version"),
            hermit_binary: build_id().unwrap_or_else(binary_identity),
        }
    }
}

/// The running executable's GNU build ID (`NT_GNU_BUILD_ID`), read from its
/// own `PT_NOTE` segments in memory, as lowercase hex.
fn build_id() -> Option<String> {
    unsafe extern "C" fn first_object(
        info: *mut libc::dl_phdr_info,
        _size: usize,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        // SAFETY: dl_iterate_phdr passes a valid info for the object it
        // reports, and `data` is the `Option<String>` below. The first object
        // it reports is the executable; its notes are mapped where its
        // program headers say.
        unsafe {
            let info = &*info;
            let found = &mut *(data as *mut Option<String>);
            let headers = std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum));
            for header in headers
                .iter()
                .filter(|header| header.p_type == libc::PT_NOTE)
            {
                let start = (info.dlpi_addr as usize + header.p_vaddr as usize) as *const u8;
                let notes = std::slice::from_raw_parts(start, header.p_memsz as usize);
                if let Some(id) = gnu_build_id(notes) {
                    *found = Some(id);
                    break;
                }
            }
        }
        1
    }
    let mut found: Option<String> = None;
    // SAFETY: the callback only reads the reported object's mapped notes.
    unsafe {
        libc::dl_iterate_phdr(
            Some(first_object),
            (&mut found as *mut Option<String>).cast::<libc::c_void>(),
        );
    }
    found
}

/// The `NT_GNU_BUILD_ID` descriptor among ELF `notes`, as lowercase hex.
fn gnu_build_id(notes: &[u8]) -> Option<String> {
    let word = |at: usize| -> Option<usize> {
        Some(u32::from_ne_bytes(notes.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let mut at = 0;
    while at + 12 <= notes.len() {
        let (name_size, desc_size, kind) = (word(at)?, word(at + 4)?, word(at + 8)?);
        let name = at + 12;
        let desc = name + name_size.next_multiple_of(4);
        let next = desc + desc_size.next_multiple_of(4);
        if next > notes.len() {
            return None;
        }
        if kind == 3 && notes.get(name..name + name_size)? == b"GNU\0" {
            let id = &notes[desc..desc + desc_size];
            return Some(id.iter().map(|byte| format!("{byte:02x}")).collect());
        }
        at = next;
    }
    None
}

/// `/proc/self/exe`'s device, inode, size and modification time.
fn binary_identity() -> String {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self/exe")
        .map(|m| {
            format!(
                "{}:{}:{}:{}.{}",
                m.dev(),
                m.ino(),
                m.size(),
                m.mtime(),
                m.mtime_nsec()
            )
        })
        .unwrap_or_default()
}

/// The CPU's vendor, family, model and stepping, from CPUID leaves 0 and 1.
#[cfg(target_arch = "x86_64")]
fn cpu_signature() -> String {
    // CPUID leaves 0 and 1 exist on every x86_64 CPU.
    let (leaf0, leaf1) = (std::arch::x86_64::__cpuid(0), std::arch::x86_64::__cpuid(1));
    signature_of([leaf0.ebx, leaf0.edx, leaf0.ecx], leaf1.eax)
}

/// The vendor, family, model and stepping that CPUID leaf 0's vendor words
/// and leaf 1's EAX name, as Linux's `/proc/cpuinfo` decodes them.
fn signature_of(vendor_words: [u32; 3], eax: u32) -> String {
    let vendor: Vec<u8> = vendor_words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let base_family = (eax >> 8) & 0xf;
    let family = if base_family == 0xf {
        base_family + ((eax >> 20) & 0xff)
    } else {
        base_family
    };
    let model = if base_family == 0x6 || base_family == 0xf {
        ((eax >> 12) & 0xf0) | ((eax >> 4) & 0xf)
    } else {
        (eax >> 4) & 0xf
    };
    format!(
        "{} family {family:#x} model {model:#x} stepping {:#x}",
        String::from_utf8_lossy(&vendor),
        eax & 0xf
    )
}

#[cfg(not(target_arch = "x86_64"))]
fn cpu_signature() -> String {
    String::new()
}

/// One qualification's file, keyed by `K` ([`HostKey`] for whole
/// qualifications, the probe's own calibration key for its sub-result).
#[derive(Debug, Serialize, Deserialize)]
struct Entry<K, T> {
    schema: u32,
    host: K,
    /// The qualification's own inputs, as it describes them.
    inputs: String,
    verdict: T,
}

/// Where a qualification named `name` is cached, or `None` without a home
/// directory. The file name carries [`binary_suffix`], so two Hermit
/// builds sharing one cache directory keep separate verdicts instead of
/// overwriting each other's on every run (issue 452); the
/// host key inside the file still binds the verdict to the binary that
/// measured it.
pub(crate) fn default_path(name: &str) -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| {
        dir.join("hermit")
            .join(format!("{name}-{}.json", binary_suffix()))
    })
}

/// Where the xstate probe's calibration sub-result is cached: beside the
/// probe lock and the decided verdict in the coordination (runtime)
/// directory, never under the cache home. The calibration key already
/// binds the boot, so a cache-home file could never be reused across a
/// reboot; it only split one per-boot verdict across two directories and
/// left the calibration behind in a directory the decided verdict's own
/// contract keeps clean. The runtime directory is the same deliberate,
/// named exemption from per-test cache isolation the lock already takes:
/// the binding is one host fact for every process of this user, and the
/// probe re-judges the stored sums on every load. Unlike [`default_path`]
/// the name carries no binary suffix, because the binding is a host
/// property shared by every build, and the probe code-digest prefix keeps
/// two probe versions on one host from overwriting each other (issue
/// 452's thrash in the other direction). It does carry the user, like the
/// lock and the decided file beside it, because the coordination
/// directory can fall back to a shared temporary directory. The entry's
/// key inside still binds.
pub(crate) fn calibration_cache_path(digest_prefix: &str) -> PathBuf {
    calibration_cache_path_in(
        &coordination_dir(),
        nix::unistd::getuid().as_raw(),
        digest_prefix,
    )
}

/// [`calibration_cache_path`] with its directory and user named, for tests.
fn calibration_cache_path_in(directory: &Path, uid: u32, digest_prefix: &str) -> PathBuf {
    directory.join(format!(
        "hermit-cpu-profile-calibration-{uid}-{digest_prefix}.json"
    ))
}

/// A short filename-safe token naming the running Hermit binary: the
/// first 16 hex digits of its GNU build ID, or, without one, its file
/// identity ([`binary_identity`]) with every non-alphanumeric byte
/// replaced by `-`, truncated. Stable across processes of one binary;
/// distinct binaries get distinct tokens with overwhelming likelihood,
/// and a collision only costs a cache miss, because the entry's host
/// key still has to match exactly ([`load`]).
pub(crate) fn binary_suffix() -> &'static str {
    static SUFFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SUFFIX.get_or_init(|| match build_id() {
        Some(id) => id.chars().take(16).collect(),
        None => binary_identity()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(32)
            .collect(),
    })
}

/// The directory holding the probe's per-user coordination files (its
/// serialization lock, the decided verdict and the calibration beside it):
/// the user's runtime directory
/// (`$XDG_RUNTIME_DIR`) where there is a usable one, else the
/// temporary directory. The runtime directory is the same for every
/// process of one user on one host, where `TMPDIR` is routinely set
/// per test or per sandbox; coordination files under a per-test
/// `TMPDIR` serialize nothing, and concurrent probes then switch
/// each other out until they all refuse. A runtime directory that
/// is missing, not a directory, owned by another user, or not
/// writable is not usable: sandboxes routinely forward a stale
/// `XDG_RUNTIME_DIR` naming no such directory, and coordination
/// files there would fail on every run, so those fall back too.
pub(crate) fn coordination_dir() -> PathBuf {
    coordination_dir_from(dirs::runtime_dir(), nix::unistd::geteuid().as_raw())
}

/// [`coordination_dir`] with the runtime-directory candidate and the
/// effective user named, for tests.
fn coordination_dir_from(runtime_dir: Option<PathBuf>, euid: u32) -> PathBuf {
    match runtime_dir {
        Some(dir) if runtime_dir_usable(&dir, euid) => dir,
        _ => std::env::temp_dir(),
    }
}

/// Whether `dir` can hold this user's coordination files: it exists,
/// is a directory, is owned by `euid`, and this process may create
/// files in it (write plus search permission).
fn runtime_dir_usable(dir: &Path, euid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = fs::metadata(dir) else {
        return false;
    };
    metadata.is_dir()
        && metadata.uid() == euid
        && nix::unistd::access(
            dir,
            nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK,
        )
        .is_ok()
}

/// Why [`load_entry`] found no usable verdict. Every case is a miss, never
/// a failure; callers that must name the reason match on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadMiss {
    /// No file at the path.
    Absent,
    /// Present but not readable as a regular, owner-matched, bounded file.
    Unreadable,
    /// Read, but not a well-formed entry.
    Corrupt,
    /// An entry of another cache schema.
    Schema,
    /// A usable entry for another host key or inputs ([`load_checked`]).
    OtherKey,
}

impl std::fmt::Display for LoadMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadMiss::Absent => write!(f, "no cache file"),
            LoadMiss::Unreadable => write!(
                f,
                "cache file unreadable, non-regular, oversized or foreign-owned"
            ),
            LoadMiss::Corrupt => write!(f, "cache file does not parse as an entry"),
            LoadMiss::Schema => write!(f, "cache file of another schema"),
            LoadMiss::OtherKey => write!(f, "cache file for another key"),
        }
    }
}

/// The entry cached at `path` - its key, inputs and verdict - or why there
/// is no usable one. The caller compares the key; a mismatch is its own
/// named miss, never folded into these.
pub(crate) fn load_entry<K: DeserializeOwned, T: DeserializeOwned>(
    path: &Path,
) -> Result<(K, String, T), LoadMiss> {
    let bytes = read_bounded_typed(path)?;
    let entry: Entry<K, T> = serde_json::from_slice(&bytes).map_err(|_| LoadMiss::Corrupt)?;
    if entry.schema != SCHEMA {
        return Err(LoadMiss::Schema);
    }
    Ok((entry.host, entry.inputs, entry.verdict))
}

impl LoadMiss {
    /// A short stable name, so a caller can count each fail-closed case.
    pub(crate) fn name(self) -> &'static str {
        match self {
            LoadMiss::Absent => "missing",
            LoadMiss::Unreadable => "unusable",
            LoadMiss::Corrupt => "corrupt",
            LoadMiss::Schema => "schema",
            LoadMiss::OtherKey => "other-key",
        }
    }
}

/// [`load`] naming its miss case. The schema is read from the
/// JSON envelope first, so an older schema's file is Schema,
/// never Corrupt, even if its verdict would no longer parse.
pub(crate) fn load_checked<T: DeserializeOwned>(
    path: &Path,
    host: &HostKey,
    inputs: &str,
) -> Result<T, LoadMiss> {
    if !path.exists() {
        return Err(LoadMiss::Absent);
    }
    let bytes = read_bounded(path).ok_or(LoadMiss::Unreadable)?;
    let envelope: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| LoadMiss::Corrupt)?;
    if envelope.get("schema").and_then(|s| s.as_u64()) != Some(u64::from(SCHEMA)) {
        return Err(LoadMiss::Schema);
    }
    let entry: Entry<HostKey, T> =
        serde_json::from_value(envelope).map_err(|_| LoadMiss::Corrupt)?;
    if entry.host != *host || entry.inputs != inputs {
        return Err(LoadMiss::OtherKey);
    }
    Ok(entry.verdict)
}

/// The verdict cached at `path` for `host` and `inputs`, if there is one.
pub(crate) fn load<T: DeserializeOwned>(path: &Path, host: &HostKey, inputs: &str) -> Option<T> {
    let bytes = read_bounded(path)?;
    let entry: Entry<HostKey, T> = serde_json::from_slice(&bytes).ok()?;
    (entry.schema == SCHEMA && entry.host == *host && entry.inputs == inputs)
        .then_some(entry.verdict)
}

/// Caches `verdict` at `path` for key `key` and `inputs`, by an atomic
/// rename of a file in the same directory, and says whether it did. A
/// failure leaves the cache as it was.
pub(crate) fn store_for<K: Serialize + Clone, T: Serialize>(
    path: &Path,
    key: &K,
    inputs: &str,
    verdict: &T,
) -> bool {
    let entry = Entry {
        schema: SCHEMA,
        host: key.clone(),
        inputs: inputs.to_owned(),
        verdict,
    };
    write_atomically(path, &entry).is_ok()
}

/// Caches `verdict` at `path` for `host` and `inputs`, by an atomic rename of
/// a file in the same directory, and says whether it did. A failure leaves
/// the cache as it was.
pub(crate) fn store<T: Serialize>(path: &Path, host: &HostKey, inputs: &str, verdict: &T) -> bool {
    store_for(path, host, inputs, verdict)
}

/// Whether a verdict could be stored at `path`: its directory exists, or can
/// be made, and this process may write it. Production uses it
/// to pick the truthful qualification warning.
pub(crate) fn writable(path: &Path) -> bool {
    path.parent().is_some_and(|directory| {
        fs::create_dir_all(directory).is_ok()
            && nix::unistd::access(directory, nix::unistd::AccessFlags::W_OK).is_ok()
    })
}

/// Runs `f` holding an exclusive `flock` on `<path>.lock`, so that processes
/// that miss at once measure one at a time and the later ones can find the
/// first one's verdict. Without a lock file that is a regular file `f` runs
/// unlocked; the open neither blocks on a FIFO nor follows a link.
pub(crate) fn locked<R>(path: &Path, f: impl FnOnce() -> R) -> R {
    use std::os::fd::AsRawFd;
    let lock = path.parent().and_then(|directory| {
        fs::create_dir_all(directory).ok()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.with_extension("lock"))
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        // SAFETY: the descriptor is open for the duration of the call.
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(file)
    });
    let result = f();
    drop(lock);
    result
}

/// Reads `path` if it is a regular file of at most [`MAX_FILE_BYTES`] that
/// this process's user owns. The open neither blocks on a FIFO nor follows a
/// symbolic link.
fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    read_bounded_as(path, nix::unistd::geteuid().as_raw())
}

/// [`read_bounded`] naming why there is nothing usable: an absent file is
/// [`LoadMiss::Absent`], every other refusal [`LoadMiss::Unreadable`].
fn read_bounded_typed(path: &Path) -> Result<Vec<u8>, LoadMiss> {
    use std::os::unix::fs::MetadataExt;
    let owner = nix::unistd::geteuid().as_raw();
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LoadMiss::Absent);
        }
        Err(_) => return Err(LoadMiss::Unreadable),
    };
    let metadata = file.metadata().map_err(|_| LoadMiss::Unreadable)?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES || metadata.uid() != owner {
        return Err(LoadMiss::Unreadable);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| LoadMiss::Unreadable)?;
    Ok(bytes)
}

/// [`read_bounded`] for a file that user `owner` must own.
fn read_bounded_as(path: &Path, owner: u32) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES || metadata.uid() != owner {
        return None;
    }
    // A file that grows after the check is cut at the cap, so it does not
    // parse and is a miss.
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn write_atomically<T: Serialize>(path: &Path, entry: &T) -> std::io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the cache path has no directory"))?;
    fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(&serde_json::to_vec_pretty(entry).map_err(std::io::Error::other)?)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostKey {
        HostKey {
            kernel_release: "7.1.3".into(),
            boot_id: "boot-a".into(),
            cpu: "AuthenticAMD family 0x1a model 0x11 stepping 0x0".into(),
            microcode: "0xb101054".into(),
            hermit_binary: "64768:123:456:789.0".into(),
        }
    }

    #[test]
    fn a_stored_verdict_is_loaded_for_the_same_host_and_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hermit").join("v.json");
        assert_eq!(load::<u32>(&path, &host(), "in"), None);
        store(&path, &host(), "in", &7u32);
        assert_eq!(load::<u32>(&path, &host(), "in"), Some(7));
    }

    #[test]
    fn a_change_in_any_key_field_or_input_is_a_miss() {
        type Change = fn(&mut HostKey, &mut String);
        let changes: [(&str, Change); 6] = [
            ("kernel", |h, _| h.kernel_release.push('+')),
            ("boot", |h, _| h.boot_id = "boot-b".into()),
            ("cpu", |h, _| h.cpu.push('1')),
            ("microcode", |h, _| h.microcode = "0xb101055".into()),
            ("hermit binary", |h, _| h.hermit_binary.push('1')),
            ("inputs", |_, i| i.push('+')),
        ];
        for (field, change) in changes {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("v.json");
            store(&path, &host(), "in", &7u32);
            let (mut changed, mut inputs) = (host(), "in".to_owned());
            change(&mut changed, &mut inputs);
            assert_eq!(load::<u32>(&path, &changed, &inputs), None, "{field}");
        }
    }

    #[test]
    fn an_older_schema_or_corrupt_file_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v.json");
        fs::write(&path, b"{ not json").unwrap();
        assert_eq!(load::<u32>(&path, &host(), "in"), None);
        store(&path, &host(), "in", &7u32);
        let mut older: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        older["schema"] = serde_json::json!(SCHEMA - 1);
        fs::write(&path, serde_json::to_vec(&older).unwrap()).unwrap();
        assert_eq!(load::<u32>(&path, &host(), "in"), None);
    }

    /// A FIFO at the cache path neither blocks the open nor counts as a
    /// verdict; an oversized file and a symbolic link are misses too.
    #[test]
    fn a_fifo_an_oversized_file_or_a_link_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("fifo.json");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_eq!(load::<u32>(&fifo, &host(), "in"), None);
        // A valid entry padded past the cap with whitespace, which JSON
        // allows: only the size check, not the parse, refuses it.
        let big = directory.path().join("big.json");
        store(&big, &host(), "in", &7u32);
        let mut padded = fs::read(&big).unwrap();
        padded.resize(MAX_FILE_BYTES as usize + 1, b' ');
        fs::write(&big, &padded).unwrap();
        assert_eq!(load::<u32>(&big, &host(), "in"), None);
        let real = directory.path().join("real.json");
        store(&real, &host(), "in", &7u32);
        let link = directory.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(load::<u32>(&link, &host(), "in"), None);
    }

    #[test]
    fn an_unwritable_cache_stores_nothing_and_fails_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("hermit");
        fs::write(&blocker, b"a file where the directory would go").unwrap();
        let path = blocker.join("v.json");
        assert!(!store(&path, &host(), "in", &7u32));
        assert_eq!(load::<u32>(&path, &host(), "in"), None);
    }

    /// Each key field reads what it names, compared with an independent read
    /// of the same source: `/proc/sys/kernel/osrelease`, the boot id file,
    /// `/proc/cpuinfo`'s vendor, family, model, stepping and microcode, and
    /// this test binary's own metadata.
    #[test]
    fn the_current_key_reads_this_host() {
        let host = HostKey::current();
        assert_eq!(
            host.kernel_release,
            read_trimmed("/proc/sys/kernel/osrelease")
        );
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        assert_eq!(host.boot_id, boot.trim());
        assert!(!host.boot_id.is_empty());
        let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
        let field = |name: &str| {
            cpuinfo
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    (key.trim() == name).then(|| value.trim().to_owned())
                })
                .unwrap_or_default()
        };
        #[cfg(target_arch = "x86_64")]
        {
            let number = |name: &str| field(name).parse::<u32>().unwrap();
            assert_eq!(
                host.cpu,
                format!(
                    "{} family {:#x} model {:#x} stepping {:#x}",
                    field("vendor_id"),
                    number("cpu family"),
                    number("model"),
                    number("stepping")
                )
            );
        }
        let sysfs = read_trimmed("/sys/devices/system/cpu/cpu0/microcode/version");
        assert_eq!(host.microcode, sysfs);
        if !field("microcode").is_empty() {
            assert_eq!(
                u64::from_str_radix(host.microcode.trim_start_matches("0x"), 16).unwrap(),
                u64::from_str_radix(field("microcode").trim_start_matches("0x"), 16).unwrap()
            );
        }
        // The build ID read from memory equals the one the binary on disk
        // carries, parsed independently. A binary built without a GNU
        // build ID (the validate profile's test binaries are one) falls
        // back to the file identity, exactly as `HostKey::current` does.
        use object::Object;
        let exe = fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let cache = object::read::ReadCache::new(exe);
        let parsed = object::File::parse(&cache).unwrap();
        match parsed.build_id().unwrap() {
            Some(on_disk) => {
                let hex: String = on_disk.iter().map(|byte| format!("{byte:02x}")).collect();
                assert_eq!(host.hermit_binary, hex);
            }
            None => assert_eq!(host.hermit_binary, binary_identity()),
        }
    }

    #[test]
    fn the_build_id_is_found_among_notes() {
        let note = |name: &[u8], kind: u32, desc: &[u8]| {
            let mut bytes = Vec::new();
            bytes.extend((name.len() as u32).to_ne_bytes());
            bytes.extend((desc.len() as u32).to_ne_bytes());
            bytes.extend(kind.to_ne_bytes());
            bytes.extend(name);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            bytes.extend(desc);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            bytes
        };
        let mut notes = note(b"GNU\0", 1, &[0; 16]);
        notes.extend(note(b"GNU\0", 3, &[0xc4, 0x63, 0x6a, 0xd1, 0x7d]));
        assert_eq!(gnu_build_id(&notes).as_deref(), Some("c4636ad17d"));
        assert_eq!(gnu_build_id(&note(b"GNU\0", 1, &[1, 2])), None);
        assert_eq!(gnu_build_id(&notes[..notes.len() - 4]), None);
    }

    /// A FIFO where the lock file goes is not opened for blocking: `f` runs
    /// unlocked.
    #[test]
    fn a_fifo_lock_file_runs_unlocked() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v.json");
        nix::unistd::mkfifo(&path.with_extension("lock"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_eq!(locked(&path, || 7), 7);
    }

    /// The signature decodes family, model and stepping as `/proc/cpuinfo`
    /// does, extended fields included.
    #[test]
    fn the_cpu_signature_decodes_cpuid_leaf_1() {
        let amd = [0x6874_7541, 0x6974_6e65, 0x444d_4163];
        assert_eq!(
            signature_of(amd, 0x00b4_0f15),
            "AuthenticAMD family 0x1a model 0x41 stepping 0x5"
        );
        let intel = [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
        assert_eq!(
            signature_of(intel, 0x0008_06c1),
            "GenuineIntel family 0x6 model 0x8c stepping 0x1"
        );
    }

    /// A file another user owns is a miss.
    #[test]
    fn a_file_another_user_owns_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v.json");
        store(&path, &host(), "in", &7u32);
        let me = nix::unistd::geteuid().as_raw();
        assert!(read_bounded_as(&path, me).is_some());
        assert!(read_bounded_as(&path, me.wrapping_add(1)).is_none());
    }

    /// The default cache path names the running binary, so two builds
    /// sharing one cache directory do not share one file (issue 452).
    #[test]
    fn the_default_cache_path_names_the_binary() {
        let suffix = binary_suffix();
        assert!(!suffix.is_empty());
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
        if let Some(path) = default_path("some-probe") {
            assert_eq!(
                path.file_name().unwrap().to_string_lossy(),
                format!("some-probe-{suffix}.json")
            );
        }
    }

    /// The calibration lives beside the probe lock, in the directory it is
    /// given, and its name carries the user and the probe version rather
    /// than the binary: the key binds the boot, so the cache home could
    /// never have reused it across one, and a name that started with the
    /// probe files' own prefix would read as a second verdict to the
    /// tests that count those.
    #[test]
    fn the_calibration_cache_sits_beside_the_probe_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = calibration_cache_path_in(directory.path(), 212630, "0123456789abcdef");
        assert_eq!(path.parent(), Some(directory.path()));
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "hermit-cpu-profile-calibration-212630-0123456789abcdef.json"
        );
        assert!(
            !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("hermit-xinuse-probe-"),
            "the calibration must not read as a probe verdict"
        );
        // The production path is that same name in the coordination
        // directory, which is where the lock already is.
        assert_eq!(
            calibration_cache_path("0123456789abcdef").parent(),
            Some(coordination_dir().as_path())
        );
    }

    #[test]
    fn writable_and_locked_report_and_serialize_the_cache_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hermit").join("v.json");
        assert!(writable(&path));
        assert_eq!(locked(&path, || 5), 5);
        assert!(path.with_extension("lock").is_file());
        let blocker = directory.path().join("blocked");
        fs::write(&blocker, b"a file where the directory would go").unwrap();
        assert!(!writable(&blocker.join("v.json")));
        assert_eq!(locked(&blocker.join("v.json"), || 6), 6);
    }

    /// A usable runtime directory is the coordination directory — this
    /// is what serializes probes across per-test `TMPDIR` isolation,
    /// so it must fail if `coordination_dir` ever reverts to the
    /// temporary directory unconditionally. A missing, non-directory
    /// or other-owned candidate, and no candidate at all, fall back
    /// to the temporary directory instead of failing every run.
    #[test]
    fn a_usable_runtime_dir_is_the_coordination_dir_and_an_unusable_one_falls_back() {
        let me = nix::unistd::geteuid().as_raw();
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            coordination_dir_from(Some(directory.path().to_owned()), me),
            directory.path(),
            "a usable runtime directory must be chosen over temp_dir()"
        );
        let temp = std::env::temp_dir();
        assert_eq!(coordination_dir_from(None, me), temp);
        assert_eq!(
            coordination_dir_from(Some(directory.path().join("missing")), me),
            temp,
            "a missing runtime directory falls back"
        );
        let file = directory.path().join("a-file");
        fs::write(&file, b"not a directory").unwrap();
        assert_eq!(
            coordination_dir_from(Some(file), me),
            temp,
            "a non-directory runtime path falls back"
        );
        assert_eq!(
            coordination_dir_from(Some(directory.path().to_owned()), me.wrapping_add(1)),
            temp,
            "a runtime directory owned by another user falls back"
        );
    }
}
