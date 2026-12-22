/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `DIR/objects/sha256/<hex>`: the bytes an audited run keeps, each file
//! named by its SHA-256.
//!
//! The directory is opened once, before the container starts, and every
//! object is written through that descriptor (`openat`, `renameat`): the
//! container child, which copies the kept files out while the guest's mounts
//! still exist, has the image as its root and cannot name a host path.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use detcore::Digest;
use detcore::DigestBuilder;
use hermit::Error;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::unistd::UnlinkatFlags;

/// Where the objects live, relative to a record directory.
pub(crate) const OBJECTS_DIR: &str = "objects/sha256";

/// An open `objects/sha256` directory.
#[derive(Debug)]
pub(crate) struct ObjectDir {
    dir: File,
}

/// An object that is missing or whose bytes do not have its name's digest.
#[derive(Debug)]
pub(crate) struct ObjectMismatch {
    pub(crate) name: String,
    pub(crate) detail: String,
}

impl std::fmt::Display for ObjectMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object {}: {}", self.name, self.detail)
    }
}

impl std::error::Error for ObjectMismatch {}

/// A digest computed beside the SHA-256 while
/// [`ObjectDir::store_expected`] copies bytes into the store, so that one
/// pass over the bytes serves every digest. `finish` takes `&mut self`:
/// a mismatch still reports every side digest, over exactly the bytes
/// that were read.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the first caller is hermit reproduce --fetch, the next diff"
    )
)]
pub(crate) trait SideDigester {
    /// The digest's name, as an [`ExpectedMismatch`] reports it.
    fn name(&self) -> &str;
    /// Adds the next bytes of the stream being stored.
    fn update(&mut self, bytes: &[u8]);
    /// The digest of every byte added so far.
    fn finish(&mut self) -> String;
}

/// The receipt for bytes stored under an expected digest: only
/// [`ObjectDir::store_expected`] makes one (its fields are private to
/// this module and it has no other constructor), so holding one proves
/// the object's bytes were hashed, in this process, and matched.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the first caller is hermit reproduce --fetch, the next diff"
    )
)]
pub(crate) struct StoredExpected {
    digest: Digest,
    size: u64,
    side: Vec<(String, String)>,
}

impl StoredExpected {
    /// The expected digest the object's bytes matched.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the first caller is hermit reproduce --fetch, the next diff"
        )
    )]
    pub(crate) fn digest(&self) -> Digest {
        self.digest
    }

    /// How many bytes the object holds.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the first caller is hermit reproduce --fetch, the next diff"
        )
    )]
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Each side digester's `(name, digest)`, in the order given.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the first caller is hermit reproduce --fetch, the next diff"
        )
    )]
    pub(crate) fn side(&self) -> &[(String, String)] {
        &self.side
    }
}

/// Bytes whose digest or size is not the expected one. The
/// `.partial` file's removal has been attempted and nothing was
/// renamed into the store.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the first caller is hermit reproduce --fetch, the next diff"
    )
)]
pub(crate) struct ExpectedMismatch {
    pub(crate) expected: Digest,
    pub(crate) actual: Digest,
    /// The size the caller required, when it required one: step,
    /// listing and execution records carry no size for their bytes.
    pub(crate) expected_size: Option<u64>,
    pub(crate) actual_size: u64,
    /// Every side digest computed over the bytes that arrived.
    pub(crate) side: Vec<(String, String)>,
}

impl std::fmt::Display for ExpectedMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "expected SHA-256 {}", self.expected)?;
        if let Some(size) = self.expected_size {
            write!(f, " ({size} bytes)")?;
        }
        write!(
            f,
            ", but the bytes have SHA-256 {} ({} bytes)",
            self.actual, self.actual_size
        )?;
        for (name, digest) in &self.side {
            write!(f, "; {name} {digest}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ExpectedMismatch {}

/// Why [`ObjectDir::store_expected`] stored nothing: the bytes are not
/// the expected ones ([`ExpectedMismatch`]), or storing them failed.
/// The two stay apart so a caller can refuse the first and propagate
/// the second without matching on message text.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the first caller is hermit reproduce --fetch, the next diff"
    )
)]
pub(crate) enum StoreExpectedError {
    Mismatch(ExpectedMismatch),
    Failed(Error),
}

impl std::fmt::Display for StoreExpectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreExpectedError::Mismatch(mismatch) => write!(f, "{mismatch}"),
            StoreExpectedError::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for StoreExpectedError {}

/// Reads from `reader` and writes everything it read to `writer`.
struct Tee<'a, R, W> {
    reader: R,
    writer: &'a mut W,
    size: u64,
}

impl<R: Read, W: Write> Read for Tee<'_, R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.writer.write_all(&buf[..read])?;
        self.size += read as u64;
        Ok(read)
    }
}

impl ObjectDir {
    /// Creates `record_dir/objects/sha256` and opens it.
    pub(crate) fn create(record_dir: &Path) -> Result<Self, Error> {
        let path = record_dir.join(OBJECTS_DIR);
        std::fs::create_dir_all(&path)
            .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", path.display()))?;
        Self::open(record_dir)
    }

    /// Opens an existing `record_dir/objects/sha256`, one component at a
    /// time, as a directory of the record's own: a component that is a
    /// symbolic link or not a directory (a FIFO included, which is never
    /// waited on) is refused, naming it.
    pub(crate) fn open(record_dir: &Path) -> Result<Self, Error> {
        let mut dir = File::open(record_dir)
            .map_err(|e| anyhow::anyhow!("cannot open {}: {e}", record_dir.display()))?;
        let mut path = record_dir.to_path_buf();
        for component in OBJECTS_DIR.split('/') {
            path.push(component);
            dir = open_dir_at(&dir, component).map_err(|e| match e.raw_os_error() {
                // The open has refused it already; this only names why. With
                // `O_DIRECTORY`, Linux reports a symbolic link as ENOTDIR.
                Some(libc::ENOTDIR | libc::ELOOP)
                    if std::fs::symlink_metadata(&path)
                        .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                {
                    anyhow::anyhow!(
                        "{} is a symbolic link, not a directory of the record's own",
                        path.display()
                    )
                }
                Some(libc::ENOTDIR | libc::ELOOP) => {
                    anyhow::anyhow!("{} is not a directory", path.display())
                }
                _ => anyhow::anyhow!("cannot open {}: {e}", path.display()),
            })?;
        }
        Ok(ObjectDir { dir })
    }

    fn open_at(&self, name: &str, flags: OFlag) -> std::io::Result<File> {
        let c_name = CString::new(name)?;
        let fd = nix::fcntl::openat(
            &self.dir,
            c_name.as_c_str(),
            flags | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IRGRP | Mode::S_IROTH,
        )?;
        Ok(File::from(fd))
    }

    /// Copies everything `reader` yields into the store, under a temporary
    /// name and then renamed to its digest, and returns the digest and size.
    /// Storing the same bytes twice leaves one object.
    pub(crate) fn store(&self, reader: impl Read) -> Result<(Digest, u64), Error> {
        let partial = partial_name();
        let mut file = self
            .open_at(&partial, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL)
            .map_err(|e| anyhow::anyhow!("cannot create object {partial}: {e}"))?;
        let mut tee = Tee {
            reader,
            writer: &mut file,
            size: 0,
        };
        let digest = Digest::digest_reader(&mut tee);
        let size = tee.size;
        let digest = match digest {
            Ok(digest) => digest,
            Err(error) => {
                self.remove(&partial);
                anyhow::bail!("cannot copy object {partial}: {error}");
            }
        };
        drop(file);
        let name = digest.to_string();
        self.rename_partial(&partial, &name)?;
        Ok((digest, size))
    }

    /// Copies everything `reader` yields into the store only if its
    /// SHA-256 is `expected` and, when `expected_size` is given, its
    /// size is that many bytes. The bytes are read once, to the end
    /// before anything is judged, so a mismatch reports digests of
    /// exactly the bytes that arrived. Writing to the `.partial` file
    /// stops once the stream is longer than a given `expected_size`:
    /// the mismatch is then certain, and writing known-mismatched
    /// bytes could fill the disk and turn that mismatch into a
    /// storing failure. Hashing and counting continue to the end.
    /// On a match the partial is renamed to `expected` and the receipt
    /// returned; on a mismatch the partial's removal is attempted,
    /// nothing is stored, and the error names both digests and
    /// carries every side digest. Storing the same bytes twice
    /// leaves one object.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the first caller is hermit reproduce --fetch, the next diff"
        )
    )]
    pub(crate) fn store_expected(
        &self,
        mut reader: impl Read,
        expected: &Digest,
        expected_size: Option<u64>,
        side: &mut [&mut dyn SideDigester],
    ) -> Result<StoredExpected, StoreExpectedError> {
        let partial = partial_name();
        let mut file = self
            .open_at(&partial, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL)
            .map_err(|e| {
                let message = format!("cannot create object {partial}: {e}");
                StoreExpectedError::Failed(anyhow::Error::msg(message))
            })?;
        let mut builder = DigestBuilder::default();
        let mut size = 0u64;
        let mut buffer = [0u8; 16384];
        let copied = loop {
            match reader.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(read) => {
                    size += read as u64;
                    if expected_size.is_none_or(|want| size <= want)
                        && let Err(error) = file.write_all(&buffer[..read])
                    {
                        break Err(error);
                    }
                    builder.update(&buffer[..read]);
                    for digester in side.iter_mut() {
                        digester.update(&buffer[..read]);
                    }
                }
                // A signal can interrupt a pipe read; retry it, as
                // `std::io::copy` does.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => break Err(error),
            }
        };
        if let Err(error) = copied {
            self.remove(&partial);
            return Err(StoreExpectedError::Failed(anyhow::anyhow!(
                "cannot copy object {partial}: {error}"
            )));
        }
        drop(file);
        let actual = builder.finish();
        let digests: Vec<(String, String)> = side
            .iter_mut()
            .map(|digester| (digester.name().to_owned(), digester.finish()))
            .collect();
        if actual != *expected || expected_size.is_some_and(|want| want != size) {
            self.remove(&partial);
            return Err(StoreExpectedError::Mismatch(ExpectedMismatch {
                expected: *expected,
                actual,
                expected_size,
                actual_size: size,
                side: digests,
            }));
        }
        self.rename_partial(&partial, &expected.to_string())
            .map_err(StoreExpectedError::Failed)?;
        Ok(StoredExpected {
            digest: *expected,
            size,
            side: digests,
        })
    }

    /// Renames the `.partial` file `partial` to the object `name`,
    /// removing the partial and failing by name when the rename fails.
    fn rename_partial(&self, partial: &str, name: &str) -> Result<(), Error> {
        let old = CString::new(partial)?;
        let new = CString::new(name)?;
        if let Err(errno) =
            nix::fcntl::renameat(&self.dir, old.as_c_str(), &self.dir, new.as_c_str())
        {
            let error = std::io::Error::from(errno);
            self.remove(partial);
            anyhow::bail!("cannot name object {name}: {error}");
        }
        Ok(())
    }

    fn remove(&self, name: &str) {
        if let Ok(c_name) = CString::new(name) {
            // Best effort: a name that cannot be removed stays.
            let _ = nix::unistd::unlinkat(&self.dir, c_name.as_c_str(), UnlinkatFlags::NoRemoveDir);
        }
    }

    /// Opens object `name` for reading, refusing a name that is not a
    /// SHA-256 and a file that is not regular. `O_NONBLOCK` keeps the open of
    /// a FIFO from waiting for a writer, so that a FIFO is refused like any
    /// other file that is not regular; a regular file's reads ignore it.
    fn open_object(&self, name: &str) -> Result<File, ObjectMismatch> {
        if !crate::app::manifest::is_sha256_hex(name) {
            return Err(mismatch(name, "the name is not a SHA-256".to_owned()));
        }
        let file = self
            .open_at(
                name,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            )
            .map_err(|e| mismatch(name, format!("cannot be opened: {e}")))?;
        let meta = file
            .metadata()
            .map_err(|e| mismatch(name, format!("cannot be inspected: {e}")))?;
        if !meta.is_file() {
            return Err(mismatch(name, "is not a regular file".to_owned()));
        }
        Ok(file)
    }

    /// Checks that object `name` exists, is a regular file and holds bytes
    /// whose SHA-256 is `name`, and returns its size.
    pub(crate) fn check(&self, name: &str) -> Result<u64, ObjectMismatch> {
        let mut counted = Tee {
            reader: self.open_object(name)?,
            writer: &mut std::io::sink(),
            size: 0,
        };
        let digest = Digest::digest_reader(&mut counted)
            .map_err(|e| mismatch(name, format!("cannot be read: {e}")))?;
        check_digest(name, &digest)?;
        Ok(counted.size)
    }

    /// The bytes of object `name`, read in one open and checked against its
    /// name: the bytes returned are the bytes hashed.
    pub(crate) fn read(&self, name: &str) -> Result<Vec<u8>, ObjectMismatch> {
        let mut bytes = Vec::new();
        self.open_object(name)?
            .read_to_end(&mut bytes)
            .map_err(|e| mismatch(name, format!("cannot be read: {e}")))?;
        check_digest(name, &Digest::new(&bytes))?;
        Ok(bytes)
    }
}

/// A fresh `.partial` name in the object directory, unique to this
/// process and call.
fn partial_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        ".partial-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Opens directory `name` in `parent` without following a symbolic link and
/// without waiting: with `O_DIRECTORY | O_NOFOLLOW` the open fails at once on
/// anything that is not a directory, a symbolic link and a FIFO included.
fn open_dir_at(parent: &File, name: &str) -> std::io::Result<File> {
    let c_name = CString::new(name)?;
    let fd = nix::fcntl::openat(
        parent,
        c_name.as_c_str(),
        OFlag::O_RDONLY
            | OFlag::O_DIRECTORY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

fn mismatch(name: &str, detail: String) -> ObjectMismatch {
    ObjectMismatch {
        name: name.to_owned(),
        detail,
    }
}

/// Object `name`'s bytes must have the SHA-256 `name`.
fn check_digest(name: &str, digest: &Digest) -> Result<(), ObjectMismatch> {
    if digest.to_string() == name {
        Ok(())
    } else {
        Err(mismatch(
            name,
            format!("its bytes have SHA-256 {digest}, so it was changed after it was written"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    use super::*;

    fn mkfifo(path: &Path) {
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    }

    /// A record's `objects` or `objects/sha256` that is a symbolic link, or
    /// a FIFO, is refused by name, and a FIFO is not waited on (a wait would
    /// hang this test, since nothing opens the FIFO's other end).
    #[test]
    fn an_objects_directory_that_is_a_link_or_a_fifo_is_refused_by_name() {
        let real = tempfile::TempDir::new().unwrap();
        ObjectDir::create(real.path()).unwrap();

        let linked = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(real.path().join("objects"), linked.path().join("objects"))
            .unwrap();
        let error = format!("{:#}", ObjectDir::open(linked.path()).unwrap_err());
        assert!(error.contains("objects is a symbolic link"), "{error}");

        let inner = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(inner.path().join("objects")).unwrap();
        std::os::unix::fs::symlink(
            real.path().join(OBJECTS_DIR),
            inner.path().join(OBJECTS_DIR),
        )
        .unwrap();
        let error = format!("{:#}", ObjectDir::open(inner.path()).unwrap_err());
        assert!(error.contains("sha256 is a symbolic link"), "{error}");

        let fifo = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(fifo.path().join("objects")).unwrap();
        mkfifo(&fifo.path().join(OBJECTS_DIR));
        let error = format!("{:#}", ObjectDir::open(fifo.path()).unwrap_err());
        assert!(error.contains("sha256 is not a directory"), "{error}");

        // Control: the real directory opens.
        ObjectDir::open(real.path()).unwrap();
    }

    #[test]
    fn stored_bytes_are_named_by_their_digest_and_checked() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let (digest, size) = objects.store(&b"hello"[..]).unwrap();
        assert_eq!(digest, Digest::new(b"hello"));
        assert_eq!(size, 5);
        let path = dir.path().join(OBJECTS_DIR).join(digest.to_string());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(objects.check(&digest.to_string()).unwrap(), 5);
        assert_eq!(objects.read(&digest.to_string()).unwrap(), b"hello");
        // The same bytes again leave one object and no partial file.
        objects.store(&b"hello"[..]).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path().join(OBJECTS_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(digest.to_string())]);
    }

    #[test]
    fn a_changed_or_missing_object_is_refused_by_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let (digest, _) = objects.store(&b"bytes"[..]).unwrap();
        let name = digest.to_string();
        let path = dir.path().join(OBJECTS_DIR).join(&name);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let error = objects.check(&name).unwrap_err();
        assert_eq!(error.name, name);
        assert!(error.detail.contains("changed"), "{error}");
        let absent = Digest::new(b"absent").to_string();
        assert!(
            objects
                .check(&absent)
                .unwrap_err()
                .detail
                .contains("cannot be opened")
        );
        assert!(objects.check("../escape").is_err());
    }

    /// A FIFO named like an object is refused as not a regular file, by
    /// `check` and by `read`, without waiting for a writer that never comes.
    #[test]
    fn a_fifo_named_like_an_object_is_refused_without_waiting() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let name = Digest::new(b"fifo").to_string();
        let path = dir.path().join(OBJECTS_DIR).join(&name);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(
            unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        let (done, finished) = std::sync::mpsc::channel();
        let checking = std::thread::spawn({
            let name = name.clone();
            move || {
                let checked = objects.check(&name).map(|_| ());
                let read = objects.read(&name).map(|_| ());
                done.send(()).unwrap();
                (checked, read)
            }
        });
        let wait = std::time::Duration::from_secs(10);
        if finished.recv_timeout(wait).is_err() {
            // Give the waiting open its writer, so that the test can end.
            let _writer = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path);
            let _ = finished.recv_timeout(wait);
            panic!("the object store waited {wait:?} on a FIFO named like an object");
        }
        let (checked, read) = checking.join().unwrap();
        for error in [checked.unwrap_err(), read.unwrap_err()] {
            assert!(error.detail.contains("not a regular file"), "{error}");
        }
    }

    /// `read` hashes and returns the bytes of one open of the object, so it
    /// returns what it checked. inotify counts the opens; watching closes too
    /// keeps two opens from being coalesced into one event.
    #[test]
    fn read_returns_the_bytes_of_the_one_open_it_checked() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let (digest, _) = objects.store(&b"once"[..]).unwrap();
        let name = digest.to_string();
        let path = dir.path().join(OBJECTS_DIR).join(&name);
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: plain system calls; the new descriptor is owned by `inotify`.
        let inotify = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            File::from_raw_fd(fd)
        };
        // SAFETY: an open inotify descriptor and a NUL-terminated path.
        let watch = unsafe {
            libc::inotify_add_watch(
                inotify.as_raw_fd(),
                c_path.as_ptr(),
                libc::IN_OPEN | libc::IN_CLOSE_NOWRITE,
            )
        };
        assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        assert_eq!(objects.read(&name).unwrap(), b"once");
        let mut events = vec![0u8; 4096];
        let filled = (&inotify).read(&mut events).unwrap();
        let mut opens = 0;
        let mut at = 0;
        while at < filled {
            // SAFETY: the kernel wrote whole events; read_unaligned copes with
            // the byte buffer's alignment.
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(events[at..].as_ptr().cast()) };
            if event.mask & libc::IN_OPEN != 0 {
                opens += 1;
            }
            at += std::mem::size_of::<libc::inotify_event>() + event.len as usize;
        }
        assert_eq!(opens, 1, "read opened object {name} {opens} times");
    }

    /// More bytes than one read in `store_expected` holds, so the side
    /// digesters are fed in several pieces.
    fn long_input() -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn object_names(dir: &tempfile::TempDir) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir.path().join(OBJECTS_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn stored_expected_bytes_are_named_by_their_digest_and_checked() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = long_input();
        let expected = Digest::new(&input);
        let stored = objects
            .store_expected(&input[..], &expected, Some(input.len() as u64), &mut [])
            .unwrap();
        assert_eq!(stored.digest(), expected);
        assert_eq!(stored.size(), input.len() as u64);
        assert!(stored.side().is_empty());
        let path = dir.path().join(OBJECTS_DIR).join(expected.to_string());
        assert_eq!(std::fs::read(&path).unwrap(), input);
        assert_eq!(
            objects.check(&expected.to_string()).unwrap(),
            input.len() as u64
        );
        assert_eq!(objects.read(&expected.to_string()).unwrap(), input);
        // Without a required size the same bytes store again, leaving
        // one object and no partial file.
        objects
            .store_expected(&input[..], &expected, None, &mut [])
            .unwrap();
        assert_eq!(
            object_names(&dir),
            [std::ffi::OsString::from(expected.to_string())]
        );
        // The empty bytes store under their digest too.
        let empty = Digest::new(b"");
        let stored = objects
            .store_expected(&b""[..], &empty, Some(0), &mut [])
            .unwrap();
        assert_eq!(stored.digest(), empty);
        assert_eq!(stored.size(), 0);
        assert_eq!(objects.read(&empty.to_string()).unwrap(), b"");
    }

    #[test]
    fn a_digest_mismatch_leaves_neither_the_object_nor_a_partial_and_names_both_digests() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = b"the bytes that arrived";
        let expected = Digest::new(b"the bytes that were wanted");
        let error = objects
            .store_expected(&input[..], &expected, None, &mut [])
            .unwrap_err();
        let mismatch = match error {
            StoreExpectedError::Mismatch(mismatch) => mismatch,
            other => panic!("wrong bytes must be a mismatch, got {other:?}"),
        };
        assert_eq!(mismatch.expected, expected);
        assert_eq!(mismatch.actual, Digest::new(input));
        assert_eq!(mismatch.expected_size, None);
        assert_eq!(mismatch.actual_size, input.len() as u64);
        let text = mismatch.to_string();
        assert!(text.contains(&expected.to_string()), "{text}");
        assert!(text.contains(&Digest::new(input).to_string()), "{text}");
        assert_eq!(object_names(&dir), Vec::<std::ffi::OsString>::new());
    }

    #[test]
    fn a_mismatch_against_a_stored_digest_leaves_the_stored_bytes_intact() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let good = b"the stored bytes";
        let expected = Digest::new(good);
        objects
            .store_expected(&good[..], &expected, Some(good.len() as u64), &mut [])
            .unwrap();
        let wrong = b"other bytes entirely";
        let error = objects
            .store_expected(&wrong[..], &expected, None, &mut [])
            .unwrap_err();
        match error {
            StoreExpectedError::Mismatch(mismatch) => {
                assert_eq!(mismatch.expected, expected);
                assert_eq!(mismatch.actual, Digest::new(wrong));
            }
            other => panic!("wrong bytes must be a mismatch, got {other:?}"),
        }
        assert_eq!(objects.read(&expected.to_string()).unwrap(), good);
        assert_eq!(
            object_names(&dir),
            [std::ffi::OsString::from(expected.to_string())]
        );
    }

    #[test]
    fn a_size_mismatch_is_refused_and_leaves_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = b"sized bytes";
        let expected = Digest::new(input);
        for want in [input.len() as u64 - 1, input.len() as u64 + 1] {
            let error = objects
                .store_expected(&input[..], &expected, Some(want), &mut [])
                .unwrap_err();
            match error {
                StoreExpectedError::Mismatch(mismatch) => {
                    assert_eq!(mismatch.expected, expected);
                    assert_eq!(mismatch.actual, expected);
                    assert_eq!(mismatch.expected_size, Some(want));
                    assert_eq!(mismatch.actual_size, input.len() as u64);
                }
                other => panic!("a wrong size must be a mismatch, got {other:?}"),
            }
            assert_eq!(object_names(&dir), Vec::<std::ffi::OsString>::new());
        }
    }

    /// A reader that records the largest `.partial` file it can see in
    /// the objects directory while it is being read, so a test can
    /// prove writing stopped without filling a disk.
    struct PartialWatching<'a> {
        inner: &'a [u8],
        objects_dir: std::path::PathBuf,
        largest_partial: u64,
    }

    impl Read for PartialWatching<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            for entry in std::fs::read_dir(&self.objects_dir)? {
                let entry = entry?;
                if entry.file_name().to_string_lossy().starts_with(".partial")
                    && let Ok(metadata) = entry.metadata()
                {
                    self.largest_partial = self.largest_partial.max(metadata.len());
                }
            }
            self.inner.read(buf)
        }
    }

    #[test]
    fn an_oversized_stream_stops_writing_and_still_mismatches_over_every_byte() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = long_input();
        let expected = Digest::new(&input);
        // One full read chunk fits under the expected size; the
        // second chunk crosses it, and the rest of the stream must
        // be hashed and counted, not written.
        let want = 20_000u64;
        let mut collecting = Collecting { bytes: Vec::new() };
        let mut reader = PartialWatching {
            inner: &input,
            objects_dir: dir.path().join(OBJECTS_DIR),
            largest_partial: 0,
        };
        let error = objects
            .store_expected(&mut reader, &expected, Some(want), &mut [&mut collecting])
            .unwrap_err();
        assert!(
            reader.largest_partial > 0 && reader.largest_partial <= want,
            "partial grew to {} bytes past the expected size {want}",
            reader.largest_partial
        );
        assert_eq!(collecting.bytes, input);
        match error {
            StoreExpectedError::Mismatch(mismatch) => {
                assert_eq!(mismatch.expected, expected);
                // The full stream's digest, not a prefix's: hashing
                // continued past the expected size to the end.
                assert_eq!(mismatch.actual, expected);
                assert_eq!(mismatch.expected_size, Some(want));
                assert_eq!(mismatch.actual_size, input.len() as u64);
                assert_eq!(
                    mismatch.side,
                    [("collecting".to_owned(), expected.to_string())]
                );
            }
            other => panic!("an oversized stream must be a mismatch, got {other:?}"),
        }
        assert_eq!(object_names(&dir), Vec::<std::ffi::OsString>::new());
    }

    /// A side digester that keeps every byte it is given, so a test can
    /// compare them with the stored bytes exactly.
    struct Collecting {
        bytes: Vec<u8>,
    }

    impl SideDigester for Collecting {
        fn name(&self) -> &str {
            "collecting"
        }

        fn update(&mut self, bytes: &[u8]) {
            self.bytes.extend_from_slice(bytes);
        }

        fn finish(&mut self) -> String {
            Digest::new(&self.bytes).to_string()
        }
    }

    /// A second, independent SHA-256 as a side digester.
    struct SecondSha256(DigestBuilder);

    impl SideDigester for SecondSha256 {
        fn name(&self) -> &str {
            "sha256-again"
        }

        fn update(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }

        fn finish(&mut self) -> String {
            std::mem::take(&mut self.0).finish().to_string()
        }
    }

    #[test]
    fn side_digesters_receive_exactly_the_stored_bytes() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = long_input();
        let expected = Digest::new(&input);
        let mut collecting = Collecting { bytes: Vec::new() };
        let mut second = SecondSha256(DigestBuilder::default());
        let stored = objects
            .store_expected(
                &input[..],
                &expected,
                Some(input.len() as u64),
                &mut [&mut collecting, &mut second],
            )
            .unwrap();
        assert_eq!(collecting.bytes, input);
        assert_eq!(
            stored.side(),
            [
                ("collecting".to_owned(), expected.to_string()),
                ("sha256-again".to_owned(), expected.to_string()),
            ]
        );
        assert_eq!(objects.read(&expected.to_string()).unwrap(), input);

        // A mismatch carries the side digests of the bytes that
        // arrived, and still stores nothing.
        let mut collecting = Collecting { bytes: Vec::new() };
        let wrong = Digest::new(b"wanted");
        let error = objects
            .store_expected(&input[..], &wrong, None, &mut [&mut collecting])
            .unwrap_err();
        assert_eq!(collecting.bytes, input);
        match error {
            StoreExpectedError::Mismatch(mismatch) => {
                assert_eq!(
                    mismatch.side,
                    [("collecting".to_owned(), expected.to_string())]
                );
            }
            other => panic!("wrong bytes must be a mismatch, got {other:?}"),
        }
        assert_eq!(
            object_names(&dir),
            [std::ffi::OsString::from(expected.to_string())]
        );
    }

    /// A reader that yields `left` bytes and then fails.
    struct Failing {
        left: usize,
    }

    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.left == 0 {
                return Err(std::io::Error::other("the stream broke"));
            }
            let n = self.left.min(buf.len());
            buf[..n].fill(7);
            self.left -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_reader_that_fails_leaves_no_partial() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let error = objects
            .store_expected(Failing { left: 10 }, &Digest::new(b"x"), None, &mut [])
            .unwrap_err();
        match error {
            StoreExpectedError::Failed(error) => {
                let text = format!("{error:#}");
                assert!(text.contains("the stream broke"), "{text}");
            }
            other => panic!("a broken stream must be a failure, got {other:?}"),
        }
        assert_eq!(object_names(&dir), Vec::<std::ffi::OsString>::new());
    }

    /// A reader whose first read is interrupted, as a signal interrupts
    /// a pipe read, and which then yields its bytes.
    struct Interrupting<'a> {
        interrupted: bool,
        inner: &'a [u8],
    }

    impl Read for Interrupting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            self.inner.read(buf)
        }
    }

    #[test]
    fn an_interrupted_read_is_retried() {
        let dir = tempfile::TempDir::new().unwrap();
        let objects = ObjectDir::create(dir.path()).unwrap();
        let input = long_input();
        let expected = Digest::new(&input);
        let stored = objects
            .store_expected(
                Interrupting {
                    interrupted: false,
                    inner: &input,
                },
                &expected,
                Some(input.len() as u64),
                &mut [],
            )
            .unwrap();
        assert_eq!(stored.digest(), expected);
        assert_eq!(stored.size(), input.len() as u64);
        assert_eq!(objects.read(&expected.to_string()).unwrap(), input);
    }
}
