/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The output listing, `hermit-output-listing/v1`: one entry per path in an
//! audited run's writable view, sorted by the bytes of the path.
//!
//! Each entry holds the path as the guest saw it, its kind, its permission
//! bits (setuid, setgid and sticky included), its uid and gid as the guest
//! saw them, a file's size and SHA-256 or a symlink's target, the index of
//! the first entry sharing its inode when there is more than one, and its
//! `user.*` extended attributes, each name with the SHA-256 of its value.
//!
//! Left out, each for a reason: atime (reading changes it), ctime and birth
//! time (the host kernel sets them from the host clock), inode and device
//! numbers (host identities), allocated blocks and directory sizes
//! (allocation details), directory entry order (the listing is sorted), the
//! mtime (in v1: the host copy carries host write times, not the virtual
//! times the guest saw), and extended attributes outside `user.*`: the host's
//! security module sets `security.*` labels and the guest cannot set
//! `trusted.*` from its user namespace, so those vary by host rather than by
//! what the guest did.
//!
//! A device node refuses the listing by name: no guest of an audited run can
//! make a real one, and its numbers would name host devices.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;

use detcore::Digest;
use hermit::Error;
use serde::Deserialize;
use serde::Serialize;

/// The listing format's name.
pub(crate) const LISTING_SCHEMA: &str = "hermit-output-listing/v1";

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EntryKind {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
}

impl EntryKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            EntryKind::File => "file",
            EntryKind::Dir => "dir",
            EntryKind::Symlink => "symlink",
            EntryKind::Fifo => "fifo",
            EntryKind::Socket => "socket",
        }
    }
}

/// One path of the writable view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    /// The absolute guest path, non-UTF-8 bytes escaped ([`escape_bytes`]).
    pub(crate) path: String,
    pub(crate) kind: EntryKind,
    /// The permission bits, four octal digits (`"0755"`, `"4755"`).
    pub(crate) mode: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// A file's size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) size: Option<u64>,
    /// A file's SHA-256, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<String>,
    /// A symlink's target, escaped as the path is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    /// For an entry sharing its inode with another entry, the index of the
    /// first of them in the listing; every member carries it, the first
    /// included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) link: Option<usize>,
    /// `user.*` extended attributes: each escaped name with the SHA-256 of
    /// its value, sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) xattrs: Vec<(String, String)>,
}

/// A whole listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Listing {
    /// Always [`LISTING_SCHEMA`].
    pub(crate) schema: String,
    pub(crate) entries: Vec<Entry>,
}

impl Listing {
    /// The bytes `listing.json` holds: canonical JSON, no trailing newline,
    /// so that their SHA-256 is the listing digest a step record names.
    pub(crate) fn canonical_bytes(&self) -> Result<Vec<u8>, Error> {
        super::canonical_bytes(self)
    }

    /// Parses `listing.json`, refusing another schema, unknown keys, and
    /// entries that are not in strictly increasing order of their paths'
    /// bytes, which [`Listing::entry`] relies on.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let listing: Listing =
            serde_json::from_slice(bytes).map_err(|e| anyhow::anyhow!("not a listing: {e}"))?;
        anyhow::ensure!(
            listing.schema == LISTING_SCHEMA,
            "the listing's schema is {:?}; this hermit reads {LISTING_SCHEMA:?}",
            listing.schema
        );
        for pair in listing.entries.windows(2) {
            anyhow::ensure!(
                unescape_bytes(&pair[0].path) < unescape_bytes(&pair[1].path),
                "the listing's entries are not in strictly increasing path order: {} then {}",
                pair[0].path,
                pair[1].path
            );
        }
        Ok(listing)
    }

    /// The entry at guest path `path` (escaped spelling), if any.
    pub(crate) fn entry(&self, path: &str) -> Option<&Entry> {
        self.entries
            .binary_search_by(|entry| unescape_bytes(&entry.path).cmp(&unescape_bytes(path)))
            .ok()
            .map(|index| &self.entries[index])
    }
}

/// A file the walk kept, as its record names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Kept {
    pub(crate) path: String,
    pub(crate) sha256: String,
    pub(crate) size: u64,
}

/// What the walk found: the listing, and the files it kept, sorted by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Walked {
    pub(crate) listing: Listing,
    pub(crate) kept: Vec<Kept>,
}

/// The listing refuses a device node, naming it.
#[derive(Debug)]
pub(crate) struct DeviceNodeRefusal {
    pub(crate) path: String,
}

impl std::fmt::Display for DeviceNodeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the writable view holds a device node at {}; an audited run's output cannot \
             contain one, because its numbers name host devices. Remove it before the guest \
             exits",
            self.path
        )
    }
}

impl std::error::Error for DeviceNodeRefusal {}

/// `bytes` as a string: valid UTF-8 as is, a backslash as `\\`, and every
/// byte of an invalid sequence as `\xHH`. Injective, so two different paths
/// never share a spelling.
pub(crate) fn escape_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                push_escaping_backslashes(&mut out, valid);
                return out;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                // SAFETY of the unwrap: `valid_up_to` bytes are valid UTF-8.
                push_escaping_backslashes(&mut out, std::str::from_utf8(valid).unwrap());
                let bad = error.error_len().unwrap_or(after.len());
                for byte in &after[..bad] {
                    out.push_str(&format!("\\x{byte:02x}"));
                }
                rest = &after[bad..];
            }
        }
    }
}

fn push_escaping_backslashes(out: &mut String, text: &str) {
    for c in text.chars() {
        if c == '\\' {
            out.push_str("\\\\");
        } else {
            out.push(c);
        }
    }
}

/// The bytes [`escape_bytes`] spelled as `text`. A malformed escape is kept
/// literally; only spellings `escape_bytes` produced round-trip.
pub(crate) fn unescape_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if bytes.get(index + 1) == Some(&b'\\') {
                out.push(b'\\');
                index += 2;
                continue;
            }
            if bytes.get(index + 1) == Some(&b'x')
                && let Some(hex) = text.get(index + 2..index + 4)
                && let Ok(byte) = u8::from_str_radix(hex, 16)
            {
                out.push(byte);
                index += 4;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

/// One path found by the walk, before sorting.
struct Found {
    guest: Vec<u8>,
    host: PathBuf,
    meta: std::fs::Metadata,
}

/// Counts the bytes read through it, so that the size of what was digested
/// can be compared with the size the walk saw.
struct Counted<R> {
    reader: R,
    size: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.size += read as u64;
        Ok(read)
    }
}

/// Walks the writable view and builds its listing.
///
/// `base` is where the guest's root is on this side: `/` inside the
/// container child, a temporary directory in tests. `roots` are absolute
/// guest paths (`/tmp`, `/outbox`, ...); a root inside another root is
/// walked once, as part of the outer one, and each root must be a directory.
/// Symlinks are listed, never followed.
///
/// Every regular file is digested. One whose guest path `keep` accepts is
/// read through `store` instead, which writes it out and returns its digest
/// and size; `store` reads the file to its end.
///
/// A path below a root that `pruned` accepts is left out, with everything
/// under it: no entry, and nothing read. An image run's root is writable
/// everywhere but its `/proc` and `/dev`, which hold Hermit's own mounts
/// (procfs, the host's device nodes), so its listing walks `/` and prunes
/// those two.
pub(crate) fn walk(
    base: &Path,
    roots: &[PathBuf],
    pruned: &dyn Fn(&[u8]) -> bool,
    keep: &dyn Fn(&[u8]) -> bool,
    store: &mut dyn FnMut(File) -> Result<(Digest, u64), Error>,
) -> Result<Walked, Error> {
    // Each root by its path components, so that `/outbox/`, `//outbox` and
    // `/outbox/.` are the one directory `/outbox`, walked once and listed
    // under that spelling.
    let mut roots: Vec<Vec<u8>> = roots
        .iter()
        .map(|root| {
            anyhow::ensure!(
                root.is_absolute(),
                "listing root {} is not an absolute guest path",
                root.display()
            );
            anyhow::ensure!(
                !root
                    .components()
                    .any(|component| component == std::path::Component::ParentDir),
                "listing root {} has a `..` component",
                root.display()
            );
            let normal: PathBuf = root.components().collect();
            Ok(normal.as_os_str().as_bytes().to_vec())
        })
        .collect::<Result<_, Error>>()?;
    roots.sort();
    roots.dedup();
    let roots: Vec<Vec<u8>> = roots
        .iter()
        .filter(|root| {
            !roots
                .iter()
                .any(|outer| outer != *root && is_under(root, outer))
        })
        .cloned()
        .collect();

    let mut found: Vec<Found> = Vec::new();
    for root in &roots {
        let host = host_path(base, root);
        let meta = std::fs::symlink_metadata(&host).map_err(|e| {
            anyhow::anyhow!("cannot inspect listing root {}: {e}", escape_bytes(root))
        })?;
        anyhow::ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "listing root {} is not a directory",
            escape_bytes(root)
        );
        let mut stack = vec![Found {
            guest: root.clone(),
            host,
            meta,
        }];
        while let Some(item) = stack.pop() {
            if item.meta.is_dir() {
                let entries = std::fs::read_dir(&item.host).map_err(|e| {
                    anyhow::anyhow!("cannot list {}: {e}", escape_bytes(&item.guest))
                })?;
                for entry in entries {
                    let entry = entry.map_err(|e| {
                        anyhow::anyhow!("cannot list {}: {e}", escape_bytes(&item.guest))
                    })?;
                    let name = entry.file_name();
                    let mut guest = item.guest.clone();
                    if guest.last() != Some(&b'/') {
                        guest.push(b'/');
                    }
                    guest.extend_from_slice(name.as_bytes());
                    if pruned(&guest) {
                        continue;
                    }
                    let host = entry.path();
                    let meta = std::fs::symlink_metadata(&host).map_err(|e| {
                        anyhow::anyhow!("cannot inspect {}: {e}", escape_bytes(&guest))
                    })?;
                    stack.push(Found { guest, host, meta });
                }
            }
            found.push(item);
        }
    }
    found.sort_by(|a, b| a.guest.cmp(&b.guest));

    // Hard-link groups: the first index of every inode seen more than once.
    let mut first_of_inode: BTreeMap<(u64, u64), (usize, usize)> = BTreeMap::new();
    for (index, item) in found.iter().enumerate() {
        if !item.meta.is_dir() {
            first_of_inode
                .entry((item.meta.dev(), item.meta.ino()))
                .and_modify(|(_, count)| *count += 1)
                .or_insert((index, 1));
        }
    }

    let mut entries = Vec::with_capacity(found.len());
    let mut kept = Vec::new();
    for item in &found {
        let path = escape_bytes(&item.guest);
        let file_type = item.meta.file_type();
        let kind = if file_type.is_symlink() {
            EntryKind::Symlink
        } else if file_type.is_dir() {
            EntryKind::Dir
        } else if file_type.is_file() {
            EntryKind::File
        } else if file_type.is_fifo() {
            EntryKind::Fifo
        } else if file_type.is_socket() {
            EntryKind::Socket
        } else {
            return Err(Error::new(DeviceNodeRefusal { path }));
        };
        let (size, sha256) = if kind == EntryKind::File {
            let file =
                File::open(&item.host).map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?;
            let (digest, size) = if keep(&item.guest) {
                let (digest, size) = store(file)?;
                kept.push(Kept {
                    path: path.clone(),
                    sha256: digest.to_string(),
                    size,
                });
                (digest, size)
            } else {
                let mut counted = Counted {
                    reader: file,
                    size: 0,
                };
                let digest = Digest::digest_reader(&mut counted)
                    .map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?;
                (digest, counted.size)
            };
            anyhow::ensure!(
                size == item.meta.len(),
                "{path} changed size while it was listed ({} then {size} bytes)",
                item.meta.len()
            );
            (Some(size), Some(digest.to_string()))
        } else {
            (None, None)
        };
        let target = if kind == EntryKind::Symlink {
            let target = std::fs::read_link(&item.host)
                .map_err(|e| anyhow::anyhow!("cannot read symlink {path}: {e}"))?;
            Some(escape_bytes(target.as_os_str().as_bytes()))
        } else {
            None
        };
        let link = if item.meta.is_dir() {
            None
        } else {
            match first_of_inode.get(&(item.meta.dev(), item.meta.ino())) {
                Some((first, count)) if *count > 1 => Some(*first),
                _ => None,
            }
        };
        entries.push(Entry {
            path,
            kind,
            mode: format!("{:04o}", item.meta.mode() & 0o7777),
            uid: item.meta.uid(),
            gid: item.meta.gid(),
            size,
            sha256,
            target,
            link,
            xattrs: user_xattrs(&item.host, &item.guest)?,
        });
    }
    Ok(Walked {
        listing: Listing {
            schema: LISTING_SCHEMA.to_owned(),
            entries,
        },
        kept,
    })
}

/// Whether guest path `path` is `dir` or lies under it.
pub(crate) fn is_under(path: &[u8], dir: &[u8]) -> bool {
    if dir == b"/" {
        return path.starts_with(b"/");
    }
    path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

fn host_path(base: &Path, guest: &[u8]) -> PathBuf {
    let relative = guest.strip_prefix(b"/").unwrap_or(guest);
    base.join(std::ffi::OsStr::from_bytes(relative))
}

/// The `user.*` extended attributes of the entry at `host` (never following
/// a symlink), each name with the SHA-256 of its value, sorted by name. A
/// filesystem without extended attributes has none.
fn user_xattrs(host: &Path, guest: &[u8]) -> Result<Vec<(String, String)>, Error> {
    let path = std::ffi::CString::new(host.as_os_str().as_bytes())?;
    let names = match xattr_call(|buffer, size| {
        // SAFETY: `path` is NUL-terminated and `buffer` holds `size` bytes.
        unsafe { libc::llistxattr(path.as_ptr(), buffer.cast(), size) }
    }) {
        Ok(names) => names,
        Err(error) if is_unsupported(&error) => return Ok(Vec::new()),
        Err(error) => anyhow::bail!(
            "cannot list the extended attributes of {}: {error}",
            escape_bytes(guest)
        ),
    };
    let mut attributes = Vec::new();
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if !name.starts_with(b"user.") {
            continue;
        }
        let c_name = std::ffi::CString::new(name)?;
        let value = xattr_call(|buffer, size| {
            // SAFETY: both strings are NUL-terminated and `buffer` holds
            // `size` bytes.
            unsafe { libc::lgetxattr(path.as_ptr(), c_name.as_ptr(), buffer.cast(), size) }
        })
        .map_err(|error| {
            anyhow::anyhow!(
                "cannot read extended attribute {} of {}: {error}",
                escape_bytes(name),
                escape_bytes(guest)
            )
        })?;
        attributes.push((escape_bytes(name), Digest::new(&value).to_string()));
    }
    attributes.sort_by_key(|attribute| unescape_bytes(&attribute.0));
    Ok(attributes)
}

fn is_unsupported(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOTSUP)
}

/// Calls a size-probing xattr function: first for the size, then for the
/// bytes, again if the value grew in between. A value that grew shows as
/// ERANGE or, after a probe that found 0 bytes, as a second call that answers
/// a size instead of reading (a call with size 0 only asks for the size);
/// either way the bytes are read again, never taken from the short buffer.
fn xattr_call(mut call: impl FnMut(*mut u8, usize) -> libc::ssize_t) -> std::io::Result<Vec<u8>> {
    loop {
        let size = call(std::ptr::null_mut(), 0);
        if size < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buffer = vec![0u8; size as usize];
        let read = call(buffer.as_mut_ptr(), buffer.len());
        if read >= 0 {
            if read as usize > buffer.len() {
                // The probe found 0 bytes and the value has grown since.
                continue;
            }
            buffer.truncate(read as usize);
            return Ok(buffer);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ERANGE) {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn digest_only(file: File) -> Result<(Digest, u64), Error> {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut { file }, &mut bytes)?;
        Ok((Digest::new(&bytes), bytes.len() as u64))
    }

    fn walk_all(base: &Path, roots: &[&str]) -> Walked {
        let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
        walk(base, &roots, &|_| false, &|_| false, &mut digest_only).unwrap()
    }

    fn paths(listing: &Listing) -> Vec<&str> {
        listing.entries.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn escaping_is_injective_and_round_trips() {
        for bytes in [
            &b"plain"[..],
            b"back\\slash",
            b"\xff\xfe",
            b"mixed\xc3\xa9\xc3",
            b"\\x41",
            b"",
        ] {
            let text = escape_bytes(bytes);
            assert_eq!(unescape_bytes(&text), bytes, "{text:?}");
        }
        assert_eq!(escape_bytes(b"a\xffb"), "a\\xffb");
        assert_eq!(escape_bytes("é".as_bytes()), "é");
        assert_ne!(escape_bytes(b"\\x41"), escape_bytes(b"\x41"));
        assert_ne!(escape_bytes(b"\xff"), escape_bytes(b"\\xff"));
    }

    #[test]
    fn entries_are_sorted_by_path_bytes_and_include_empty_directories() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("tmp/a/empty")).unwrap();
        std::fs::write(base.join("tmp/a.b"), b"x").unwrap();
        std::fs::write(base.join("tmp/a/z"), b"z").unwrap();
        std::fs::write(base.join("tmp/B"), b"B").unwrap();
        let walked = walk_all(base, &["/tmp"]);
        assert_eq!(
            paths(&walked.listing),
            [
                "/tmp",
                "/tmp/B",
                "/tmp/a",
                "/tmp/a.b",
                "/tmp/a/empty",
                "/tmp/a/z"
            ]
        );
        let empty = walked.listing.entry("/tmp/a/empty").unwrap();
        assert_eq!(empty.kind, EntryKind::Dir);
        assert_eq!((empty.size.as_ref(), empty.sha256.as_ref()), (None, None));
        let z = walked.listing.entry("/tmp/a/z").unwrap();
        assert_eq!(z.size, Some(1));
        assert_eq!(
            z.sha256.as_deref(),
            Some(Digest::new(b"z").to_string().as_str())
        );
        assert!(walked.kept.is_empty());
    }

    #[test]
    fn non_utf8_names_are_escaped_and_sorted_by_their_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir(base.join("tmp")).unwrap();
        let odd = std::ffi::OsStr::from_bytes(b"name\xff");
        std::fs::write(base.join("tmp").join(odd), b"").unwrap();
        std::fs::write(base.join("tmp/name~"), b"").unwrap();
        let walked = walk_all(base, &["/tmp"]);
        // `~` is 0x7e and sorts before 0xff.
        assert_eq!(
            paths(&walked.listing),
            ["/tmp", "/tmp/name~", "/tmp/name\\xff"]
        );
        assert!(walked.listing.entry("/tmp/name\\xff").is_some());
    }

    #[test]
    fn mode_bits_include_setuid_setgid_and_sticky() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir(base.join("tmp")).unwrap();
        for (name, mode) in [("suid", 0o4755), ("sgid", 0o2750), ("plain", 0o640)] {
            let path = base.join("tmp").join(name);
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let sticky = base.join("tmp/sticky");
        std::fs::create_dir(&sticky).unwrap();
        std::fs::set_permissions(&sticky, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let walked = walk_all(base, &["/tmp"]);
        let mode = |path: &str| walked.listing.entry(path).unwrap().mode.clone();
        assert_eq!(mode("/tmp/suid"), "4755");
        assert_eq!(mode("/tmp/sgid"), "2750");
        assert_eq!(mode("/tmp/plain"), "0640");
        assert_eq!(mode("/tmp/sticky"), "1777");
    }

    #[test]
    fn hard_links_share_the_index_of_their_first_member_and_symlinks_are_not_followed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("tmp/d")).unwrap();
        std::fs::write(base.join("tmp/one"), b"shared").unwrap();
        std::fs::hard_link(base.join("tmp/one"), base.join("tmp/d/two")).unwrap();
        std::fs::write(base.join("tmp/alone"), b"alone").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", base.join("tmp/link")).unwrap();
        let walked = walk_all(base, &["/tmp"]);
        assert_eq!(
            paths(&walked.listing),
            [
                "/tmp",
                "/tmp/alone",
                "/tmp/d",
                "/tmp/d/two",
                "/tmp/link",
                "/tmp/one"
            ]
        );
        let index = |path: &str| {
            walked
                .listing
                .entries
                .iter()
                .position(|entry| entry.path == path)
                .unwrap()
        };
        let first = index("/tmp/d/two");
        assert_eq!(walked.listing.entries[first].link, Some(first));
        assert_eq!(walked.listing.entry("/tmp/one").unwrap().link, Some(first));
        assert_eq!(walked.listing.entry("/tmp/alone").unwrap().link, None);
        let link = walked.listing.entry("/tmp/link").unwrap();
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(link.target.as_deref(), Some("/etc/passwd"));
        assert_eq!(link.sha256, None);
    }

    #[test]
    fn fifos_and_sockets_are_listed_by_kind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir(base.join("tmp")).unwrap();
        nix::unistd::mkfifo(
            &base.join("tmp/fifo"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(base.join("tmp/socket")).unwrap();
        let walked = walk_all(base, &["/tmp"]);
        assert_eq!(
            walked.listing.entry("/tmp/fifo").unwrap().kind,
            EntryKind::Fifo
        );
        assert_eq!(
            walked.listing.entry("/tmp/socket").unwrap().kind,
            EntryKind::Socket
        );
    }

    #[test]
    fn user_xattrs_are_listed_by_name_and_value_digest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir(base.join("tmp")).unwrap();
        let file = base.join("tmp/f");
        std::fs::write(&file, b"").unwrap();
        let c_path = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        let set = |name: &str, value: &[u8]| {
            let c_name = std::ffi::CString::new(name).unwrap();
            // SAFETY: NUL-terminated strings and a valid buffer.
            unsafe {
                libc::lsetxattr(
                    c_path.as_ptr(),
                    c_name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            }
        };
        if set("user.b", b"2") != 0 {
            // This host's temporary filesystem has no user xattrs.
            return;
        }
        assert_eq!(set("user.a", b"1"), 0);
        let walked = walk_all(base, &["/tmp"]);
        assert_eq!(
            walked.listing.entry("/tmp/f").unwrap().xattrs,
            [
                ("user.a".to_owned(), Digest::new(b"1").to_string()),
                ("user.b".to_owned(), Digest::new(b"2").to_string()),
            ]
        );
    }

    #[test]
    fn kept_files_go_through_the_store_and_nested_roots_are_walked_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("outbox/sub")).unwrap();
        std::fs::create_dir_all(base.join("tmp")).unwrap();
        std::fs::write(base.join("outbox/a"), b"kept").unwrap();
        std::fs::write(base.join("outbox/sub/b"), b"kept too").unwrap();
        std::fs::write(base.join("tmp/c"), b"scratch").unwrap();
        let mut stored = Vec::new();
        let roots = [
            PathBuf::from("/tmp"),
            PathBuf::from("/outbox"),
            PathBuf::from("/outbox/sub"),
        ];
        let walked = walk(
            base,
            &roots,
            &|_| false,
            &|path| is_under(path, b"/outbox"),
            &mut |file| {
                let (digest, size) = digest_only(file)?;
                stored.push(digest);
                Ok((digest, size))
            },
        )
        .unwrap();
        assert_eq!(
            paths(&walked.listing),
            [
                "/outbox",
                "/outbox/a",
                "/outbox/sub",
                "/outbox/sub/b",
                "/tmp",
                "/tmp/c"
            ]
        );
        assert_eq!(
            walked.kept,
            [
                Kept {
                    path: "/outbox/a".to_owned(),
                    sha256: Digest::new(b"kept").to_string(),
                    size: 4,
                },
                Kept {
                    path: "/outbox/sub/b".to_owned(),
                    sha256: Digest::new(b"kept too").to_string(),
                    size: 8,
                },
            ]
        );
        assert_eq!(stored.len(), 2);
    }

    /// An image run's listing walks `/` and prunes `/proc` and `/dev`: no
    /// entry for them or anything under them, and nothing under them is read,
    /// so their device nodes refuse nothing; a path that merely begins with
    /// a pruned name (`/devices`) is listed.
    #[test]
    fn a_pruned_path_is_left_out_with_everything_under_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        for directory in ["proc/1", "dev", "devices", "etc"] {
            std::fs::create_dir_all(base.join(directory)).unwrap();
        }
        std::fs::write(base.join("proc/1/status"), b"x").unwrap();
        std::fs::write(base.join("etc/x"), b"guest").unwrap();
        std::fs::write(base.join("devices/y"), b"kept apart").unwrap();
        // A FIFO stands in for a device node, which would refuse the listing:
        // pruned, it is not listed.
        let fifo = std::ffi::CString::new(base.join("dev/null").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let pruned = |path: &[u8]| is_under(path, b"/proc") || is_under(path, b"/dev");
        let walked = walk(
            base,
            &[PathBuf::from("/")],
            &pruned,
            &|_| false,
            &mut digest_only,
        )
        .unwrap();
        assert_eq!(
            paths(&walked.listing),
            ["/", "/devices", "/devices/y", "/etc", "/etc/x"]
        );
    }

    #[test]
    fn a_root_must_be_a_directory_and_absolute() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("tmp"), b"").unwrap();
        let error = walk(
            tmp.path(),
            &[PathBuf::from("/tmp")],
            &|_| false,
            &|_| false,
            &mut digest_only,
        )
        .unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error:#}");
        let error = walk(
            tmp.path(),
            &[PathBuf::from("tmp")],
            &|_| false,
            &|_| false,
            &mut digest_only,
        )
        .unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error:#}");
    }

    #[test]
    fn is_under_respects_path_components() {
        assert!(is_under(b"/outbox", b"/outbox"));
        assert!(is_under(b"/outbox/a", b"/outbox"));
        assert!(!is_under(b"/outboxes", b"/outbox"));
        assert!(!is_under(b"/tmp", b"/outbox"));
        assert!(is_under(b"/anything", b"/"));
    }

    #[test]
    fn the_canonical_bytes_are_sorted_compact_json_that_parses_back() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("tmp")).unwrap();
        std::fs::write(tmp.path().join("tmp/f"), b"f").unwrap();
        let listing = walk_all(tmp.path(), &["/tmp"]).listing;
        let bytes = listing.canonical_bytes().unwrap();
        assert!(bytes.starts_with(br#"{"entries":[{"gid":"#), "{bytes:?}");
        assert!(!bytes.ends_with(b"\n"));
        assert_eq!(Listing::parse(&bytes).unwrap(), listing);
        let other = Listing {
            schema: "hermit-output-listing/v0".to_owned(),
            entries: Vec::new(),
        };
        assert!(Listing::parse(&other.canonical_bytes().unwrap()).is_err());
    }

    /// `parse` refuses entries out of path order, or repeated, which
    /// `Listing::entry`'s binary search would not find. A listing hermit
    /// writes is sorted by path bytes, so only an edited one is refused.
    #[test]
    fn a_listing_whose_entries_are_unsorted_or_repeated_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("tmp")).unwrap();
        for name in ["a", "m", "z"] {
            std::fs::write(tmp.path().join("tmp").join(name), name).unwrap();
        }
        let sorted = walk_all(tmp.path(), &["/tmp"]).listing;
        assert_eq!(paths(&sorted), ["/tmp", "/tmp/a", "/tmp/m", "/tmp/z"]);
        assert_eq!(
            Listing::parse(&sorted.canonical_bytes().unwrap()).unwrap(),
            sorted
        );
        let mut reversed = sorted.clone();
        reversed.entries[1..].reverse();
        let error = Listing::parse(&reversed.canonical_bytes().unwrap()).unwrap_err();
        assert!(
            format!("{error:#}").contains("/tmp/z then /tmp/m"),
            "{error:#}"
        );
        let mut repeated = sorted.clone();
        repeated.entries.insert(2, repeated.entries[1].clone());
        let error = Listing::parse(&repeated.canonical_bytes().unwrap()).unwrap_err();
        assert!(
            format!("{error:#}").contains("/tmp/a then /tmp/a"),
            "{error:#}"
        );
    }

    /// Roots are compared by their path components, not their bytes: a
    /// trailing slash, a repeated slash or a `.` names the same directory, so
    /// its tree is listed once, under one spelling. A root with a `..`
    /// component is refused.
    #[test]
    fn roots_spelled_differently_name_the_same_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("outbox/sub")).unwrap();
        std::fs::create_dir(base.join("tmp")).unwrap();
        std::fs::write(base.join("outbox/sub/f"), b"f").unwrap();
        let plain = walk_all(base, &["/outbox"]).listing;
        assert_eq!(paths(&plain), ["/outbox", "/outbox/sub", "/outbox/sub/f"]);
        for roots in [
            &["/outbox/"][..],
            &["/outbox/", "/outbox/sub"],
            &["/outbox", "/outbox/sub/"],
            &["//outbox/./sub", "/outbox/"],
        ] {
            assert_eq!(walk_all(base, roots).listing, plain, "{roots:?}");
        }
        let error = walk(
            base,
            &[PathBuf::from("/outbox/../tmp")],
            &|_| false,
            &|_| false,
            &mut digest_only,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("/outbox/../tmp has a `..` component"),
            "{error:#}"
        );
    }

    /// A file whose size changes between the walk's stat and its read is
    /// refused: the store, which runs for the kept `/tmp/a`, grows `/tmp/b`
    /// after the walk saw its size and before the walk reads it.
    #[test]
    fn a_file_that_changes_size_while_it_is_listed_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        std::fs::create_dir(base.join("tmp")).unwrap();
        std::fs::write(base.join("tmp/a"), b"kept").unwrap();
        std::fs::write(base.join("tmp/b"), b"seen").unwrap();
        let grown = base.join("tmp/b");
        let error = walk(
            base,
            &[PathBuf::from("/tmp")],
            &|_| false,
            &|path| path == b"/tmp/a",
            &mut |file| {
                let mut appending = std::fs::OpenOptions::new().append(true).open(&grown)?;
                std::io::Write::write_all(&mut appending, b" and more")?;
                digest_only(file)
            },
        )
        .unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("/tmp/b changed size while it was listed (4 then 13 bytes)"),
            "{error:#}"
        );
    }

    /// An attribute that grows between the size probe and the read is read
    /// again, never returned as the empty buffer of the first probe. The fake
    /// answers as lgetxattr does: a call with size 0 asks for the size.
    #[test]
    fn an_xattr_that_grows_after_an_empty_probe_is_read_again() {
        let mut calls = 0;
        let value = xattr_call(|buffer, size| {
            calls += 1;
            let current: &[u8] = if calls == 1 { b"" } else { b"abc" };
            if size == 0 {
                return current.len() as libc::ssize_t;
            }
            assert!(size >= current.len(), "the fake's value never shrinks");
            // SAFETY: the caller's buffer holds `size` bytes, at least
            // `current.len()`.
            unsafe { std::ptr::copy_nonoverlapping(current.as_ptr(), buffer, current.len()) };
            current.len() as libc::ssize_t
        })
        .unwrap();
        assert_eq!(value, b"abc");
    }
}
