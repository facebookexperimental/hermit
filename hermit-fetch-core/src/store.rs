/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Content-addressed store: `objects/sha256/<hex>` holds bytes named
//! by their SHA-256, mode 0444. Writes land in `objects/.partial-*`
//! temp files, are fsynced, then renamed to their digest, and the
//! directory is fsynced, so a crash cannot leave a digest-named
//! object with torn bytes or lose a committed name. A commit proves
//! the partial hashes to its digest before anything is renamed,
//! acting through one verified handle (device/inode checked at
//! open, permissions set through the handle, final name
//! confirmed to resolve to the same inode, or to a competing object proven by check()); a
//! corrupt existing object is healed by the verified partial, never
//! trusted on length. Storing the same bytes twice leaves one
//! object. A crash can orphan `.partial-*` files under `objects/`;
//! they are invisible to `contains` and `check`, and reaping them
//! is an A1b obligation (a sweep on store open lands then).

use std::fs::File;
use std::fs::Metadata;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::error::FetchError;
use crate::error::Result;
use crate::fathash::DigestSet;
use crate::fathash::Sha256Digest;
use crate::hasher::MultiHasher;

/// Where objects live, relative to a store root.
pub const OBJECTS_DIR: &str = "objects/sha256";

/// An opened content-addressed store directory.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    objects_dir: PathBuf,
}

impl Store {
    /// Create the store layout under `root` (idempotent) and open it.
    pub fn create(root: &Path) -> Result<Self> {
        let objects_dir = root.join(OBJECTS_DIR);
        std::fs::create_dir_all(&objects_dir).map_err(|e| FetchError::store(&objects_dir, e))?;
        Store::open(root)
    }

    /// Open an existing store at `root`.
    pub fn open(root: &Path) -> Result<Self> {
        let objects_dir = root.join(OBJECTS_DIR);
        let meta =
            std::fs::metadata(&objects_dir).map_err(|e| FetchError::store(&objects_dir, e))?;
        if !meta.is_dir() {
            return Err(FetchError::store(
                &objects_dir,
                std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "store objects path is not a directory",
                ),
            ));
        }
        Ok(Store {
            root: root.to_path_buf(),
            objects_dir,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn object_path(&self, digest: Sha256Digest) -> PathBuf {
        self.objects_dir.join(digest.to_string())
    }

    pub fn contains(&self, digest: Sha256Digest) -> bool {
        std::fs::symlink_metadata(self.object_path(digest))
            .is_ok_and(|meta| meta.file_type().is_file())
    }

    /// Byte length of a stored object, when present as a regular
    /// file. A symlink or other non-regular entry at the digest
    /// name is not a store-owned object and reads as absent here;
    /// `commit_partial` heals it by rename.
    pub fn object_len(&self, digest: Sha256Digest) -> Result<Option<u64>> {
        match std::fs::symlink_metadata(self.object_path(digest)) {
            Ok(meta) if meta.file_type().is_file() => Ok(Some(meta.len())),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(FetchError::store(&self.object_path(digest), e)),
        }
    }

    /// Open a stored object for reading, when present as a regular
    /// file. A symlink at the digest name is never followed: the
    /// opened handle's device and inode must equal the checked
    /// metadata's, so a name swapped between check and open
    /// refuses instead of following the link.
    pub fn open_object(&self, digest: Sha256Digest) -> Result<Option<File>> {
        let path = self.object_path(digest);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => meta,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(FetchError::store(&path, e)),
        };
        match open_verified(&path, &meta) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(FetchError::store(&path, e)),
        }
    }

    /// Create a fresh partial file under `objects/`. The caller writes
    /// and fsyncs through the returned file, then commits or discards.
    pub fn begin_partial(&self) -> Result<(File, PathBuf)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let objects_parent = self.root.join("objects");
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = objects_parent.join(format!(".partial-{}-{n}", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((file, path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(FetchError::store(&path, e)),
            }
        }
    }

    /// Commit a completed partial under `digest` (mode 0444). The
    /// partial must be a regular file this store produced
    /// (`begin_partial`): a symlink, directory, FIFO or other
    /// non-regular entry at an owned partial name refuses by name
    /// before anything opens, hashes or chmods it, so a commit can
    /// never install a link or touch a link target. Its bytes are
    /// stream-hashed and must equal `digest`, or the commit
    /// refuses by name and no object is created. When a regular
    /// object already stands at the digest, it is verified by
    /// re-hashing: a good object stands and the partial is
    /// discarded, while a corrupt one (any length) is healed by
    /// renaming the verified partial over it. A symlink or other
    /// non-regular entry at the digest name is likewise healed by
    /// rename (a directory still refuses by name through the
    /// rename error). Commit never returns Ok over bytes it did
    /// not prove. Errors before the rename leave the partial in
    /// place; discarding it (`discard_partial`) is the caller's
    /// duty. A directory-sync failure after the rename returns
    /// Err with the object already standing at its digest name
    /// and its durability unproven; the partial path no longer
    /// exists and there is nothing to discard.
    pub fn commit_partial(&self, partial: &Path, digest: Sha256Digest) -> Result<PathBuf> {
        let objects_parent = self.root.join("objects");
        let produced_here = partial.parent() == Some(objects_parent.as_path())
            && partial
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".partial-"));
        if !produced_here {
            return Err(FetchError::store(
                partial,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "partial path was not produced under this store's objects directory; \
                     create partials with begin_partial",
                ),
            ));
        }
        let partial_meta =
            std::fs::symlink_metadata(partial).map_err(|e| FetchError::store(partial, e))?;
        if !partial_meta.file_type().is_file() {
            return Err(FetchError::store(
                partial,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "partial path is not a regular file (symlink, directory or other \
                     non-regular entry); partials are regular files created by begin_partial",
                ),
            ));
        }
        let mut partial_file = open_verified(partial, &partial_meta)
            .map_err(|e| FetchError::store(partial, e))?;
        let computed = hash_reader(&mut partial_file, partial, digest)?;
        if computed.sha256 != digest {
            return Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                expected: digest.to_string(),
                actual: computed.sha256.to_string(),
            });
        }
        let target = self.object_path(digest);
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_file() => match self.check(digest) {
                Ok(_) => {
                    std::fs::remove_file(partial).map_err(|e| FetchError::store(partial, e))?;
                    return Ok(target);
                }
                Err(FetchError::DigestMismatch { .. }) => {
                    // Heal: fall through to the rename of the verified
                    // partial over the corrupt object.
                }
                Err(e) => return Err(e),
            },
            Ok(_) => {
                // Non-regular entry (symlink or other) at the digest
                // name: not store-owned bytes. Heal by rename; a
                // directory refuses by name through the rename error.
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(FetchError::store(&target, e)),
        }
        partial_file
            .sync_all()
            .map_err(|e| FetchError::store(partial, e))?;
        partial_file
            .set_permissions(std::fs::Permissions::from_mode(0o444))
            .map_err(|e| FetchError::store(partial, e))?;
        std::fs::rename(partial, &target).map_err(|e| FetchError::store(&target, e))?;
        self.verify_landed(&target, &partial_file, digest)?;
        let dir =
            File::open(&self.objects_dir).map_err(|e| FetchError::store(&self.objects_dir, e))?;
        dir.sync_all()
            .map_err(|e| FetchError::store(&self.objects_dir, e))?;
        Ok(target)
    }

    /// Confirm the object at `target` after a rename is a correct
    /// verified object for `digest`. The fast path is identity:
    /// the final name resolves to the committed handle's inode.
    /// A concurrent same-digest commit can replace the name
    /// between our rename and this check; that competing object
    /// is accepted only after the handle-based `check` proves
    /// its bytes hash to `digest`, so a wrong-content object
    /// at the name still refuses.
    fn verify_landed(&self, target: &Path, committed: &File, digest: Sha256Digest) -> Result<()> {
        let committed_id = committed
            .metadata()
            .map_err(|e| FetchError::store(target, e))?;
        let landed =
            std::fs::symlink_metadata(target).map_err(|e| FetchError::store(target, e))?;
        if landed.file_type().is_file()
            && landed.dev() == committed_id.dev()
            && landed.ino() == committed_id.ino()
        {
            return Ok(());
        }
        self.check(digest).map(|_| ())
    }

    /// Discard a partial file that will not be committed.
    pub fn discard_partial(&self, partial: &Path) -> Result<()> {
        match std::fs::remove_file(partial) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FetchError::store(partial, e)),
        }
    }

    /// Re-hash a stored object and compare it to its name. Returns the
    /// object size on success.
    pub fn check(&self, digest: Sha256Digest) -> Result<u64> {
        let path = self.object_path(digest);
        let mut file = match self.open_object(digest)? {
            Some(file) => file,
            None => {
                return Err(FetchError::ObjectMissing {
                    digest: digest.to_string(),
                });
            }
        };
        let computed = hash_reader(&mut file, &path, digest)?;
        if computed.sha256 != digest {
            return Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                expected: digest.to_string(),
                actual: computed.sha256.to_string(),
            });
        }
        Ok(computed.size)
    }
}

/// Open `path` and verify the handle is the same regular file
/// `checked` describes (device and inode equal). A name swapped
/// between the metadata check and the open — for a symlink or
/// another file — refuses instead of acting on the new target.
/// Std-only: no O_NOFOLLOW, so no new crate is needed.
fn open_verified(path: &Path, checked: &Metadata) -> std::io::Result<File> {
    let file = File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.dev() != checked.dev() || opened.ino() != checked.ino() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path no longer names the checked regular file (device/inode changed)",
        ));
    }
    Ok(file)
}

/// Stream-hash an opened handle (SHA-256 plus byte count).
/// `path` names the file for error reporting only; all reads go
/// through the handle, never a reopened path.
fn hash_reader(
    file: &mut File,
    path: &Path,
    digest: Sha256Digest,
) -> Result<crate::hasher::ComputedDigests> {
    let mut hasher = MultiHasher::for_set(&DigestSet::sha256_only(digest));
    let mut buf = [0u8; 16384];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| FetchError::store(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::hasher::compute_all;

    fn store_with(bytes: &[u8]) -> (tempfile::TempDir, Store, Sha256Digest) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store creates");
        let digest = compute_all(bytes).sha256;
        let (mut file, partial) = store.begin_partial().expect("partial");
        file.write_all(bytes).expect("write partial");
        store.commit_partial(&partial, digest).expect("commit");
        (dir, store, digest)
    }

    #[test]
    fn round_trip_and_idempotent_recommit() {
        let (_dir, store, digest) = store_with(b"hello store");
        assert!(store.contains(digest));
        assert_eq!(store.check(digest).expect("check passes"), 11);
        let mode = std::fs::metadata(store.object_path(digest))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444, "objects are read-only");
        let (mut file, partial) = store.begin_partial().expect("partial again");
        file.write_all(b"hello store").expect("rewrite");
        store.commit_partial(&partial, digest).expect("recommit");
        assert_eq!(store.check(digest).expect("still checks"), 11);
    }

    #[test]
    fn corrupt_object_is_rejected() {
        let (_dir, store, digest) = store_with(b"hello");
        let path = store.object_path(digest);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("make writable");
        std::fs::write(&path, b"HELLO").expect("corrupt bytes");
        assert!(matches!(
            store.check(digest),
            Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                ..
            })
        ));
    }

    #[test]
    fn partial_is_invisible_until_committed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"pending").sha256;
        let (mut file, partial) = store.begin_partial().expect("partial");
        file.write_all(b"pending").expect("write");
        assert!(!store.contains(digest), "partial must not count as stored");
        store.discard_partial(&partial).expect("discard");
        assert!(matches!(
            store.check(digest),
            Err(FetchError::ObjectMissing { .. })
        ));
    }

    fn write_partial(store: &Store, bytes: &[u8]) -> PathBuf {
        let (mut file, partial) = store.begin_partial().expect("partial");
        file.write_all(bytes).expect("write partial");
        partial
    }

    fn corrupt_object(store: &Store, digest: Sha256Digest, bytes: &[u8]) {
        let path = store.object_path(digest);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("make writable");
        std::fs::write(&path, bytes).expect("corrupt bytes");
    }

    #[test]
    fn wrong_bytes_commit_refuses_and_leaves_no_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"right bytes").sha256;
        let partial = write_partial(&store, b"wrong bytes");
        assert!(matches!(
            store.commit_partial(&partial, digest),
            Err(FetchError::DigestMismatch {
                algorithm: "sha256",
                ..
            })
        ));
        assert!(
            !store.contains(digest),
            "a refused commit creates no digest-named object"
        );
        assert!(
            partial.is_file(),
            "the refused partial stays for the caller's discard"
        );
    }

    #[test]
    fn discard_after_failed_commit_removes_the_partial() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"right bytes").sha256;
        let partial = write_partial(&store, b"wrong bytes");
        assert!(store.commit_partial(&partial, digest).is_err());
        store.discard_partial(&partial).expect("discard succeeds");
        assert!(!partial.exists(), "discard removed the partial");
        let good = write_partial(&store, b"right bytes");
        store
            .commit_partial(&good, digest)
            .expect("correct recommit after discard");
        assert_eq!(store.check(digest).expect("check passes"), 11);
    }

    #[test]
    fn same_length_corrupt_object_heals_on_recommit() {
        let (_dir, store, digest) = store_with(b"hello");
        corrupt_object(&store, digest, b"HELLO");
        assert!(store.check(digest).is_err(), "corruption is real");
        let partial = write_partial(&store, b"hello");
        store
            .commit_partial(&partial, digest)
            .expect("recommit heals instead of trusting length");
        assert_eq!(store.check(digest).expect("healed object checks"), 5);
        assert_eq!(
            std::fs::read(store.object_path(digest)).expect("read healed"),
            b"hello"
        );
    }

    #[test]
    fn different_length_object_heals_on_recommit() {
        let (_dir, store, digest) = store_with(b"hello");
        corrupt_object(&store, digest, b"hi");
        let partial = write_partial(&store, b"hello");
        store
            .commit_partial(&partial, digest)
            .expect("recommit heals a different-length object");
        assert_eq!(store.check(digest).expect("healed object checks"), 5);
    }

    #[test]
    fn foreign_partial_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"hello").sha256;
        let foreign = dir.path().join(".partial-foreign");
        std::fs::write(&foreign, b"hello").expect("write foreign partial");
        assert!(matches!(
            store.commit_partial(&foreign, digest),
            Err(FetchError::Store { .. })
        ));
        assert!(!store.contains(digest), "no object from a foreign partial");
        let object_named = store.object_path(digest);
        assert!(matches!(
            store.commit_partial(&object_named, digest),
            Err(FetchError::Store { .. })
        ));
    }

    #[test]
    fn symlink_partial_refuses_and_preserves_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"hello").sha256;
        let external = dir.path().join("external.bin");
        std::fs::write(&external, b"hello").expect("write external");
        std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o644))
            .expect("external mode");
        let link = dir.path().join("objects/.partial-link");
        std::os::unix::fs::symlink(&external, &link).expect("plant symlink partial");
        assert!(matches!(
            store.commit_partial(&link, digest),
            Err(FetchError::Store { .. })
        ));
        assert!(!store.contains(digest), "no object from a symlink partial");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link still there")
                .file_type()
                .is_symlink(),
            "the refused link itself was not installed or removed"
        );
        assert_eq!(
            std::fs::read(&external).expect("read external"),
            b"hello",
            "link target bytes preserved"
        );
        let mode = std::fs::metadata(&external)
            .expect("external metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "link target mode preserved (no chmod)");
    }

    #[test]
    fn symlink_object_heals_to_regular_owned_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"hello").sha256;
        let external = dir.path().join("external.bin");
        std::fs::write(&external, b"hello").expect("write external");
        std::os::unix::fs::symlink(&external, store.object_path(digest))
            .expect("plant symlink object");
        assert!(
            !store.contains(digest),
            "a symlink at the digest name is not a store-owned object"
        );
        assert_eq!(store.object_len(digest).expect("object_len reads"), None);
        let partial = write_partial(&store, b"hello");
        store
            .commit_partial(&partial, digest)
            .expect("commit heals the symlink object");
        assert!(
            std::fs::symlink_metadata(store.object_path(digest))
                .expect("object metadata")
                .file_type()
                .is_file(),
            "healed object is a regular store-owned file"
        );
        assert_eq!(store.check(digest).expect("healed object checks"), 5);
        assert_eq!(
            std::fs::read(&external).expect("read external"),
            b"hello",
            "external target untouched by the heal"
        );
    }

    #[test]
    fn open_verified_refuses_swapped_partial() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let partial = write_partial(&store, b"hello");
        let checked = std::fs::symlink_metadata(&partial).expect("checked metadata");
        let external = dir.path().join("external.bin");
        std::fs::write(&external, b"hello").expect("write external");
        std::fs::remove_file(&partial).expect("remove partial");
        std::os::unix::fs::symlink(&external, &partial).expect("swap in symlink");
        assert!(
            open_verified(&partial, &checked).is_err(),
            "a partial swapped for a symlink after the check must refuse at open"
        );
        assert!(
            std::fs::symlink_metadata(&partial)
                .expect("link still there")
                .file_type()
                .is_symlink(),
            "the refused link was not followed, installed or removed"
        );
    }

    #[test]
    fn check_verifies_through_opened_handle() {
        let (_dir, store, digest) = store_with(b"hello");
        let mut handle = store
            .open_object(digest)
            .expect("open object")
            .expect("object present");
        // Swap the digest name for a symlink to matching bytes:
        // verification through the already-open handle still
        // proves the original inode, while a fresh check()
        // refuses the link by name instead of following it.
        let path = store.object_path(digest);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("make writable");
        std::fs::remove_file(&path).expect("remove object name");
        let external = path.with_file_name("external.bin");
        std::fs::write(&external, b"hello").expect("write external");
        std::os::unix::fs::symlink(&external, &path).expect("plant symlink object");
        let computed = hash_reader(&mut handle, &path, digest).expect("hash through handle");
        assert_eq!(computed.sha256, digest, "handle still proves the original bytes");
        assert_eq!(computed.size, 5);
        assert!(
            matches!(
                store.check(digest),
                Err(FetchError::ObjectMissing { .. })
            ),
            "check() must not follow the swapped symlink"
        );
    }

    #[test]
    fn verify_landed_accepts_concurrent_correct_object() {
        // Deterministic same-digest competition, no threads: a
        // correct object from another committer already stands
        // at the name; our committed handle names a different
        // inode, yet verification passes through check().
        let (_dir, store, digest) = store_with(b"hello");
        let partial = write_partial(&store, b"hello");
        let meta = std::fs::symlink_metadata(&partial).expect("partial metadata");
        let handle = open_verified(&partial, &meta).expect("open partial");
        store
            .verify_landed(&store.object_path(digest), &handle, digest)
            .expect("competing correct object verifies");
        // And the full second commit of the same digest is Ok.
        store
            .commit_partial(&partial, digest)
            .expect("second same-digest commit is Ok");
        assert_eq!(store.check(digest).expect("object checks"), 5);
    }

    #[test]
    fn verify_landed_refuses_wrong_content_object() {
        let (_dir, store, digest) = store_with(b"hello");
        corrupt_object(&store, digest, b"HELLO");
        let partial = write_partial(&store, b"hello");
        let meta = std::fs::symlink_metadata(&partial).expect("partial metadata");
        let handle = open_verified(&partial, &meta).expect("open partial");
        assert!(
            matches!(
                store.verify_landed(&store.object_path(digest), &handle, digest),
                Err(FetchError::DigestMismatch {
                    algorithm: "sha256",
                    ..
                })
            ),
            "a wrong-content object at the name still refuses"
        );
    }

    #[test]
    fn object_len_ignores_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path()).expect("store");
        let digest = compute_all(b"hello").sha256;
        std::fs::create_dir(store.object_path(digest)).expect("plant directory");
        assert!(!store.contains(digest));
        assert_eq!(store.object_len(digest).expect("object_len reads"), None);
        let partial = write_partial(&store, b"hello");
        assert!(
            store.commit_partial(&partial, digest).is_err(),
            "committing onto a directory refuses by name"
        );
    }
}
