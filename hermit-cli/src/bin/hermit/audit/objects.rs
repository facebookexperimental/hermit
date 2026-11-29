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
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use detcore::Digest;
use hermit::Error;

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

    /// Opens an existing `record_dir/objects/sha256`.
    pub(crate) fn open(record_dir: &Path) -> Result<Self, Error> {
        let path = record_dir.join(OBJECTS_DIR);
        let dir = File::open(&path)
            .map_err(|e| anyhow::anyhow!("cannot open {}: {e}", path.display()))?;
        anyhow::ensure!(
            dir.metadata()?.is_dir(),
            "{} is not a directory",
            path.display()
        );
        Ok(ObjectDir { dir })
    }

    fn open_at(&self, name: &str, flags: libc::c_int) -> std::io::Result<File> {
        let c_name = CString::new(name)?;
        // SAFETY: `c_name` is NUL-terminated and `self.dir` is an open
        // directory descriptor.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c_name.as_ptr(),
                flags | libc::O_CLOEXEC,
                0o444 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a fresh descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Copies everything `reader` yields into the store, under a temporary
    /// name and then renamed to its digest, and returns the digest and size.
    /// Storing the same bytes twice leaves one object.
    pub(crate) fn store(&self, reader: impl Read) -> Result<(Digest, u64), Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let partial = format!(
            ".partial-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut file = self
            .open_at(&partial, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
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
        let old = CString::new(partial.as_str())?;
        let new = CString::new(name.as_str())?;
        // SAFETY: both names are NUL-terminated and relative to the open
        // directory descriptor.
        let renamed = unsafe {
            libc::renameat(
                self.dir.as_raw_fd(),
                old.as_ptr(),
                self.dir.as_raw_fd(),
                new.as_ptr(),
            )
        };
        if renamed != 0 {
            let error = std::io::Error::last_os_error();
            self.remove(&partial);
            anyhow::bail!("cannot name object {name}: {error}");
        }
        Ok((digest, size))
    }

    fn remove(&self, name: &str) {
        if let Ok(c_name) = CString::new(name) {
            // SAFETY: NUL-terminated name relative to an open directory.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), c_name.as_ptr(), 0) };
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
            .open_at(name, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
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
    use super::*;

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
}
